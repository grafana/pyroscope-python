//! Runs the profiler inside an embedded CPython and checks the shape of the samples it exports:
//! complete root-to-leaf stacks (function names and lines) and their share of the weight.

use pyo3::prelude::*;
use pyo3::types::PyDict;
use pyroscope_memalloc::{Sink, StartError, TRUNCATED_MARKER};
use pyroscope_pprof::StringTable;
use pyroscope_pprof::ffi::{FFIFrame, FFISampleValues};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

const FILENAME: &str = "memalloc_workload.py";

/// Each function's allocating or calling line carries a `# <MARKER>` comment, resolved by
/// [`line`].
const WORKLOAD: &str = r#"
import _thread
import gc
import sys

def leaf(n, size):
    out = [None] * n  # LEAF_LIST
    for i in range(n):  # LEAF_LOOP
        out[i] = b"x" * size  # LEAF
    return out

def middle(n, size):
    return leaf(n, size)  # MIDDLE

def root(n, size):
    return middle(n, size)  # ROOT

def recurse(depth, n, size):
    if depth == 0:
        return [b"y" * size for _ in range(n)]  # RECURSE_LEAF
    return recurse(depth - 1, n, size)  # RECURSE

def worker_a(n, size, done):
    keep = [b"a" * size for _ in range(n)]  # WORKER_A
    done.release()

def worker_b(n, size, done):
    keep = [b"b" * size for _ in range(n)]  # WORKER_B
    done.release()

def run_threads(n, size):
    locks = []
    for worker in (worker_a, worker_b, worker_a, worker_b):
        lock = _thread.allocate_lock()
        lock.acquire()
        locks.append(lock)
        _thread.start_new_thread(worker, (n, size, lock))
    for lock in locks:
        lock.acquire()

def generate(n, size):
    for _ in range(n):  # GENERATE_LOOP
        yield b"g" * size  # GENERATE

def consume(n, size):
    return list(generate(n, size))  # CONSUME

def mapped(size):
    return b"m" * size  # MAPPED

def call_through_c(n, size):
    return list(map(mapped, [size] * n))  # CALL_THROUGH_C

def mem_domain(n, items):
    return [[None] * items for _ in range(n)]  # MEM_DOMAIN

def función(n, size):
    return [b"u" * size for _ in range(n)]  # NON_ASCII

SUBINTERPRETER_WORK = """
def sub_work():
    for i in range(20000):
        keep = [bytes(i % 300 + 1) for _ in range(5)]
sub_work()
"""

def start_subinterpreters(interpreters, threading, count):
    code = f"exec(compile({SUBINTERPRETER_WORK!r}, 'memalloc_subinterpreter.py', 'exec'))"
    errors = []
    def run():
        try:
            if hasattr(interpreters, "new_config"):
                interp = interpreters.create(interpreters.new_config("isolated"))
            else:
                interp = interpreters.create(isolated=True)
            if hasattr(interpreters, "run_string"):
                failure = interpreters.run_string(interp, code)
            else:
                failure = interpreters.exec(interp, code)
            if failure:
                errors.append(failure)
            interpreters.destroy(interp)
        except BaseException as e:
            errors.append(e)
    threads = [threading.Thread(target=run) for _ in range(count)]
    for thread in threads:
        thread.start()
    return threads, errors

def join(threads):
    for thread in threads:
        thread.join()
"#;

fn line(marker: &str) -> i32 {
    let tag = format!("# {marker}");
    let index = WORKLOAD
        .lines()
        .position(|l| l.trim_end().ends_with(&tag))
        .unwrap_or_else(|| panic!("no line tagged {tag}"));
    index as i32 + 1
}

/// The frames of a list comprehension at `line` in `function`: before 3.12 (PEP 709) the
/// comprehension is its own function, called from the same line. Names are qualnames.
fn comprehension(function: &'static str, line: i32) -> Vec<(&'static str, i32)> {
    let outer = (function, line);
    if cfg!(Py_3_12) {
        vec![outer]
    } else {
        let inner: &'static str = Box::leak(format!("{function}.<locals>.<listcomp>").into());
        vec![outer, (inner, line)]
    }
}

