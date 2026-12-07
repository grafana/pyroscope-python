//! Traceback collection on a real, embedded interpreter: complete exported
//! stacks and values, root to leaf, for the stack shapes of
//! `scripts/tests/memalloc_stacks.py`.

use super::frame::{
    InterpreterFrame, get_code_if_not_skip, memalloc_get_lineno, unicode_to_str_no_alloc,
};
use super::traceback::{self, TRACEBACK_MAX_NFRAME, Traceback};
use crate::encode::pprof::TimeRange;
use crate::encode::pprof::proto::Profile;
use prost::Message;
use pyo3::ffi::PyMemAllocatorDomain;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyModule, PyString};
use pyroscope_python_offsets as layout;
use std::ffi::CString;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, UNIX_EPOCH};

const SOURCE: &str = include_str!("../../../scripts/tests/memalloc_stacks.py");

/// Serializes the tests: they export into the process-wide memory profile.
static LOCK: Mutex<()> = Mutex::new(());

/// The `max_nframe` that `collect()` walks with.
static MAX_NFRAME: AtomicU16 = AtomicU16::new(128);

/// The allocation every `collect()` samples: size and weighted size.
const SIZE: usize = 48;
const WEIGHTED_SIZE: usize = 4096;

type Frame = (String, String, i64);
/// An exported sample: its stack, root to leaf, and its values in profile order
/// (alloc_objects, alloc_space, inuse_objects, inuse_space).
type Sample = (Vec<Frame>, Vec<i64>);

/// The values of the allocation sample `collect()` exports: the count is the
/// weighted size over the size, truncated (4096 / 48 = 85.3).
fn alloc_values() -> Vec<i64> {
    vec![85, WEIGHTED_SIZE as i64, 0, 0]
}

fn lock() -> std::sync::MutexGuard<'static, ()> {
    Python::initialize();
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Start from an empty profile.
    take_samples();
    guard
}

