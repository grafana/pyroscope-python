use super::heap;
use super::traceback::{TRACEBACK_MAX_NFRAME, Traceback};
use crate::encode::pprof::StringTable;
use crate::encode::pprof::TimeRange;
use crate::encode::pprof::proto::Profile;
use prost::Message;
use pyo3::ffi::PyMemAllocatorDomain;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyModule, PyString};
use pyroscope_python_offsets as layout;
use pyroscope_python_resolve::{Direct, Lines, PYO3Types, Resolver};
use pyroscope_python_unwind::{self as unwind, Frame as WalkedFrame};
use std::ffi::{CStr, CString, c_void};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

const SOURCE: &str = include_str!("../../../scripts/tests/memalloc_stacks.py");

static LOCK: Mutex<()> = Mutex::new(());

static MAX_NFRAME: AtomicU16 = AtomicU16::new(128);

const SIZE: usize = 48;
const WEIGHTED_SIZE: usize = 4096;

pub(super) type Frame = (String, String, i64);
pub(super) type Sample = (Vec<Frame>, Vec<i64>);

fn alloc_values() -> Vec<i64> {
    vec![85, WEIGHTED_SIZE as i64, 0, 0]
}

pub(super) fn lock() -> std::sync::MutexGuard<'static, ()> {
    Python::initialize();
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    take_samples();
    guard
}

pub(super) fn in_child_process(name: &str, envs: &[(&str, &str)]) -> bool {
    const CHILD: &str = "PYROSCOPE_TEST_CHILD";
    if std::env::var_os(CHILD).is_some_and(|test| test == name) {
        return true;
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD, name)
        .envs(envs.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let read = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = pipe.read_to_string(&mut text);
            text
        })
    };
    let stdout = read(Box::new(child.stdout.take().unwrap()));
    let stderr = read(Box::new(child.stderr.take().unwrap()));
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let (stdout, stderr) = (stdout.join().unwrap(), stderr.join().unwrap());
    assert!(
        status.is_some_and(|status| status.success())
            && stdout.contains("test result: ok. 1 passed"),
        "{name} in a child process: {status:?} (None: timed out)\n\
         stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    false
}

pub(super) fn take_samples() -> Vec<Sample> {
    let time_range = TimeRange::new(UNIX_EPOCH, UNIX_EPOCH + Duration::from_secs(1)).unwrap();
    let Some(bytes) = super::dump_pprof(512 * 1024, &time_range) else {
        return Vec::new();
    };
    let profile = Profile::decode(bytes.as_slice()).unwrap();
    let string = |index: i64| profile.string_table[index as usize].clone();
    let mut samples: Vec<Sample> = profile
        .sample
        .iter()
        .map(|sample| {
            let stack = sample
                .location_id
                .iter()
                .rev()
                .map(|id| {
                    let location = profile.location.iter().find(|l| l.id == *id).unwrap();
                    assert_eq!(location.line.len(), 1, "{profile:#?}");
                    let line = &location.line[0];
                    let function = profile
                        .function
                        .iter()
                        .find(|f| f.id == line.function_id)
                        .unwrap();
                    (string(function.name), string(function.filename), line.line)
                })
                .collect();
            (stack, sample.value.clone())
        })
        .collect();
    samples.sort();
    samples
}

#[pyfunction]
fn collect() -> Vec<Sample> {
    let max_nframe = MAX_NFRAME.load(Ordering::Relaxed);
    let tb = collect_traceback(max_nframe, PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ);
    tb.sample.export_sample();
    take_samples()
}

fn collect_traceback(max_nframe: u16, domain: PyMemAllocatorDomain) -> Traceback {
    unsafe {
        Traceback::new(
            SIZE,
            WEIGHTED_SIZE,
            max_nframe,
            domain,
            pyo3::ffi::PyThreadState_Get(),
        )
    }
}

fn source_line(marker: &str) -> i64 {
    let lines: Vec<_> = SOURCE
        .lines()
        .enumerate()
        .filter(|(_, line)| {
            line.split_once("# ")
                .is_some_and(|(_, label)| label == marker)
        })
        .map(|(index, _)| index as i64 + 1)
        .collect();
    assert_eq!(lines.len(), 1, "expected one source marker {marker:?}");
    lines[0]
}