struct Recorded {
    /// Leaf first.
    frames: Vec<(String, String, i32)>,
    values: [usize; 4],
}

struct Recording {
    strings: Option<StringTable>,
    samples: Vec<Recorded>,
}

impl Recording {
    fn strings(&mut self) -> &mut StringTable {
        self.strings.get_or_insert_with(StringTable::new)
    }
}

struct TestSink(Mutex<Recording>);

impl Sink for TestSink {
    fn with_strings(&self, f: &mut dyn FnMut(&mut StringTable)) {
        f(self.0.lock().unwrap().strings());
    }

    fn push(&self, frames: &[FFIFrame], values: &FFISampleValues) {
        let mut recording = self.0.lock().unwrap();
        let mut names = Vec::new();
        recording.strings().clone_pprof_table(&mut names);
        let frames = frames
            .iter()
            .map(|f| {
                (
                    names[f.function_name.index as usize].clone(),
                    names[f.file_name.index as usize].clone(),
                    f.line,
                )
            })
            .collect();
        recording.samples.push(Recorded {
            frames,
            values: [
                values.alloc_space,
                values.alloc_count,
                values.heap_space,
                values.heap_count,
            ],
        });
    }
}

static SINK: TestSink = TestSink(Mutex::new(Recording {
    strings: None,
    samples: Vec::new(),
}));

/// The profiler is process-wide: tests take turns.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn take_samples() -> Vec<Recorded> {
    std::mem::take(&mut SINK.0.lock().unwrap().samples)
}

const ALLOC_SPACE: usize = 0;
const ALLOC_COUNT: usize = 1;
const HEAP_SPACE: usize = 2;

/// (function, line) frames root first, with the file checked: everything this test runs is
/// in [`FILENAME`], apart from the marker frames.
type Stack = Vec<(String, i32)>;

struct Profile {
    stacks: HashMap<Stack, usize>,
    total: usize,
}

impl Profile {
    fn new(samples: &[Recorded], value: usize) -> Self {
        let mut stacks: HashMap<Stack, usize> = HashMap::new();
        let mut total = 0;
        for sample in samples {
            let weight = sample.values[value];
            if weight == 0 {
                continue;
            }
            let stack = sample
                .frames
                .iter()
                .rev()
                .map(|(name, file, line)| {
                    let known = file == FILENAME
                        // Marker frames, such as <truncated> or <no Python frames> for the
                        // harness's own allocations outside Python calls.
                        || (name.starts_with('<') && file == name && *line == 0)
                        || file.ends_with(".py")
                        // CPython 3.12 and 3.13 run a Python __init__ called by type.__call__
                        // above a shim frame of the `_Py_InitCleanup` code object, owned by the
                        // thread like upstream reads it.
                        || (name == "__init__" && file == "__init__" && *line == 0);
                    assert!(known, "unexpected file {file} for {name}");
                    (name.clone(), *line)
                })
                .collect();
            *stacks.entry(stack).or_default() += weight;
            total += weight;
        }
        Self { stacks, total }
    }

    fn weight(&self, stack: &[(&str, i32)]) -> usize {
        let stack: Stack = stack.iter().map(|&(n, l)| (n.to_owned(), l)).collect();
        self.stacks.get(&stack).copied().unwrap_or(0)
    }

    fn share(&self, stack: &[(&str, i32)]) -> f64 {
        self.weight(stack) as f64 / self.total.max(1) as f64
    }

    /// Asserts that `stacks` together account for at least `min` of the weight: the profile
    /// has no unexpected stack beyond sampling noise of the test harness's own calls.
    #[track_caller]
    fn assert_covered(&self, stacks: &[&[(&str, i32)]], min: f64) {
        let share: f64 = stacks.iter().map(|stack| self.share(stack)).sum();
        assert!(
            share >= min,
            "stacks {stacks:?} cover {share:.4} < {min}\n{}",
            self.dump()
        );
    }