/// Takes the memory profile through the dump path, as root-to-leaf stacks.
fn take_samples() -> Vec<Sample> {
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

/// Test hook for the Python source: collects a traceback of the calling Python
/// code like the allocator hook does, exports it, and returns what the profile
/// received.
#[pyfunction]
fn collect() -> Vec<Sample> {
    let max_nframe = MAX_NFRAME.load(Ordering::Relaxed);
    let mut tb = Traceback::new(
        SIZE,
        WEIGHTED_SIZE,
        max_nframe,
        PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ,
    );
    tb.sample.export_sample();
    take_samples()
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

/// Calls `entry(*args)` of the module and returns the samples its `collect()`
/// exported.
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

/// What the walk reports for a filename: only compact ASCII text is read.
fn reported(text: &str) -> String {
    if text.is_ascii() {
        text.to_owned()
    } else {
        "<non-ascii>".to_owned()
    }
}

fn truncated() -> Frame {
    ("<truncated>".into(), "<truncated>".into(), 0)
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
                    reported(name),
                    reported(filename),
                    source_line(&format!("call: {marker}")),
                )
            };
            let mut comprehension = vec![frame("comprehension", "comprehension")];
            // PEP 709 inlines list comprehensions from CPython 3.12 onward.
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
                    // Non-ASCII qualnames are reported as <non-ascii>.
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
            // C code calling back into Python adds interpreter entry frames
            // from 3.12, which the walk skips; 3.11 has none.
            for depth in [0, 1, 3] {
                let mut expected = vec![frame("c_reentry", "c_reentry"); depth];
                expected.push((
                    "c_reentry".into(),
                    reported(filename),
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

/// `recursive(depth)`'s stack, root to leaf, as walked: its innermost
/// `max_nframe` frames, with the `<truncated>` marker on the root side if the
/// walk stopped before the end of the chain.
fn recursive_stack(entry: &str, depth: usize, max_nframe: usize, marker: bool) -> Vec<Frame> {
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
    let mut stack = vec![call; depth.min(max_nframe - 1)];
    stack.push(leaf);
    if marker {
        stack.insert(0, truncated());
    }
    stack
}

#[test]
fn truncates_deep_stacks_on_the_root_side() {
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
            // The innermost max_nframe frames stay, the root side is cut, and
            // the marker goes after the outermost kept frame.
            let marker = depth + 1 > max_nframe
                // The walk stops at the first frame past the cap, whether or not
                // it would be skipped. From 3.12, the chain of a call from C
                // (here, the test) ends in an interpreter entry frame (followed
                // by the thread's base frame from 3.15), so a stack that fills
                // the cap exactly is marked too; 3.11 has no such frame.
                || (depth + 1 == max_nframe && cfg!(Py_3_12));
            assert_eq!(
                call(&module, "recursive", (depth,)),
                vec![(
                    recursive_stack("recursive", depth, max_nframe, marker),
                    alloc_values()
                )],
                "recursive({depth}) with max_nframe {max_nframe}"
            );
        }
        // One frame short of the cap: nothing is cut, on any version.
        MAX_NFRAME.store(50, Ordering::Relaxed);
        assert_eq!(
            call(&module, "recursive", (48,)),
            vec![(recursive_stack("recursive", 48, 50, false), alloc_values())]
        );
    });
    MAX_NFRAME.store(128, Ordering::Relaxed);
}

#[test]
fn caps_the_frames_walked_including_skipped_ones() {
    let _guard = lock();
    // Deep C recursion: give the interpreter a large C stack.
    let samples = std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(|| {
            Python::attach(|py| {
                let module = module(py, "memalloc_stacks.py", "memalloc_stacks_walked");
                MAX_NFRAME.store(TRACEBACK_MAX_NFRAME, Ordering::Relaxed);
                let samples = call(&module, "c_reentry", (700,));
                MAX_NFRAME.store(128, Ordering::Relaxed);
                samples
            })
        })
        .unwrap()
        .join()
        .unwrap();
    // From 3.12 every Python frame of c_reentry is entered from C (the test,
    // then map) and sits on a skipped interpreter entry frame, so the chain
    // alternates Python and entry frames: the 1024 walked frames hold 512
    // Python frames, fewer than max_nframe. 3.11 has no entry frames, so
    // max_nframe cuts the walk.
    let kept = if cfg!(Py_3_12) {
        512
    } else {
        usize::from(TRACEBACK_MAX_NFRAME)
    };
    assert_eq!(
        samples,
        vec![(
            recursive_stack("c_reentry", 700, kept, true),
            alloc_values()
        )]
    );
}

#[test]
fn reports_a_thread_without_python_frames() {
    let _guard = lock();
    let samples = std::thread::spawn(|| {
        Python::attach(|_| {
            let mut tb = Traceback::new(
                SIZE,
                WEIGHTED_SIZE,
                128,
                PyMemAllocatorDomain::PYMEM_DOMAIN_MEM,
            );
            tb.sample.export_sample();
            take_samples()
        })
    })
    .join()
    .unwrap();
    // Before 3.15 the thread state of a thread that runs no Python code has no
    // current frame. From 3.15 its chain is the thread's base frame, which the
    // walk skips: the sample has no frames, and an empty stack is not exported.
    let expected = if cfg!(Py_3_15) {
        vec![]
    } else {
        vec![(
            vec![("<no Python frames>".into(), "<unknown>".into(), 0)],
            alloc_values(),
        )]
    };
    assert_eq!(samples, expected);
}

/// Test hook: dd's heap tracker sequence for one sampled allocation, through
/// the C ABI the C++ heap tracker uses.
#[pyfunction]
fn lifecycle() -> Vec<Vec<Sample>> {
    let mut exports = Vec::new();
    // SAFETY: the GIL is held, and tb is only used here, then freed.
    unsafe {
        // memalloc_heap_track: a traceback with allocation data only, exported
        // right away; then the allocation data is reset and the heap data pushed.
        let tb = traceback::pyroscope_traceback_new(
            SIZE,
            WEIGHTED_SIZE,
            128,
            PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ,
        );
        traceback::pyroscope_traceback_export_sample(tb);
        exports.push(take_samples());
        traceback::pyroscope_traceback_reset_alloc(tb);
        traceback::pyroscope_traceback_push_heap(tb, WEIGHTED_SIZE, 7);
        // export_heap_no_cpython, for each heap profile while it is live.
        for _ in 0..2 {
            traceback::pyroscope_traceback_export_sample(tb);
            exports.push(take_samples());
        }
        // untrack: back to the pool, cleared. A cleared sample exports nothing.
        traceback::pyroscope_traceback_clear(tb);
        traceback::pyroscope_traceback_export_sample(tb);
        exports.push(take_samples());
        // Reused from the pool for a zero-size allocation: counted as size 1.
        traceback::pyroscope_traceback_init_sample(
            tb,
            0,
            100,
            128,
            PyMemAllocatorDomain::PYMEM_DOMAIN_MEM,
        );
        traceback::pyroscope_traceback_export_sample(tb);
        exports.push(take_samples());
        traceback::pyroscope_traceback_free(tb);
    }
    exports
}

#[test]
fn exports_alloc_then_heap_values_like_the_heap_tracker() {
    let _guard = lock();
    Python::attach(|py| {
        let module = module(py, "memalloc_stacks.py", "memalloc_stacks_lifecycle");
        module
            .add_function(wrap_pyfunction!(lifecycle, &module).unwrap())
            .unwrap();
        py.run(
            c"def lifecycle_leaf():\n    return lifecycle()\n",
            Some(&module.dict()),
            None,
        )
        .unwrap();
        let exports: Vec<Vec<Sample>> = module
            .getattr("lifecycle_leaf")
            .unwrap()
            .call0()
            .unwrap()
            .extract()
            .unwrap();
        let stack = vec![("lifecycle_leaf".to_owned(), "<string>".to_owned(), 2)];
        assert_eq!(
            exports,
            vec![
                vec![(stack.clone(), alloc_values())],
                vec![(stack.clone(), vec![0, 0, 7, WEIGHTED_SIZE as i64])],
                vec![(stack.clone(), vec![0, 0, 7, WEIGHTED_SIZE as i64])],
                vec![],
                vec![(stack, vec![100, 100, 0, 0])],
            ]
        );
    });
}

#[test]
fn keeps_one_truncation_marker_across_exports() {
    let _guard = lock();
    MAX_NFRAME.store(2, Ordering::Relaxed);
    Python::attach(|py| {
        let module = module(py, "memalloc_stacks.py", "memalloc_stacks_marker");
        py.run(
            c"def keep(depth):\n    if depth:\n        return keep(depth - 1)\n    global kept\n    kept = collect_kept()\n",
            Some(&module.dict()),
            None,
        )
        .unwrap();
        #[pyfunction]
        fn collect_kept() -> usize {
            let tb = Traceback::new(
                SIZE,
                WEIGHTED_SIZE,
                MAX_NFRAME.load(Ordering::Relaxed),
                PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ,
            );
            Box::into_raw(Box::new(tb)) as usize
        }
        module
            .add_function(wrap_pyfunction!(collect_kept, &module).unwrap())
            .unwrap();
        module.getattr("keep").unwrap().call1((4,)).unwrap();
        let tb = module.getattr("kept").unwrap().extract::<usize>().unwrap() as *mut Traceback;
        // SAFETY: tb was leaked by collect_kept and is only used here.
        let mut tb = unsafe { Box::from_raw(tb) };
        assert!(tb.sample.truncated());
        assert_eq!(tb.sample.frames().len(), 2);
        let stack = vec![
            truncated(),
            ("keep".to_owned(), "<string>".to_owned(), 3),
            ("keep".to_owned(), "<string>".to_owned(), 5),
        ];
        tb.sample.export_sample();
        assert_eq!(take_samples(), vec![(stack.clone(), alloc_values())]);
        // The marker is now one of the frames, and is not added again.
        assert!(!tb.sample.truncated());
        assert_eq!(tb.sample.frames().len(), 3);
        tb.sample.reset_alloc();
        tb.sample.push_heap(WEIGHTED_SIZE, 1);
        tb.sample.export_sample();
        assert_eq!(
            take_samples(),
            vec![(stack, vec![0, 0, 1, WEIGHTED_SIZE as i64])]
        );
        assert_eq!(tb.sample.values().heap_count, 1);
        tb.sample.clear();
        assert!(tb.sample.frames().is_empty());
        assert!(!tb.sample.truncated());
    });
    MAX_NFRAME.store(128, Ordering::Relaxed);
}

#[test]
fn reads_only_compact_ascii_strings() {
    let _guard = lock();
    Python::attach(|py| {
        let subclass = py
            .eval(c"type('S', (str,), {})('ascii text')", None, None)
            .unwrap();
        let long = "a".repeat(10_000);
        let cases: Vec<(Bound<'_, PyAny>, &str)> = vec![
            (PyString::new(py, "ascii text").into_any(), "ascii text"),
            (PyString::new(py, "").into_any(), ""),
            (PyString::new(py, &long).into_any(), &long),
            (PyString::new(py, "café").into_any(), "<non-ascii>"),
            (PyString::new(py, "中文").into_any(), "<non-ascii>"),
            (PyString::new(py, "🐍").into_any(), "<non-ascii>"),
            // Instances of str subclasses are never compact.
            (subclass, "<non-ascii>"),
            (PyBytes::new(py, b"ascii").into_any(), "<unknown>"),
            (5i64.into_pyobject(py).unwrap().into_any(), "<unknown>"),
        ];
        for (object, expected) in &cases {
            // SAFETY: the GIL is held, and the object outlives the read.
            let text = unsafe { unicode_to_str_no_alloc(object.as_ptr()) };
            assert_eq!(text, *expected, "{object:?}");
        }
        // SAFETY: a null object is reported without being read.
        assert_eq!(
            unsafe { unicode_to_str_no_alloc(std::ptr::null()) },
            "<unknown>"
        );
    });
}

/// A zeroed stand-in for a `_PyInterpreterFrame`, with room for every field the
/// walk reads.
#[repr(C, align(16))]
struct FakeFrame([u8; 256]);

impl FakeFrame {
    fn new(code: usize) -> Self {
        assert!(
            [
                layout::EXECUTABLE,
                layout::PREVIOUS,
                layout::INSTR,
                layout::OWNER
            ]
            .iter()
            .all(|offset| offset + 8 <= 256)
        );
        let mut frame = Self([0; 256]);
        frame.set_executable(code);
        frame
    }

    fn set<T>(&mut self, offset: usize, value: T) {
        assert!(offset + size_of::<T>() <= self.0.len());
        // SAFETY: in bounds, checked above; the buffer is plain bytes.
        unsafe {
            self.0
                .as_mut_ptr()
                .add(offset)
                .cast::<T>()
                .write_unaligned(value)
        }
    }

    fn set_executable(&mut self, code: usize) {
        self.set(layout::EXECUTABLE, code);
    }

    fn set_instr(&mut self, instr: usize) {
        self.set(layout::INSTR, instr);
    }

    fn set_owner(&mut self, owner: u8) {
        self.set(layout::OWNER, owner);
    }

    fn as_frame(&self) -> *const InterpreterFrame {
        self.0.as_ptr().cast()
    }
}

/// Address of `code`'s first code unit (`_PyCode_CODE`).
fn code_units(code: &Bound<'_, PyAny>) -> usize {
    code.as_ptr() as usize + layout::CO_CODE_ADAPTIVE
}

#[test]
fn skips_frames_like_dd() {
    let _guard = lock();
    Python::attach(|py| {
        let module = module(py, "memalloc_stacks.py", "memalloc_stacks_skip");
        let code = module
            .getattr("closure")
            .unwrap()
            .getattr("__code__")
            .unwrap();
        let address = code.as_ptr() as usize;
        // SAFETY (every walk helper below): the GIL is held, and the fake frame
        // holds the address of a live code object, or of None, or null.
        let walked = |frame: &FakeFrame| unsafe { get_code_if_not_skip(frame.as_frame()) } as usize;
        // 3.11's first traceable instruction comes after MAKE_CELL.
        #[cfg(not(Py_3_12))]
        let first_traceable = usize::try_from(unsafe {
            *(address as *const u8)
                .add(layout::CO_FIRSTTRACEABLE)
                .cast::<i32>()
        })
        .unwrap();
        #[cfg(Py_3_12)]
        let first_traceable = 1;
        assert!(first_traceable >= 1);
        let complete = code_units(&code) + first_traceable * layout::CODEUNIT_SIZE;
        let incomplete = complete - layout::CODEUNIT_SIZE;

        // CPython's frame owners: thread, generator, frame object, then the
        // C stack (3.12, 3.13), the interpreter and the C stack (3.14), the
        // interpreter (3.15).
        let owners: &[u8] = if cfg!(Py_3_15) {
            &[0, 1, 2, 3]
        } else if cfg!(Py_3_14) {
            &[0, 1, 2, 3, 4]
        } else if cfg!(Py_3_12) {
            &[0, 1, 2, 3]
        } else {
            &[0, 1, 2]
        };
        assert_eq!(layout::FRAME_OWNED_BY_THREAD, 0);
        assert_eq!(layout::FRAME_OWNED_BY_GENERATOR, 1);
        for &owner in owners {
            for (instr, started) in [(complete, true), (incomplete, false)] {
                let mut frame = FakeFrame::new(address);
                frame.set_owner(owner);
                frame.set_instr(instr);
                // 3.12+: only frames owned by a thread or a generator are
                // walked. 3.11: every frame but an incomplete one, which a
                // generator's frame never is.
                let expected = if cfg!(Py_3_12) {
                    owner <= 1
                } else {
                    started || owner == 1
                };
                assert_eq!(
                    walked(&frame),
                    if expected { address } else { 0 },
                    "owner {owner}, started {started}"
                );
            }
        }

        let mut frame = FakeFrame::new(address);
        frame.set_instr(complete);
        // From 3.14 f_executable is a tagged _PyStackRef: the low 3 bits are
        // masked off.
        if cfg!(Py_3_14) {
            for tag in 1..8 {
                frame.set_executable(address | tag);
                assert_eq!(walked(&frame), address, "tag {tag}");
            }
        }
        // A null or non-code executable (as in interpreter entry frames from
        // 3.13) is skipped.
        frame.set_executable(0);
        assert_eq!(walked(&frame), 0);
        frame.set_executable(py.None().as_ptr() as usize);
        assert_eq!(walked(&frame), 0);
    });
}

/// Code objects of the test module's functions and everything nested in them.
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
        for code in &codes {
            let address = code.as_ptr() as usize;
            let first_line: i32 = code.getattr("co_firstlineno").unwrap().extract().unwrap();
            let lines: Vec<Option<i32>> = code
                .call_method0("co_positions")
                .unwrap()
                .try_iter()
                .unwrap()
                .map(|position| position.unwrap().get_item(0).unwrap().extract().unwrap())
                .collect();
            assert_eq!(
                lines.len(),
                code.getattr("co_code").unwrap().len().unwrap() / 2
            );
            let mut frame = FakeFrame::new(address);
            // SAFETY: the GIL is held, and the fake frame holds a live code object.
            let line = |frame: &FakeFrame| unsafe {
                memalloc_get_lineno(frame.as_frame(), address as *const _)
            };
            // A frame that has not started (3.11, 3.12: prev_instr is one
            // code unit before the code) is on its first line.
            frame.set_instr(code_units(code) - layout::CODEUNIT_SIZE);
            assert_eq!(line(&frame), first_line, "{code:?}");
            // Code units without location info keep the previous line.
            let mut computed = first_line;
            for (index, expected) in lines.iter().enumerate() {
                frame.set_instr(code_units(code) + index * layout::CODEUNIT_SIZE);
                if let Some(expected) = expected {
                    computed = *expected;
                } else {
                    unmapped += 1;
                }
                assert_eq!(
                    line(&frame),
                    computed.max(0),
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
