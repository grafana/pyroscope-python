//! Profiles Python code in an embedded interpreter.
//!
//! At an interval of 0 every allocation of the sizes used here is sampled, so the profiles are
//! exact. The Python code allocates with [`allocator`], whose functions cause no other allocation.

use pyo3::ffi::{PyMem_GetAllocator, PyMem_SetAllocator, PyMemAllocatorDomain, PyMemAllocatorEx};
use pyo3::prelude::*;
use pyroscope_pprof::TimeRange;
use pyroscope_pprof::proto::Profile;
use pyroscope_python_memalloc::{Config, MAX_FRAMES, StartError, snapshot, start, stop};
use std::collections::BTreeMap;
use std::ffi::{CStr, c_int, c_void};
use std::mem::MaybeUninit;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, UNIX_EPOCH};

const EXACT: Config = Config {
    interval: 0,
    max_frames: 128,
    mem_domain: false,
};

/// Functions for Python code that allocate one block each and keep it in a slot.
#[pymodule]
mod allocator {
    use super::*;

    static SLOTS: Mutex<[usize; 8]> = Mutex::new([0; 8]);

    fn replace(slot: usize, allocate: impl FnOnce(*mut c_void) -> *mut c_void) {
        let slot = &mut SLOTS.lock().unwrap()[slot];
        *slot = allocate(*slot as *mut c_void).addr();
    }

    #[pyfunction]
    fn malloc(slot: usize, size: usize) {
        replace(slot, |_| unsafe { pyo3::ffi::PyObject_Malloc(size) });
    }

    #[pyfunction]
    fn calloc(slot: usize, count: usize, size: usize) {
        replace(slot, |_| unsafe { pyo3::ffi::PyObject_Calloc(count, size) });
    }

    #[pyfunction]
    fn realloc(slot: usize, size: usize) {
        replace(slot, |old| unsafe {
            pyo3::ffi::PyObject_Realloc(old, size)
        });
    }

    #[pyfunction]
    fn realloc_in_place(slot: usize, size: usize) {
        replace(slot, |old| {
            let new = unsafe { pyo3::ffi::PyObject_Realloc(old, size) };
            assert_eq!(new, old);
            new
        });
    }

    #[pyfunction]
    fn realloc_without_success(slot: usize) {
        let block = SLOTS.lock().unwrap()[slot] as *mut c_void;
        let new = unsafe { pyo3::ffi::PyObject_Realloc(block, isize::MAX as usize) };
        assert!(new.is_null());
    }

    #[pyfunction]
    fn free(slot: usize) {
        replace(slot, |old| {
            unsafe { pyo3::ffi::PyObject_Free(old) };
            std::ptr::null_mut()
        });
    }

    #[pyfunction]
    fn mem_malloc(slot: usize, size: usize) {
        replace(slot, |_| unsafe { pyo3::ffi::PyMem_Malloc(size) });
    }

    #[pyfunction]
    fn mem_free(slot: usize) {
        replace(slot, |old| {
            unsafe { pyo3::ffi::PyMem_Free(old) };
            std::ptr::null_mut()
        });
    }

    /// Lets other threads run for a while.
    #[pyfunction]
    fn detach(py: Python<'_>) {
        py.detach(|| std::thread::sleep(Duration::from_millis(20)));
    }

    /// Allocates `count` blocks and never frees them.
    #[pyfunction]
    fn leak(count: usize, size: usize) {
        for _ in 0..count {
            assert!(!unsafe { pyo3::ffi::PyObject_Malloc(size) }.is_null());
        }
    }

    /// Allocates and frees `count` blocks, with at most `held` alive at a time. Every second one
    /// is `more` bytes larger.
    #[pyfunction]
    #[pyo3(signature = (count, size, held, more = 0))]
    fn churn(count: usize, size: usize, held: usize, more: usize) {
        let mut blocks = vec![std::ptr::null_mut(); held];
        for index in 0..count {
            let block = &mut blocks[index % held];
            unsafe { pyo3::ffi::PyObject_Free(*block) };
            *block = unsafe { pyo3::ffi::PyObject_Malloc(size + index % 2 * more) };
        }
        for block in blocks {
            unsafe { pyo3::ffi::PyObject_Free(block) };
        }
    }
}

/// The profiler is process-wide. A failed test can leave it running.
fn serialize() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    Python::initialize();
    Python::attach(stop);
    guard
}