    /// The whole observed profile, heaviest first, for assertion messages.
    fn dump(&self) -> String {
        let mut stacks: Vec<_> = self.stacks.iter().collect();
        stacks.sort_by(|a, b| b.1.cmp(a.1));
        let mut out = format!("total {}\n", self.total);
        for (stack, weight) in stacks {
            let frames: Vec<_> = stack.iter().map(|(n, l)| format!("{n}:{l}")).collect();
            out += &format!("  {weight:>12} {}\n", frames.join(";"));
        }
        out
    }

    #[track_caller]
    fn assert_share(&self, stack: &[(&str, i32)], min: f64) {
        let share = self.share(stack);
        assert!(
            share >= min,
            "stack {stack:?} has share {share:.4} < {min}\n{}",
            self.dump()
        );
    }
}

fn workload(py: Python<'_>) -> Bound<'_, PyDict> {
    let ns = PyDict::new(py);
    ns.set_item("src", WORKLOAD).unwrap();
    ns.set_item("filename", FILENAME).unwrap();
    py.run(
        c"exec(compile(src, filename, 'exec'), globals())",
        Some(&ns),
        None,
    )
    .unwrap();
    ns
}

fn call<'py>(
    ns: &Bound<'py, PyDict>,
    name: &str,
    args: impl pyo3::call::PyCallArgs<'py>,
) -> Bound<'py, PyAny> {
    ns.get_item(name).unwrap().unwrap().call1(args).unwrap()
}

fn getsizeof(py: Python<'_>, object: &Bound<'_, PyAny>) -> usize {
    py.import("sys")
        .unwrap()
        .call_method1("getsizeof", (object,))
        .unwrap()
        .extract()
        .unwrap()
}

struct Started;

/// Installs kindasafe's recovery handlers, a precondition of `start`.
fn recovery() {
    // SAFETY: the tests install no other SIGSEGV/SIGBUS handlers; initialization is cached.
    unsafe { kindasafe_init::init() }.expect("kindasafe recovery");
}

impl Started {
    fn new(_py: Python<'_>, max_nframe: u16, heap_sample_size: u64, mem_domain: bool) -> Self {
        recovery();
        take_samples();
        // SAFETY: the GIL is held.
        unsafe { pyroscope_memalloc::start(max_nframe, heap_sample_size, mem_domain, &SINK) }
            .expect("start");
        Self
    }

    fn export_heap(&self) -> Vec<Recorded> {
        take_samples();
        // SAFETY: the GIL is held while a Started exists.
        unsafe { pyroscope_memalloc::export_heap() };
        take_samples()
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        // SAFETY: the GIL is held while a Started exists.
        unsafe { pyroscope_memalloc::stop() };
    }
}

fn gc_collect(py: Python<'_>) {
    py.import("gc").unwrap().call_method0("collect").unwrap();
}

#[test]
fn start_validates_arguments_and_rejects_a_second_start() {
    let _serial = serial();
    recovery();
    Python::attach(|_py| {
        // SAFETY: the GIL is held.
        unsafe {
            for (max_nframe, size, error) in [
                (0, 512, StartError::InvalidMaxNframe),
                (601, 512, StartError::InvalidMaxNframe),
                (
                    64,
                    u64::from(u32::MAX) + 1,
                    StartError::InvalidHeapSampleSize,
                ),
            ] {
                let err = pyroscope_memalloc::start(max_nframe, size, true, &SINK).unwrap_err();
                assert_eq!(err, error);
                assert!(err.is_value_error());
            }
            pyroscope_memalloc::start(600, u64::from(u32::MAX), true, &SINK).unwrap();
            let err = pyroscope_memalloc::start(64, 512, true, &SINK).unwrap_err();
            assert_eq!(err, StartError::AlreadyStarted);
            assert!(!err.is_value_error());
            pyroscope_memalloc::stop();
            // Stop is idempotent, and the profiler restarts.
            pyroscope_memalloc::stop();
            pyroscope_memalloc::start(1, 0, false, &SINK).unwrap();
            pyroscope_memalloc::stop();
        }
    });
}