fn module<'py>(py: Python<'py>, filename: &str, name: &str) -> Bound<'py, PyModule> {
    let module = PyModule::from_code(
        py,
        &CString::new(SOURCE).unwrap(),
        &CString::new(filename).unwrap(),
        &CString::new(name).unwrap(),
    )
    .unwrap();
    module
        .add_function(wrap_pyfunction!(collect, &module).unwrap())
        .unwrap();
    module
}

fn call<'py>(
    module: &Bound<'py, PyModule>,
    entry: &str,
    args: impl pyo3::call::PyCallArgs<'py>,
) -> Vec<Sample> {
    module
        .getattr(entry)
        .unwrap()
        .call1(args)
        .unwrap_or_else(|error| panic!("{entry}: {error}"))
        .extract()
        .unwrap()
}

pub(super) fn dropped(reason: &str) -> Frame {
    (format!("[dropped: {reason}]"), String::new(), 0)
}

#[test]
fn walks_real_cpython_stack_shapes() {
    let _guard = lock();
    MAX_NFRAME.store(128, Ordering::Relaxed);
    Python::attach(|py| {
        for (index, filename) in ["memalloc_stacks.py", "memalloc_stacks_é.py"]
            .into_iter()
            .enumerate()
        {
            let module = module(py, filename, &format!("memalloc_stacks_{index}"));
            let frame = |name: &str, marker: &str| -> Frame {
                (
                    name.into(),
                    filename.into(),
                    source_line(&format!("call: {marker}")),
                )
            };
            let mut comprehension = vec![frame("comprehension", "comprehension")];
            if !cfg!(Py_3_12) {
                comprehension.push(frame("comprehension.<locals>.<listcomp>", "comprehension"));
            }
            let cases = [
                ("direct", vec![frame("direct", "direct")]),
                (
                    "nested",
                    vec![
                        frame("nested", "nested"),
                        frame("nested.<locals>.outer", "outer"),
                        frame("nested.<locals>.outer.<locals>.inner", "inner"),
                    ],
                ),
                (
                    "methods",
                    vec![
                        frame("methods", "methods"),
                        frame("Klass.method", "method"),
                        frame("Klass.helper", "helper"),
                        frame("Klass.static", "static"),
                    ],
                ),
                (
                    "generators",
                    vec![
                        frame("generators", "generators"),
                        frame("generator_outer", "generator_outer"),
                        frame("generator_leaf", "generator_leaf"),
                    ],
                ),
                (
                    "coroutines",
                    vec![
                        frame("coroutines", "coroutines"),
                        frame("coroutine_outer", "coroutine_outer"),
                        frame("coroutine_leaf", "coroutine_leaf"),
                    ],
                ),
                (
                    "non_ascii",
                    vec![
                        frame("non_ascii", "non_ascii"),
                        frame("Ünicode.method", "Ünicode.method"),
                        frame("café", "café"),
                    ],
                ),
                (
                    "lambdas",
                    vec![
                        frame("lambdas", "lambdas"),
                        frame("lambdas.<locals>.<lambda>", "lambdas"),
                    ],
                ),
                ("comprehension", comprehension),
                ("exceptions", vec![frame("exceptions", "exceptions")]),
            ];
            for (entry, expected) in cases {
                assert_eq!(
                    call(&module, entry, ()),
                    vec![(expected, alloc_values())],
                    "{filename}: {entry}"
                );
            }
            for depth in [0, 1, 3] {
                let mut expected = vec![frame("c_reentry", "c_reentry"); depth];
                expected.push((
                    "c_reentry".into(),
                    filename.into(),
                    source_line("leaf: c_reentry"),
                ));
                assert_eq!(
                    call(&module, "c_reentry", (depth,)),
                    vec![(expected, alloc_values())],
                    "{filename}: c_reentry({depth})"
                );
            }
        }
    });
}

fn recursive_stack(entry: &str, depth: usize, max_nframe: usize) -> Vec<Frame> {
    if depth + 1 > max_nframe {
        return vec![dropped("truncated")];
    }
    let call = (
        entry.into(),
        "memalloc_stacks.py".into(),
        source_line(&format!("call: {entry}")),
    );
    let leaf = (
        entry.into(),
        "memalloc_stacks.py".into(),
        source_line(&format!("leaf: {entry}")),
    );
    let mut stack = vec![call; depth];
    stack.push(leaf);
    stack
}