/// Runs `source` without profiling it and returns its `main` function.
fn load<'py>(py: Python<'py>, source: &CStr) -> Bound<'py, PyAny> {
    let module = PyModule::from_code(py, source, c"test.py", c"test").unwrap();
    let functions = pyo3::wrap_pymodule!(allocator)(py);
    module.setattr("a", functions).unwrap();
    module.getattr("main").unwrap()
}

/// `alloc_objects`, `alloc_space`, `inuse_objects` and `inuse_space` of each stack. A stack is
/// written as `name:line` from root to leaf.
type Stacks = BTreeMap<String, Vec<i64>>;

fn take(py: Python<'_>, config: Config) -> Stacks {
    let snapshot = snapshot(py).expect("the profiler is running");
    let start = UNIX_EPOCH + Duration::from_secs(5);
    let time_range = TimeRange::new(start, start + Duration::from_secs(10)).unwrap();
    let Some(profile) = snapshot.into_profile(&time_range) else {
        return Stacks::new();
    };
    assert!(!profile.sample.is_empty());
    let strings = &profile.string_table;
    let types = profile.sample_type.iter().chain(&profile.period_type);
    let types: Vec<_> = types
        .map(|of| [of.r#type, of.unit].map(|index| strings[index as usize].as_str()))
        .collect();
    let expected = [
        ["alloc_objects", "count"],
        ["alloc_space", "bytes"],
        ["inuse_objects", "count"],
        ["inuse_space", "bytes"],
        ["space", "bytes"],
    ];
    assert_eq!(types, expected);
    assert_eq!(profile.period, config.interval as i64);
    assert_eq!(profile.time_nanos, 5_000_000_000);
    assert_eq!(profile.duration_nanos, 10_000_000_000);
    stacks(&profile)
}

fn stacks(profile: &Profile) -> Stacks {
    let string = |index: i64| profile.string_table[index as usize].as_str();
    let frame = |location: &u64| {
        let line = &profile.location[*location as usize - 1].line[0];
        let function = &profile.function[line.function_id as usize - 1];
        let file = match string(function.filename) {
            "test.py" => String::new(),
            other => format!("{other}:"),
        };
        format!("{file}{}:{}", string(function.name), line.line)
    };
    let mut stacks = Stacks::new();
    for sample in &profile.sample {
        let frames: Vec<_> = sample.location_id.iter().rev().map(frame).collect();
        let previous = stacks.insert(frames.join(" "), sample.value.clone());
        assert_eq!(previous, None, "{} is not unique", frames.join(" "));
    }
    stacks
}

fn expected<const N: usize>(stacks: [(&str, [i64; 4]); N]) -> Stacks {
    let entries = stacks.map(|(stack, values)| (stack.to_owned(), values.to_vec()));
    BTreeMap::from(entries)
}

/// Identifies the allocator of a domain. The hooks keep its context, but not its functions.
fn malloc_of(allocator: PyMemAllocatorEx) -> usize {
    allocator.malloc.unwrap() as usize
}

fn allocator_of(domain: PyMemAllocatorDomain) -> PyMemAllocatorEx {
    let mut allocator = MaybeUninit::uninit();
    // SAFETY: `PyMem_GetAllocator` writes the whole struct.
    unsafe {
        PyMem_GetAllocator(domain, allocator.as_mut_ptr());
        allocator.assume_init()
    }
}

/// Profiles one call of `source`'s `main` function. Checks that the hooks are uninstalled.
fn profile(config: Config, source: &CStr) -> Stacks {
    let _guard = serialize();
    let domains = [
        PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ,
        PyMemAllocatorDomain::PYMEM_DOMAIN_MEM,
    ];
    let allocators = || domains.map(|domain| malloc_of(allocator_of(domain)));
    Python::attach(|py| {
        let main = load(py, source);
        let original = allocators();
        start(py, config).unwrap();
        let result = main.call0();
        let stacks = take(py, config);
        stop(py);
        assert_eq!(allocators(), original);
        result.unwrap();
        stacks
    })
}

#[test]
fn records_complete_stacks() {
    // As deep as the deepest stack.
    let config = Config {
        max_frames: 4,
        ..EXACT
    };
    let stacks = profile(
        config,
        cr#"
def main():
    a.malloc(0, 1000)
    recursive(2)
    instance.method()
    closure()
    next(generator)
    naïve(); a.malloc(1, 1001)

def recursive(depth):
    if depth:
        return recursive(depth - 1)
    a.malloc(2, 1002)

class Class:
    def method(self):
        a.malloc(3, 1003)

def make():
    return lambda: a.malloc(4, 1004)

def outer(inner):
    yield from inner

def inner():
    a.malloc(5, 1005)
    yield

def naïve():
    a.malloc(6, 1006)

instance = Class()
closure = make()
generator = outer(inner())
"#,
    );
    let once = |size| [1, size, 1, size];
    let expected = expected([
        ("main:3", once(1000)),
        ("main:4 recursive:12 recursive:12 recursive:13", once(1002)),
        ("main:5 Class.method:17", once(1003)),
        ("main:6 make.<locals>.<lambda>:20", once(1004)),
        ("main:7 outer:23 inner:26", once(1005)),
        ("main:8", once(1001)),
        ("main:8 naïve:30", once(1006)),
    ]);
    assert_eq!(stacks, expected);
}

#[test]
fn replaces_only_the_frame_with_an_unreadable_name() {
    let stacks = profile(
        EXACT,
        c"
def main():
    plugin()

class Name(str):
    pass

source = 'def plugin(): leaf()'
exec(compile(source, Name('plugin.py'), 'exec'))

def leaf():
    a.malloc(0, 1000)
",
    );
    let stack = "main:3 <unknown>:<unknown>:0 leaf:12";
    assert_eq!(stacks, expected([(stack, [1, 1000, 1, 1000])]));
}

#[test]
fn replaces_what_is_beyond_the_frame_limit() {
    let source = c"
def main():
    recursive(nested)

def recursive(nested):
    if nested:
        return recursive(nested[0])
    a.malloc(0, 1000)

nested = ()
for _ in range(700):
    nested = nested,
";
    for max_frames in [1, 2, MAX_FRAMES] {
        let config = Config {
            max_frames,
            ..EXACT
        };
        let stack = "<truncated>:<truncated>:0".to_owned()
            + &" recursive:7".repeat(usize::from(max_frames) - 1)
            + " recursive:8";
        let expected = expected([(&stack, [1, 1000, 1, 1000])]);
        assert_eq!(profile(config, source), expected, "{max_frames}");
    }
}

#[test]
fn accounts_for_every_way_to_allocate_and_free() {
    let _guard = serialize();
    Python::attach(|py| {
        let main = load(
            py,
            c"
def main(step):
    if step == 0:
        a.malloc(0, 1000)
        a.calloc(1, 3, 1000)
        a.realloc(2, 5000)
        a.malloc(3, 100); a.free(3); a.malloc(3, 200); a.free(3)
        a.malloc(4, 500)
        a.realloc_in_place(4, 490)
    if step == 1:
        a.realloc(0, 2000)
        a.free(1)
        a.realloc_without_success(2)
    if step == 2:
        a.free(0)
        a.free(2)
        a.free(4)
",
        );
        start(py, EXACT).unwrap();
        let mut profiles = Vec::new();
        for step in 0..4 {
            main.call1((step,)).unwrap();
            profiles.push(take(py, EXACT));
        }
        stop(py);
        assert_eq!(
            profiles,
            [
                expected([
                    ("main:4", [1, 1000, 1, 1000]),
                    ("main:5", [1, 3000, 1, 3000]),
                    ("main:6", [1, 5000, 1, 5000]),
                    ("main:7", [2, 300, 0, 0]),
                    ("main:8", [1, 500, 0, 0]),
                    ("main:9", [1, 490, 1, 490]),
                ]),
                // What is still in use is reported again, what was allocated is not.
                expected([
                    ("main:6", [0, 0, 1, 5000]),
                    ("main:9", [0, 0, 1, 490]),
                    ("main:11", [1, 2000, 1, 2000]),
                ]),
                expected([]),
                expected([]),
            ]
        );
    });
}

#[test]
fn profiles_the_memory_domain_on_request() {
    let source = c"
def main():
    a.mem_malloc(0, 1000)
    a.malloc(1, 1001)
    a.mem_malloc(2, 1002)
    a.mem_free(2)
";
    let object = ("main:4", [1, 1001, 1, 1001]);
    assert_eq!(profile(EXACT, source), expected([object]));

    let config = Config {
        mem_domain: true,
        ..EXACT
    };
    let expected = if Python::attach(|py| py.version_info()) >= (3, 12) {
        expected([
            ("main:3", [1, 1000, 1, 1000]),
            object,
            ("main:5", [1, 1002, 0, 0]),
        ])
    } else {
        expected([object])
    };
    assert_eq!(profile(config, source), expected);
}

#[test]
fn marks_allocations_outside_of_python_code() {
    let _guard = serialize();
    Python::attach(|py| {
        start(py, EXACT).unwrap();
        // SAFETY: the thread is attached.
        unsafe { pyo3::ffi::PyObject_Free(pyo3::ffi::PyObject_Malloc(1000)) };
        let stacks = take(py, EXACT);
        stop(py);
        let expected = expected([("<unknown>:<no Python frames>:0", [1, 1000, 0, 0])]);
        assert_eq!(stacks, expected);
    });
}

#[test]
fn limits_the_samples_in_use() {
    let limit = i64::from(u16::MAX);
    let stacks = profile(EXACT, c"def main(): a.churn(70000, 100, 70000)");
    // Every block is freed again, but none was while the samples were at the limit.
    let expected = expected([("main:1", [limit, limit * 100, 0, 0])]);
    assert_eq!(stacks, expected);
}

#[test]
fn estimates_bytes_and_objects_from_samples() {
    let config = Config {
        interval: 4096,
        ..EXACT
    };
    let stacks = profile(
        config,
        c"
def main():
    a.churn(400000, 64, 1)
    a.churn(100000, 512, 1)
    a.churn(50000, 1500, 1, 1000)
    a.malloc(0, 10000000)
    a.leak(10000, 4096)
",
    );
    // At least 6200 samples in each loop: 5 standard deviations are at most 6.3%.
    let expected: [(_, [i64; 4]); 5] = [
        ("main:3", [400_000, 25_600_000, 0, 0]),
        ("main:4", [100_000, 51_200_000, 0, 0]),
        ("main:5", [50_000, 100_000_000, 0, 0]),
        ("main:6", [1, 10_000_000, 1, 10_000_000]),
        ("main:7", [10_000, 40_960_000, 10_000, 40_960_000]),
    ];
    assert_eq!(stacks.len(), expected.len(), "{stacks:?}");
    for (stack, expected) in expected {
        let values = stacks.get(stack);
        let values = values.unwrap_or_else(|| panic!("no {stack}: {stacks:?}"));
        for (value, expected) in values.iter().zip(expected) {
            let tolerance = expected.unsigned_abs() / 15;
            assert!(value.abs_diff(expected) <= tolerance, "{stack}: {stacks:?}");
        }
    }
}

/// The weight of a sample includes other allocations before it. The number of objects must not.
#[test]
fn estimates_objects_next_to_smaller_ones() {
    let config = Config {
        interval: 4096,
        ..EXACT
    };
    let stacks = profile(
        config,
        c"
rounds = iter([None] * 20000)

def main():
    for _ in rounds:
        a.churn(64, 256, 1)
        a.churn(1, 4096, 1)
",
    );
    let stacks: Vec<_> = stacks
        .iter()
        .map(|(stack, values)| (stack.as_str(), values))
        .collect();
    let [("main:6", small), ("main:7", large)] = stacks[..] else {
        panic!("{stacks:?}");
    };
    // 5 standard deviations are 2.7% of the large ones.
    assert!(small[0].abs_diff(1_280_000) < 38_400, "{stacks:?}");
    assert!(large[0].abs_diff(20_000) < 600, "{stacks:?}");
    // All but what was allocated after the last sample.
    assert!(
        (small[1] + large[1]).abs_diff(409_600_000) < 100_000,
        "{stacks:?}"
    );
}

/// numpy reports the errors that it finds on its thread, whoever made them.
#[test]
fn sets_no_floating_point_error_flag() {
    unsafe extern "C" {
        safe fn feclearexcept(errors: c_int) -> c_int;
        safe fn fetestexcept(errors: c_int) -> c_int;
    }
    // FE_INVALID, FE_DIVBYZERO, FE_OVERFLOW and FE_UNDERFLOW.
    let errors = match cfg!(target_arch = "x86_64") {
        true => 0b11101,
        false => 0b1111,
    };
    for interval in [0, 1, 4096] {
        let config = Config { interval, ..EXACT };
        feclearexcept(errors);
        // Only an empty block that follows a sample can be sampled.
        let stacks = profile(
            config,
            c"
def main():
    for _ in range(200):
        a.leak(1, 100)
        a.leak(1, 0)
",
        );
        assert_eq!(fetestexcept(errors), 0, "{interval}: {stacks:?}");
    }
}

#[test]
fn rejects_invalid_starts() {
    let _guard = serialize();
    Python::attach(|py| {
        assert!(snapshot(py).is_none());
        for max_frames in [0, MAX_FRAMES + 1] {
            let config = Config {
                max_frames,
                ..EXACT
            };
            assert_eq!(start(py, config), Err(StartError::MaxFrames));
        }
        let config = Config {
            interval: u64::from(u32::MAX) + 1,
            ..EXACT
        };
        assert_eq!(start(py, config), Err(StartError::Interval));
        start(py, EXACT).unwrap();
        assert_eq!(start(py, EXACT), Err(StartError::AlreadyRunning));
        stop(py);
        stop(py);
        assert!(snapshot(py).is_none());
    });
}

/// Another tool may wrap the hooks while they are installed and put them back after they were
/// uninstalled, as tracemalloc does when it is stopped last.
#[test]
fn survives_another_tool_that_puts_the_hooks_back() {
    let source = c"def main(): a.malloc(0, 1000)";
    let _guard = serialize();
    Python::attach(|py| {
        let main = load(py, source);
        let object_allocator = || allocator_of(PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ);
        let original = object_allocator();
        start(py, EXACT).unwrap();
        let mut hooks = object_allocator();
        assert_ne!(malloc_of(hooks), malloc_of(original));
        stop(py);
        assert_eq!(malloc_of(object_allocator()), malloc_of(original));

        // SAFETY: the hooks stay valid after `stop`.
        unsafe { PyMem_SetAllocator(PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ, &mut hooks) };
        main.call0().unwrap();
        start(py, EXACT).unwrap();
        main.call0().unwrap();
        let stacks = take(py, EXACT);
        stop(py);
        assert_eq!(malloc_of(object_allocator()), malloc_of(original));
        assert_eq!(stacks, expected([("main:1", [1, 1000, 1, 1000])]));
    });
}

/// Profiles `function` of the main interpreter `rounds` times, while three threads allocate, each
/// in an interpreter of its own. Interpreters can have their own GIL since CPython 3.12.
fn profile_next_to_other_interpreters(own_gil: bool, function: &str, rounds: usize) {
    let source = cr#"
import os, sys, threading
def main(): a.malloc(0, 1000); a.free(0)
def detach(): a.malloc(0, 1000); a.detach(); a.free(0)

def begin(own_gil):
    global threads, stop
    if sys.version_info >= (3, 13):
        from _interpreters import create, exec as run
        interpreters = [create("isolated" if own_gil else "legacy") for _ in range(3)]
    else:
        from _xxsubinterpreters import create, run_string as run
        interpreters = [create(isolated=own_gil) for _ in range(3)]
    started, start = os.pipe()
    stopped, stop = os.pipe()
    os.set_blocking(stopped, False)
    code = f"""if True:
        import os
        os.write({start}, b".")
        while True:
            try:
                assert os.read({stopped}, 1) == b""
                break
            except BlockingIOError:
                [bytes(1000) for _ in range(100)]
        """
    threads = [threading.Thread(target=run, args=(each, code)) for each in interpreters]
    for thread in threads:
        thread.start()
    for _ in threads:
        assert os.read(started, 1) == b"."

def end():
    os.close(stop)
    for thread in threads:
        thread.join()
"#;
    let _guard = serialize();
    Python::attach(|py| {
        let main = load(py, source);
        let functions = main.getattr("__globals__").unwrap();
        let get = |name: &str| functions.get_item(name).unwrap();
        get("begin").call1((own_gil,)).unwrap();
        let profiled = get(function);
        let line = if function == "main" { 3 } else { 4 };
        let expected = expected([(&*format!("{function}:{line}"), [1, 1000, 0, 0])]);
        for _ in 0..rounds {
            start(py, EXACT).unwrap();
            profiled.call0().unwrap();
            let stacks = take(py, EXACT);
            stop(py);
            assert_eq!(stacks, expected);
        }
        get("end").call0().unwrap();
    });
}

#[test]
fn ignores_other_interpreters() {
    for own_gil in [false, true] {
        profile_next_to_other_interpreters(own_gil, "detach", 5);
    }
}

#[test]
fn starts_and_stops_while_other_interpreters_allocate() {
    profile_next_to_other_interpreters(true, "main", 10_000);
}