fn allocator(domain: pyo3::ffi::PyMemAllocatorDomain) -> [usize; 5] {
    let mut alloc = std::mem::MaybeUninit::<pyo3::ffi::PyMemAllocatorEx>::uninit();
    // SAFETY: the caller holds the GIL; PyMem_GetAllocator fills the struct.
    let alloc = unsafe {
        pyo3::ffi::PyMem_GetAllocator(domain, alloc.as_mut_ptr());
        alloc.assume_init()
    };
    [
        alloc.ctx as usize,
        alloc.malloc.map_or(0, |f| f as usize),
        alloc.calloc.map_or(0, |f| f as usize),
        alloc.realloc.map_or(0, |f| f as usize),
        alloc.free.map_or(0, |f| f as usize),
    ]
}

#[test]
fn stop_restores_the_original_allocators() {
    use pyo3::ffi::PyMemAllocatorDomain::{PYMEM_DOMAIN_MEM, PYMEM_DOMAIN_OBJ};
    let _serial = serial();
    Python::attach(|py| {
        let obj = allocator(PYMEM_DOMAIN_OBJ);
        let mem = allocator(PYMEM_DOMAIN_MEM);
        for cycle in 0..3 {
            let started = Started::new(py, 64, 512, true);
            assert_ne!(allocator(PYMEM_DOMAIN_OBJ), obj, "cycle {cycle}");
            assert_eq!(
                allocator(PYMEM_DOMAIN_MEM) != mem,
                cfg!(Py_3_12),
                "the MEM domain is hooked from 3.12, cycle {cycle}"
            );
            drop(started);
            assert_eq!(allocator(PYMEM_DOMAIN_OBJ), obj, "cycle {cycle}");
            assert_eq!(allocator(PYMEM_DOMAIN_MEM), mem, "cycle {cycle}");
        }
        let started = Started::new(py, 64, 512, false);
        assert_eq!(allocator(PYMEM_DOMAIN_MEM), mem);
        drop(started);
        // Nothing is sampled after stop.
        let ns = workload(py);
        take_samples();
        call(&ns, "root", (1000, 1000));
        assert!(take_samples().is_empty());
    });
}

/// Allocation and live-heap weights of `root -> middle -> leaf` follow the bytes allocated
/// and retained, and a free removes the live samples.
#[test]
fn allocation_and_heap_profiles_follow_allocated_and_retained_bytes() {
    let _serial = serial();
    Python::attach(|py| {
        let ns = workload(py);
        let (n, size) = (40_000usize, 1000usize);
        let started = Started::new(py, 64, 4096, true);
        let retained = call(&ns, "root", (n, size));
        let allocations = take_samples();

        let object_size = getsizeof(py, &call(&ns, "leaf", (1, size)).get_item(0).unwrap());
        let stack = [
            ("root", line("ROOT")),
            ("middle", line("MIDDLE")),
            ("leaf", line("LEAF")),
        ];

        let caller = [("root", line("ROOT")), ("middle", line("MIDDLE"))];
        let list = [caller[0], caller[1], ("leaf", line("LEAF_LIST"))];
        let ints = [caller[0], caller[1], ("leaf", line("LEAF_LOOP"))];

        let alloc_space = Profile::new(&allocations, ALLOC_SPACE);
        // The bytes objects dominate; the rest is the list and the loop's ints.
        alloc_space.assert_share(&stack, 0.94);
        alloc_space.assert_covered(&[&stack, &list, &ints], 0.995);
        let expected = (n * object_size) as f64;
        let observed = alloc_space.weight(&stack) as f64;
        // ~10k samples: the Poisson estimate is well within 5%.
        assert!(
            (observed / expected - 1.0).abs() < 0.05,
            "alloc_space {observed} vs {expected} bytes allocated\n{}",
            alloc_space.dump()
        );
        let alloc_count = Profile::new(&allocations, ALLOC_COUNT);
        let count = alloc_count.weight(&stack) as f64;
        assert!(
            (count / n as f64 - 1.0).abs() < 0.10,
            "alloc_count {count} vs {n} objects\n{}",
            alloc_count.dump()
        );

        // Live heap: everything is retained.
        let heap = Profile::new(&started.export_heap(), HEAP_SPACE);
        heap.assert_share(&stack, 0.97);
        // The loop's ints are freed; only the list stays besides the bytes objects.
        heap.assert_covered(&[&stack, &list], 0.995);
        let live = heap.weight(&stack) as f64;
        assert!(
            (live / expected - 1.0).abs() < 0.10,
            "inuse_space {live} vs {expected} bytes retained\n{}",
            heap.dump()
        );

        // Free every other object: about half stays live.
        retained
            .del_item(pyo3::types::PySlice::new(py, 0, n as isize, 2))
            .unwrap();
        let half = Profile::new(&started.export_heap(), HEAP_SPACE).weight(&stack) as f64;
        assert!(
            (half / (live / 2.0) - 1.0).abs() < 0.15,
            "after freeing half: {half} vs {}",
            live / 2.0
        );

        // Free everything: no live sample is left on the stack.
        drop(retained);
        gc_collect(py);
        let heap = Profile::new(&started.export_heap(), HEAP_SPACE);
        assert_eq!(heap.weight(&stack), 0, "{}", heap.dump());
        drop(started);
    });
}