#[test]
fn truncates_deep_stacks() {
    let _guard = lock();
    Python::attach(|py| {
        let module = module(py, "memalloc_stacks.py", "memalloc_stacks_deep");
        for (max_nframe, depth) in [
            (1, 0),
            (1, 5),
            (50, 120),
            (128, 127),
            (TRACEBACK_MAX_NFRAME, 700),
        ] {
            MAX_NFRAME.store(max_nframe, Ordering::Relaxed);
            let max_nframe = usize::from(max_nframe);
            assert_eq!(
                call(&module, "recursive", (depth,)),
                vec![(
                    recursive_stack("recursive", depth, max_nframe),
                    alloc_values()
                )],
                "recursive({depth}) with max_nframe {max_nframe}"
            );
        }
        MAX_NFRAME.store(50, Ordering::Relaxed);
        assert_eq!(
            call(&module, "recursive", (48,)),
            vec![(recursive_stack("recursive", 48, 50), alloc_values())]
        );
    });
    MAX_NFRAME.store(128, Ordering::Relaxed);
}

#[test]
fn caps_the_frames_walked_including_skipped_ones() {
    let _guard = lock();
    let samples = std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(|| {
            Python::attach(|py| {
                let module = module(py, "memalloc_stacks.py", "memalloc_stacks_walked");
                MAX_NFRAME.store(TRACEBACK_MAX_NFRAME, Ordering::Relaxed);
                let samples = call(&module, "c_reentry", (550,));
                MAX_NFRAME.store(128, Ordering::Relaxed);
                samples
            })
        })
        .unwrap()
        .join()
        .unwrap();
    let kept = if cfg!(Py_3_12) {
        usize::from(TRACEBACK_MAX_NFRAME) / 2
    } else {
        usize::from(TRACEBACK_MAX_NFRAME)
    };
    assert_eq!(
        samples,
        vec![(recursive_stack("c_reentry", 550, kept), alloc_values())]
    );
}

#[test]
fn reports_a_thread_without_python_frames() {
    let _guard = lock();
    let samples = std::thread::spawn(|| {
        Python::attach(|_| {
            let tb = collect_traceback(128, PyMemAllocatorDomain::PYMEM_DOMAIN_MEM);
            tb.sample.export_sample();
            take_samples()
        })
    })
    .join()
    .unwrap();
    assert_eq!(
        samples,
        vec![(vec![dropped("empty_stack")], alloc_values())]
    );
}

#[pyfunction]
fn heap_track(ptr: usize, size: usize) {
    unsafe {
        heap::memalloc_heap_track(
            128,
            ptr as *mut c_void,
            size,
            PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ,
        );
    }
}

const HEAP_SOURCE: &CStr = c"def heap_leaf(ptr, size):
    heap_track(ptr, size)
def big(ptr):
    heap_leaf(ptr, 3000)
def small(ptr):
    heap_leaf(ptr, 1000)
def sized(ptr, size):
    heap_leaf(ptr, size)
";

fn heap_stack(entry: &str, line: i64) -> Vec<Frame> {
    vec![
        (entry.to_owned(), "<string>".to_owned(), line),
        ("heap_leaf".to_owned(), "<string>".to_owned(), 2),
    ]
}

