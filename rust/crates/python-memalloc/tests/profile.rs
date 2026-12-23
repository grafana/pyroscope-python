//! Profiles Python code in an embedded interpreter.
//!
//! At an interval of 0 every allocation is sampled, so the profiles are exact. The Python code
//! allocates with [`allocator`], whose functions cause no other allocation.

use pyo3::ffi::{PyMem_GetAllocator, PyMem_SetAllocator, PyMemAllocatorDomain, PyMemAllocatorEx};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use pyroscope_pprof::TimeRange;
use pyroscope_pprof::proto::Profile;
use pyroscope_python_memalloc::{Config, MAX_FRAMES, StartError, snapshot, start, stop};
use std::collections::BTreeMap;
use std::ffi::{CStr, c_void};
use std::mem::MaybeUninit;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::UNIX_EPOCH;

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

    /// Allocates and frees `count` blocks, with at most `held` alive at a time.
    #[pyfunction]
    fn churn(count: usize, size: usize, held: usize) {
        let mut blocks = vec![std::ptr::null_mut(); held];
        for index in 0..count {
            let block = &mut blocks[index % held];
            unsafe { pyo3::ffi::PyObject_Free(*block) };
            *block = unsafe { pyo3::ffi::PyObject_Malloc(size) };
        }
        for block in blocks {
            unsafe { pyo3::ffi::PyObject_Free(block) };
        }
    }
}

/// The profiler is process-wide.
fn serialize() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    Python::initialize();
    guard
}

/// Runs `source` without profiling it and returns its `main` function.
fn load<'py>(py: Python<'py>, source: &CStr) -> Bound<'py, PyAny> {
    let globals = PyDict::new(py);
    let functions = pyo3::wrap_pymodule!(allocator)(py);
    globals.set_item("a", functions).unwrap();
    let builtins = py.import("builtins").unwrap();
    let code = builtins
        .call_method1("compile", (source, "test.py", "exec"))
        .unwrap();
    builtins.call_method1("exec", (code, &globals)).unwrap();
    globals.get_item("main").unwrap().unwrap()
}

/// `alloc_objects`, `alloc_space`, `inuse_objects` and `inuse_space` of each stack. A stack is
/// written as `name:line` from root to leaf.
type Stacks = BTreeMap<String, Vec<i64>>;

fn take(py: Python<'_>) -> Stacks {
    let snapshot = snapshot(py).expect("the profiler is running");
    let time_range = TimeRange::new(UNIX_EPOCH, UNIX_EPOCH).unwrap();
    let profile = snapshot.into_profile(&time_range);
    profile.as_ref().map(stacks).unwrap_or_default()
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

/// Profiles one call of `source`'s `main` function.
fn profile(config: Config, source: &CStr) -> Stacks {
    let _guard = serialize();
    Python::attach(|py| {
        let main = load(py, source);
        start(py, config).unwrap();
        let result = main.call0();
        let stacks = take(py);
        stop(py);
        result.unwrap();
        stacks
    })
}

#[test]
fn records_complete_stacks() {
    let stacks = profile(
        EXACT,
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
        ("main:8 <non-ascii>:30", once(1006)),
    ]);
    assert_eq!(stacks, expected);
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
    if step == 1:
        a.realloc(0, 2000)
        a.free(1)
    if step == 2:
        a.free(0)
        a.free(2)
",
        );
        start(py, EXACT).unwrap();
        let mut profiles = Vec::new();
        for step in 0..4 {
            main.call1((step,)).unwrap();
            profiles.push(take(py));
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
                ]),
                // What is still in use is reported again, what was allocated is not.
                expected([("main:6", [0, 0, 1, 5000]), ("main:9", [1, 2000, 1, 2000]),]),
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
    let expected = if cfg!(Py_3_12) {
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
        let stacks = take(py);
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
    a.malloc(0, 10000000)
",
    );
    // About 6200 and 12500 samples: 5 standard deviations are 6% and 4%.
    let expected: [(_, [i64; 4]); 3] = [
        ("main:3", [400_000, 25_600_000, 0, 0]),
        ("main:4", [100_000, 51_200_000, 0, 0]),
        ("main:5", [1, 10_000_000, 1, 10_000_000]),
    ];
    assert_eq!(stacks.len(), expected.len(), "{stacks:?}");
    for (stack, expected) in expected {
        for (value, expected) in stacks[stack].iter().zip(expected) {
            let tolerance = expected.unsigned_abs() / 15;
            assert!(value.abs_diff(expected) <= tolerance, "{stack}: {stacks:?}");
        }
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
        start(py, EXACT).unwrap();
        assert_eq!(start(py, EXACT), Err(StartError::AlreadyRunning));
        stop(py);
        stop(py);
        assert!(snapshot(py).is_none());
    });
}

fn object_allocator() -> PyMemAllocatorEx {
    let mut allocator = MaybeUninit::uninit();
    // SAFETY: `PyMem_GetAllocator` writes the whole struct.
    unsafe {
        PyMem_GetAllocator(
            PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ,
            allocator.as_mut_ptr(),
        );
        allocator.assume_init()
    }
}

/// Another tool may wrap the hooks while they are installed and put them back after they were
/// uninstalled, as tracemalloc does when it is stopped last.
#[test]
fn survives_another_tool_that_puts_the_hooks_back() {
    let source = c"def main(): a.malloc(0, 1000)";
    let _guard = serialize();
    Python::attach(|py| {
        let main = load(py, source);
        let original = object_allocator();
        start(py, EXACT).unwrap();
        let mut hooks = object_allocator();
        assert_ne!(hooks.ctx, original.ctx);
        stop(py);
        assert_eq!(object_allocator().ctx, original.ctx);

        // SAFETY: the hooks stay valid after `stop`.
        unsafe { PyMem_SetAllocator(PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ, &mut hooks) };
        main.call0().unwrap();
        start(py, EXACT).unwrap();
        main.call0().unwrap();
        let stacks = take(py);
        stop(py);
        assert_eq!(object_allocator().ctx, original.ctx);
        assert_eq!(stacks, expected([("main:1", [1, 1000, 1, 1000])]));
    });
}