/// A deep stack keeps the `max_nframe` innermost frames and one truncation marker.
#[test]
fn deep_stacks_keep_the_innermost_frames_and_a_marker() {
    let _serial = serial();
    Python::attach(|py| {
        let ns = workload(py);
        let started = Started::new(py, 8, 1024, true);
        call(&ns, "recurse", (40, 5000, 512));
        let samples = take_samples();
        drop(started);

        // The 8 innermost frames, root first, below the marker.
        let mut frames: Vec<_> = std::iter::repeat_n(("recurse", line("RECURSE")), 8).collect();
        frames.extend(comprehension("recurse", line("RECURSE_LEAF")));
        let mut stack = vec![(TRUNCATED_MARKER, 0)];
        stack.extend_from_slice(&frames[frames.len() - 8..]);
        let profile = Profile::new(&samples, ALLOC_SPACE);
        profile.assert_share(&stack, 0.97);
        for sample in &samples {
            assert!(sample.frames.len() <= 9, "{:?}", sample.frames);
        }
    });
}

/// A stack deeper than the walker visits has the marker as its only frame, and keeps the
/// weight the same workload has at a shallow depth.
#[test]
fn stacks_deeper_than_the_walker_visits_are_a_marker() {
    let _serial = serial();
    Python::attach(|py| {
        let ns = workload(py);
        let profile = |depth: usize| {
            let started = Started::new(py, 8, 1024, true);
            call(&ns, "recurse", (depth, 5000usize, 512usize));
            let samples = take_samples();
            drop(started);
            Profile::new(&samples, ALLOC_SPACE)
        };
        let shallow = profile(40);
        let deep = profile(pyroscope_python_unwind::MAX_FRAMES + 50);
        let marker = [(TRUNCATED_MARKER, 0)];
        deep.assert_share(&marker, 0.97);
        let (observed, expected) = (deep.weight(&marker) as f64, shallow.total as f64);
        assert!(
            (observed / expected - 1.0).abs() < 0.05,
            "{observed} vs {expected} at a shallow depth\n{}\n{}",
            deep.dump(),
            shallow.dump()
        );
    });
}

/// Threads started with `_thread` have exactly the worker's frame; the four workers allocate
/// the same amount, two each with worker_a and worker_b.
#[test]
fn threads_record_their_own_stacks() {
    let _serial = serial();
    Python::attach(|py| {
        let ns = workload(py);
        let started = Started::new(py, 64, 4096, true);
        call(&ns, "run_threads", (20_000, 500));
        let profile = Profile::new(&take_samples(), ALLOC_SPACE);
        drop(started);

        let a = profile.share(&comprehension("worker_a", line("WORKER_A")));
        let b = profile.share(&comprehension("worker_b", line("WORKER_B")));
        assert!(a + b > 0.97, "workers {a} + {b}\n{}", profile.dump());
        assert!(
            (a - b).abs() < 0.05,
            "workers {a} vs {b}\n{}",
            profile.dump()
        );
    });
}