fn heap_module(py: Python<'_>) -> Bound<'_, PyModule> {
    let module = PyModule::new(py, "memalloc_heap").unwrap();
    module
        .add_function(wrap_pyfunction!(heap_track, &module).unwrap())
        .unwrap();
    py.run(HEAP_SOURCE, Some(&module.dict()), None).unwrap();
    module
}

fn heap_untrack(ptr: usize) {
    unsafe { heap::memalloc_heap_untrack_no_cpython(ptr as *mut c_void) };
}

fn take_heap_samples(py: Python<'_>) -> Vec<Sample> {
    heap::memalloc_heap_no_cpython(py);
    take_samples()
}

#[test]
fn tracks_untracks_and_exports_heap_samples() {
    let _guard = lock();
    Python::attach(|py| {
        let module = heap_module(py);
        let call = |entry: &str, args: (usize,)| {
            module.getattr(entry).unwrap().call1(args).unwrap();
        };
        let big = heap_stack("big", 4);
        let small = heap_stack("small", 6);
        assert!(heap::memalloc_heap_tracker_init_no_cpython(py, 0));
        assert!(!heap::memalloc_heap_tracker_init_no_cpython(py, 4096));

        call("big", (0x1000,));
        assert_eq!(take_samples(), vec![(big.clone(), vec![1, 3000, 0, 0])]);
        call("small", (0x2000,));
        assert_eq!(take_samples(), vec![(small.clone(), vec![1, 1000, 0, 0])]);

        let both = vec![
            (big.clone(), vec![0, 0, 1, 3000]),
            (small.clone(), vec![0, 0, 1, 1000]),
        ];
        assert_eq!(take_heap_samples(py), both);
        assert_eq!(take_heap_samples(py), both);

        heap_untrack(0x1000);
        assert_eq!(
            take_heap_samples(py),
            vec![(small.clone(), vec![0, 0, 1, 1000])]
        );
        heap_untrack(0x1000);
        heap_untrack(0x3000);
        assert_eq!(
            take_heap_samples(py),
            vec![(small.clone(), vec![0, 0, 1, 1000])]
        );

        heap_untrack(0x2000);
        call("big", (0x2000,));
        assert_eq!(take_samples(), vec![(big.clone(), vec![1, 3000, 0, 0])]);
        assert_eq!(
            take_heap_samples(py),
            vec![(big.clone(), vec![0, 0, 1, 3000])]
        );

        heap::memalloc_heap_tracker_deinit_no_cpython(py);
        assert_eq!(take_heap_samples(py), vec![]);
        heap::memalloc_heap_tracker_deinit_no_cpython(py);
        call("small", (0x4000,));
        heap_untrack(0x4000);
        assert_eq!(take_heap_samples(py), vec![]);
    });
}

#[test]
fn weights_heap_samples_with_the_bytes_since_the_last_sample() {
    let _guard = lock();
    let heap_count = 10;
    let sized = heap_stack("sized", 8);
    Python::attach(|py| {
        let module = heap_module(py);
        assert!(heap::memalloc_heap_tracker_init_no_cpython(py, 1024));
        let mut sampled = Vec::new();
        for index in 0..14 {
            module
                .getattr("sized")
                .unwrap()
                .call1((0x10000 + index * 16, 100))
                .unwrap();
            for (stack, values) in take_samples() {
                assert_eq!(stack, sized);
                sampled.push((index, values));
            }
        }
        assert_eq!(
            sampled,
            vec![
                (0, vec![1, 100, 0, 0]),
                (1, vec![1, 100, 0, 0]),
                (4, vec![3, 300, 0, 0]),
                (13, vec![9, 900, 0, 0]),
            ]
        );
        assert_eq!(
            take_heap_samples(py),
            vec![(sized.clone(), vec![0, 0, 4 * heap_count, 1400])]
        );
        for index in [2, 3, 5] {
            heap_untrack(0x10000 + index * 16);
        }
        heap_untrack(0x10000 + 4 * 16);
        assert_eq!(
            take_heap_samples(py),
            vec![(sized.clone(), vec![0, 0, 3 * heap_count, 1100])]
        );

        let outer = super::reentrant::ReentrantGuard::acquire().unwrap();
        module
            .getattr("sized")
            .unwrap()
            .call1((0x20000, 500))
            .unwrap();
        drop(outer);
        assert_eq!(take_samples(), vec![]);
        module
            .getattr("sized")
            .unwrap()
            .call1((0x20010, 100))
            .unwrap();
        assert_eq!(take_samples(), vec![(sized.clone(), vec![6, 600, 0, 0])]);
        heap_untrack(0x20000);
        assert_eq!(
            take_heap_samples(py),
            vec![(sized.clone(), vec![0, 0, 4 * heap_count, 1700])]
        );
        heap::memalloc_heap_tracker_deinit_no_cpython(py);
    });
}

#[test]
fn counts_a_dropped_sample_once_across_exports() {
    let _guard = lock();
    MAX_NFRAME.store(2, Ordering::Relaxed);
    Python::attach(|py| {
        let module = module(py, "memalloc_stacks.py", "memalloc_stacks_marker");
        py.run(
            c"def keep(depth):\n    if depth:\n        return keep(depth - 1)\n    collect_kept()\n",
            Some(&module.dict()),
            None,
        )
        .unwrap();
        static KEPT: Mutex<Option<Traceback>> = Mutex::new(None);
        #[pyfunction]
        fn collect_kept() {
            let tb = collect_traceback(
                MAX_NFRAME.load(Ordering::Relaxed),
                PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ,
            );
            *KEPT.lock().unwrap() = Some(tb);
        }
        module
            .add_function(wrap_pyfunction!(collect_kept, &module).unwrap())
            .unwrap();
        module.getattr("keep").unwrap().call1((4,)).unwrap();
        let mut tb = KEPT.lock().unwrap().take().unwrap();
        assert!(tb.sample.frames().is_empty());
        tb.sample.export_sample();
        assert_eq!(
            take_samples(),
            vec![(vec![dropped("truncated")], alloc_values())]
        );
        tb.sample.reset_alloc();
        tb.sample.push_heap(WEIGHTED_SIZE, 1);
        tb.sample.export_sample();
        assert_eq!(take_samples(), vec![]);
        assert_eq!(tb.sample.values().heap_count, 1);
        tb.sample.clear();
        assert!(tb.sample.frames().is_empty());
    });
    MAX_NFRAME.store(128, Ordering::Relaxed);
}

#[test]
fn keeps_exactly_the_room_of_the_walked_frames() {
    let _guard = lock();
    Python::attach(|py| {
        let module = module(py, "memalloc_stacks.py", "memalloc_stacks_room");
        py.run(
            c"def walk(depth):\n    if depth:\n        return walk(depth - 1)\n    walk_into()\n",
            Some(&module.dict()),
            None,
        )
        .unwrap();
        static WALKED: Mutex<Option<Traceback>> = Mutex::new(None);
        #[pyfunction]
        fn walk_into() {
            let mut walked = WALKED.lock().unwrap();
            match walked.as_mut() {
                None => {
                    *walked = Some(collect_traceback(
                        128,
                        PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ,
                    ))
                }
                Some(tb) => {
                    tb.sample.clear();
                    unsafe {
                        tb.init_sample(
                            SIZE,
                            WEIGHTED_SIZE,
                            128,
                            PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ,
                            pyo3::ffi::PyThreadState_Get(),
                        )
                    }
                }
            }
        }
        module
            .add_function(wrap_pyfunction!(walk_into, &module).unwrap())
            .unwrap();
        let walk = |depth: usize| {
            module.getattr("walk").unwrap().call1((depth,)).unwrap();
            let walked = WALKED.lock().unwrap();
            let tb = walked.as_ref().unwrap();
            tb.sample.export_sample();
            let mut stack = vec![("walk".to_owned(), "<string>".to_owned(), 3); depth];
            stack.push(("walk".to_owned(), "<string>".to_owned(), 4));
            if depth >= 128 {
                stack.clear();
            }
            assert_eq!(tb.sample.frames().len(), stack.len());
            if stack.is_empty() {
                stack.push(dropped("truncated"));
            }
            assert_eq!(take_samples(), vec![(stack, alloc_values())]);
            (tb.sample.frames_capacity(), tb.sample.frames().as_ptr())
        };
        let (room, frames) = walk(10);
        assert_eq!(room, 11);
        assert_eq!(walk(4), (11, frames));
        assert_eq!(walk(10), (11, frames));
        assert_eq!(walk(30).0, 31);
        assert_eq!(walk(200).0, 31);
        assert_eq!(walk(500).0, 31);
        *WALKED.lock().unwrap() = None;
    });
}

#[test]
fn resolves_names_of_every_string_kind() {
    let _guard = lock();
    Python::attach(|py| {
        let module = module(py, "memalloc_stacks.py", "memalloc_stacks_names");
        py.run(
            c"def probe():\n    return collect()\nS = type('S', (str,), {})\n",
            Some(&module.dict()),
            None,
        )
        .unwrap();
        let code = module
            .getattr("probe")
            .unwrap()
            .getattr("__code__")
            .unwrap();
        let function_type = py.eval(c"type(lambda: 0)", None, None).unwrap();
        let subclass = module.getattr("S").unwrap();
        let long = "a".repeat(10_000);
        for text in ["ascii text", "", &long, "café", "中文", "🐍", "é中🐍"] {
            for name in [
                PyString::new(py, text).into_any(),
                subclass.call1((text,)).unwrap(),
            ] {
                let names = PyDict::new(py);
                names.set_item("co_qualname", &name).unwrap();
                names.set_item("co_filename", &name).unwrap();
                let code = code.call_method("replace", (), Some(&names)).unwrap();
                for field in ["co_qualname", "co_filename"] {
                    assert!(code.getattr(field).unwrap().get_type().is(name.get_type()));
                }
                let probe = function_type.call1((code, module.dict())).unwrap();
                let samples: Vec<Sample> = probe.call0().unwrap().extract().unwrap();
                assert_eq!(
                    samples,
                    vec![(vec![(text.into(), text.into(), 2)], alloc_values())],
                    "{name:?}"
                );
            }
        }
    });
}

#[repr(C, align(16))]
struct Fake([u8; 256]);

impl Fake {
    fn new() -> Box<Self> {
        Box::new(Self([0; 256]))
    }

    fn set<T>(&mut self, offset: usize, value: T) {
        assert!(offset + size_of::<T>() <= self.0.len());
        unsafe {
            self.0
                .as_mut_ptr()
                .add(offset)
                .cast::<T>()
                .write_unaligned(value)
        }
    }

    fn address(&self) -> usize {
        self.0.as_ptr() as usize
    }
}

struct FakeThread {
    tstate: Box<Fake>,
    _cframe: Box<Fake>,
    frame: Box<Fake>,
}

impl FakeThread {
    fn new(code: usize) -> Self {
        let mut frame = Fake::new();
        frame.set(layout::EXECUTABLE, code);
        let mut tstate = Fake::new();
        #[cfg_attr(Py_3_13, allow(unused_mut))]
        let mut cframe = Fake::new();
        #[cfg(Py_3_13)]
        tstate.set(layout::THREAD_FRAME, frame.address());
        #[cfg(not(Py_3_13))]
        {
            cframe.set(layout::CFRAME_FRAME, frame.address());
            tstate.set(layout::THREAD_FRAME, cframe.address());
        }
        Self {
            tstate,
            _cframe: cframe,
            frame,
        }
    }

    fn walk(&self) -> Result<Option<WalkedFrame>, unwind::Error> {
        let mut frames = [WalkedFrame::default(); 1];
        let stack =
            unsafe { unwind::unwind_thread_state::<Direct>(self.tstate.address(), &mut frames) };
        match stack {
            Ok(stack) => {
                assert_eq!(stack.len(), 1);
                Ok(Some(stack[0]))
            }
            Err(unwind::Error::EmptyStack) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn sample(&self) -> Vec<Sample> {
        let tb = unsafe {
            Traceback::new(
                SIZE,
                WEIGHTED_SIZE,
                128,
                PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ,
                self.tstate.address() as *mut _,
            )
        };
        tb.sample.export_sample();
        take_samples()
    }
}

fn code_units(code: &Bound<'_, PyAny>) -> usize {
    code.as_ptr() as usize + layout::CO_CODE_ADAPTIVE
}

fn positions(code: &Bound<'_, PyAny>) -> Vec<Option<i32>> {
    let lines: Vec<Option<i32>> = code
        .call_method0("co_positions")
        .unwrap()
        .try_iter()
        .unwrap()
        .map(|position| position.unwrap().get_item(0).unwrap().extract().unwrap())
        .collect();
    assert_eq!(
        lines.len(),
        code.getattr("co_code").unwrap().len().unwrap() / layout::CODEUNIT_SIZE
    );
    lines
}

#[test]
fn skips_shim_and_non_code_frames() {
    let _guard = lock();
    Python::attach(|py| {
        let module = module(py, "memalloc_stacks.py", "memalloc_stacks_skip");
        let code = module
            .getattr("closure")
            .unwrap()
            .getattr("__code__")
            .unwrap();
        let address = code.as_ptr() as usize;
        let instr = code_units(&code) + layout::CODEUNIT_SIZE;

        #[cfg(Py_3_12)]
        {
            let owners: &[u8] = if cfg!(Py_3_14) && !cfg!(Py_3_15) {
                &[0, 1, 2, 3, 4]
            } else {
                &[0, 1, 2, 3]
            };
            for &owner in owners {
                let mut thread = FakeThread::new(address);
                thread.frame.set(layout::OWNER, owner);
                thread.frame.set(layout::INSTR, instr);
                assert_eq!(
                    thread.walk(),
                    Ok((owner <= 2).then_some(WalkedFrame {
                        code: address,
                        instr
                    })),
                    "owner {owner}"
                );
            }
        }

        let mut thread = FakeThread::new(address);
        thread.frame.set(layout::INSTR, instr);
        #[cfg(Py_3_14)]
        for tag in 1..=layout::EXECUTABLE_TAG_BITS {
            thread.frame.set(layout::EXECUTABLE, address | tag);
            assert_eq!(
                thread.walk(),
                Ok(Some(WalkedFrame {
                    code: address,
                    instr
                })),
                "tag {tag}"
            );
        }
        thread.frame.set(layout::EXECUTABLE, address);
        let line = positions(&code)[1].unwrap_or(0);
        assert_eq!(
            thread.sample(),
            vec![(
                vec![("closure".into(), "memalloc_stacks.py".into(), line.into())],
                alloc_values()
            )]
        );
        let unknown = dropped("invalid_code_type");
        for executable in [0, py.None().as_ptr() as usize] {
            thread.frame.set(layout::EXECUTABLE, executable);
            assert_eq!(thread.walk(), Err(unwind::Error::InvalidCodeType));
            assert_eq!(
                thread.sample(),
                vec![(vec![unknown.clone()], alloc_values())]
            );
        }
        #[cfg(Py_3_12)]
        {
            thread.frame.set(layout::EXECUTABLE, address);
            thread.frame.set(layout::OWNER, 3u8);
            assert_eq!(thread.walk(), Ok(None));
            assert_eq!(
                thread.sample(),
                vec![(vec![dropped("empty_stack")], alloc_values())]
            );
        }
    });
}

fn code_objects<'py>(module: &Bound<'py, PyModule>) -> Vec<Bound<'py, PyAny>> {
    let py = module.py();
    let mut pending: Vec<_> = module
        .dict()
        .values()
        .iter()
        .filter_map(|value| value.getattr("__code__").ok())
        .collect();
    for class in ["Klass", "Ünicode"] {
        for value in module
            .getattr(class)
            .unwrap()
            .getattr("__dict__")
            .unwrap()
            .call_method0("values")
            .unwrap()
            .try_iter()
            .unwrap()
        {
            let value = value.unwrap();
            let function = value.getattr("__func__").unwrap_or(value);
            if let Ok(code) = function.getattr("__code__") {
                pending.push(code);
            }
        }
    }
    let code_type = py.eval(c"type((lambda: 0).__code__)", None, None).unwrap();
    let mut codes = Vec::new();
    while let Some(code) = pending.pop() {
        for constant in code.getattr("co_consts").unwrap().try_iter().unwrap() {
            let constant = constant.unwrap();
            if constant.is_instance(&code_type).unwrap() {
                pending.push(constant);
            }
        }
        codes.push(code);
    }
    codes
}

#[test]
fn resolves_the_line_of_every_code_unit_of_live_code() {
    let _guard = lock();
    Python::attach(|py| {
        let module = module(py, "memalloc_stacks.py", "memalloc_stacks_lines");
        let codes = code_objects(&module);
        let (mut units, mut unmapped) = (0, 0);
        let mut resolver = Resolver::<PYO3Types, Direct>::new(Lines::LastInstruction);
        let mut strings = StringTable::new();
        for code in &codes {
            let first_line: i32 = code.getattr("co_firstlineno").unwrap().extract().unwrap();
            let lines = positions(code);
            let mut line = |unit: isize| {
                let frame = WalkedFrame {
                    code: code.as_ptr() as usize,
                    instr: code_units(code)
                        .wrapping_add_signed(unit * layout::CODEUNIT_SIZE as isize),
                };
                let frames = unsafe { resolver.resolve_stack(&[frame], &mut strings) }.unwrap();
                frames[0].line.max(0)
            };
            assert_eq!(line(-1), first_line, "{code:?}");
            for (index, expected) in lines.iter().enumerate() {
                unmapped += usize::from(expected.is_none());
                assert_eq!(
                    line(index as isize),
                    expected.unwrap_or(0),
                    "{code:?} code unit {index}: {lines:?}"
                );
                units += 1;
            }
        }
        assert!(
            codes.len() > 20 && units > 500 && unmapped > 0,
            "{} code objects, {units} code units, {unmapped} unmapped",
            codes.len()
        );
    });
}