/// Generator frames are walked; frames owned by the C stack (3.12+ entry shims) are not, so a
/// function called back from C sits directly under its Python caller.
#[test]
fn generators_and_calls_through_c_have_only_python_frames() {
    let _serial = serial();
    Python::attach(|py| {
        let ns = workload(py);
        let started = Started::new(py, 64, 4096, true);
        call(&ns, "consume", (20_000, 1000));
        let generated = Profile::new(&take_samples(), ALLOC_SPACE);
        call(&ns, "call_through_c", (20_000, 1000));
        let mapped = Profile::new(&take_samples(), ALLOC_SPACE);
        drop(started);

        let consume = ("consume", line("CONSUME"));
        let generate = [consume, ("generate", line("GENERATE"))];
        generated.assert_share(&generate, 0.85);
        // list() grows its result in C, under consume; the loop's ints are the generator's.
        generated.assert_covered(
            &[
                &generate,
                &[consume],
                &[consume, ("generate", line("GENERATE_LOOP"))],
            ],
            0.995,
        );
        let caller = ("call_through_c", line("CALL_THROUGH_C"));
        let callee = [caller, ("mapped", line("MAPPED"))];
        mapped.assert_share(&callee, 0.88);
        // The argument list and list()'s growth are the caller's.
        mapped.assert_covered(&[&callee, &[caller]], 0.995);
    });
}

/// `[None] * items` allocates the item array with PyMem_Malloc: seen only with the MEM domain
/// hooked, from 3.12.
#[test]
fn mem_domain_allocations_follow_the_setting() {
    let _serial = serial();
    Python::attach(|py| {
        let ns = workload(py);
        let (n, items) = (200usize, 10_000usize);
        let stack = [("mem_domain", line("MEM_DOMAIN"))];
        let expected = (n * items * 8) as f64;
        for enabled in [true, false] {
            let started = Started::new(py, 64, 4096, enabled);
            let retained = call(&ns, "mem_domain", (n, items));
            let allocations = Profile::new(&take_samples(), ALLOC_SPACE);
            let live = Profile::new(&started.export_heap(), HEAP_SPACE);
            drop(retained);
            drop(started);
            let observed = allocations.weight(&stack) as f64;
            if enabled && cfg!(Py_3_12) {
                assert!(
                    (observed / expected - 1.0).abs() < 0.10,
                    "mem domain: {observed} vs {expected}\n{}",
                    allocations.dump()
                );
                allocations.assert_share(&stack, 0.97);
                live.assert_share(&stack, 0.97);
            } else {
                // Only the list objects themselves, through the OBJ domain.
                assert!(
                    observed < expected * 0.05,
                    "MEM domain off: {observed} vs {expected}\n{}",
                    allocations.dump()
                );
            }
        }
    });
}

#[test]
fn non_ascii_names_are_decoded() {
    let _serial = serial();
    Python::attach(|py| {
        let ns = workload(py);
        let started = Started::new(py, 64, 4096, true);
        call(&ns, "función", (20_000, 1000));
        let profile = Profile::new(&take_samples(), ALLOC_SPACE);
        drop(started);
        profile.assert_share(&comprehension("función", line("NON_ASCII")), 0.97);
    });
}

/// The fork-child reset drops the parent's live samples and keeps sampling.
#[test]
fn postfork_child_clears_the_heap() {
    let _serial = serial();
    Python::attach(|py| {
        let ns = workload(py);
        let started = Started::new(py, 64, 4096, true);
        let retained = call(&ns, "root", (20_000, 1000));
        assert!(Profile::new(&started.export_heap(), HEAP_SPACE).total > 0);
        // SAFETY: the GIL is held.
        unsafe { pyroscope_memalloc::postfork_child() };
        assert!(started.export_heap().is_empty());
        // Frees of allocations tracked before the reset are harmless.
        drop(retained);
        gc_collect(py);
        let retained = call(&ns, "root", (20_000, 1000));
        let heap = Profile::new(&started.export_heap(), HEAP_SPACE);
        heap.assert_share(
            &[
                ("root", line("ROOT")),
                ("middle", line("MIDDLE")),
                ("leaf", line("LEAF")),
            ],
            0.97,
        );
        drop(retained);
        drop(started);
    });
}

/// A restart while our hooks are still installed, because a wrapper that saved them was
/// removed after our stop, keeps the original allocator instead of calling itself.
#[test]
fn restart_after_a_wrapper_restored_our_hooks() {
    use pyo3::ffi::PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ;
    let _serial = serial();
    Python::attach(|py| {
        let ns = workload(py);
        let obj = allocator(PYMEM_DOMAIN_OBJ);
        let tracemalloc = py.import("tracemalloc").unwrap();
        let started = Started::new(py, 64, 4096, false);
        let hooks = allocator(PYMEM_DOMAIN_OBJ);
        tracemalloc.call_method0("start").unwrap();
        drop(started);
        // tracemalloc restores the allocator it saved: our hooks.
        tracemalloc.call_method0("stop").unwrap();
        assert_eq!(allocator(PYMEM_DOMAIN_OBJ), hooks);

        let started = Started::new(py, 64, 4096, false);
        let retained = call(&ns, "root", (20_000, 1000));
        let heap = Profile::new(&started.export_heap(), HEAP_SPACE);
        heap.assert_share(
            &[
                ("root", line("ROOT")),
                ("middle", line("MIDDLE")),
                ("leaf", line("LEAF")),
            ],
            0.97,
        );
        drop(retained);
        drop(started);
        assert_eq!(allocator(PYMEM_DOMAIN_OBJ), obj);
    });
}

/// Subinterpreters with their own GIL run the process-wide hooks concurrently with the main
/// interpreter. They are not profiled, and profiling the main interpreter is unaffected.
#[cfg(Py_3_12)]
#[test]
fn own_gil_subinterpreters_are_not_profiled() {
    let _serial = serial();
    Python::attach(|py| {
        let ns = workload(py);
        let (n, size) = (40_000usize, 1000usize);
        // Import outside the profiled section: imports have frames outside the workload.
        let threading = py.import("threading").unwrap();
        let interpreters = py
            .import("_interpreters")
            .or_else(|_| py.import("_xxsubinterpreters"))
            .unwrap();
        let started = Started::new(py, 64, 4096, true);
        let running = call(&ns, "start_subinterpreters", (interpreters, threading, 4));
        let retained = call(&ns, "root", (n, size));
        call(&ns, "join", (running.get_item(0).unwrap(),));
        let errors = running.get_item(1).unwrap();
        assert_eq!(errors.len().unwrap(), 0, "subinterpreters failed: {errors}");
        let allocations = take_samples();
        let heap = started.export_heap();
        drop(retained);
        drop(started);

        let object_size = getsizeof(py, &call(&ns, "leaf", (1, size)).get_item(0).unwrap());
        let stack = [
            ("root", line("ROOT")),
            ("middle", line("MIDDLE")),
            ("leaf", line("LEAF")),
        ];
        for (samples, value) in [(&allocations, ALLOC_SPACE), (&heap, HEAP_SPACE)] {
            let profile = Profile::new(samples, value);
            let sub = profile
                .stacks
                .keys()
                .filter(|stack| stack.iter().any(|(name, _)| name == "sub_work"))
                .count();
            assert_eq!(sub, 0, "subinterpreter stacks recorded\n{}", profile.dump());
            let expected = (n * object_size) as f64;
            let observed = profile.weight(&stack) as f64;
            assert!(
                (observed / expected - 1.0).abs() < 0.10,
                "value {value}: {observed} vs {expected} bytes on the main thread\n{}",
                profile.dump()
            );
        }
    });
}
