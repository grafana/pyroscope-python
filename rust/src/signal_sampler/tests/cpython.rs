use crate::signal_backend::ProfileBuffer;
use crate::signal_sampler::Records;
use crate::tracing_context::{self, TracingContext};
use crate::utils::TimeRange;
use pyo3::{exceptions::PyAssertionError, prelude::*, types::PyModule, wrap_pyfunction};
use pyroscope_pprof::{StringTable, ffi::FFIFrame};
use pyroscope_python_resolve::{Lines, PYO3Types, Resolver};
use pyroscope_python_thread_state as thread_state;
use pyroscope_python_unwind::{self as unwind, Frame, MAX_FRAMES};
use pyroscope_signal_timer::{SignalHandler, Timer};
use std::{
    ffi::CString,
    sync::atomic::{AtomicUsize, Ordering},
};

const SOURCE: &str = include_str!("../../../../scripts/tests/resolve_stacks.py");
const TRACING_SOURCE: &str = include_str!("../../../../scripts/tests/tracing_stacks.py");
const FOREIGN_SOURCE: &str = "def leaf():\n    return assert_stack(expected)\n";
const FOREIGN_FILENAME: &str = "foreign_🐍.py";
static STACKS_CHECKED: AtomicUsize = AtomicUsize::new(0);

// Root-to-leaf name, filename, first line, and current line, supplied by the test.
type ExpectedFrame = (String, String, i32, i32);

#[pyfunction(signature = (expected, count = 1))]
fn assert_stack(expected: Vec<ExpectedFrame>, count: usize) -> PyResult<usize> {
    let mut buffer = [Frame::default(); MAX_FRAMES];
    let raw = unwind::unwind(&mut buffer)
        .map_err(|error| PyAssertionError::new_err(format!("unwind failed: {error:?}")))?;
    for mode in [Lines::LastInstruction, Lines::First, Lines::NoLine] {
        let mut strings = StringTable::new();
        let mut resolver = Resolver::<PYO3Types>::new(mode);
        let resolved = resolver
            .resolve_stack(raw, count, &mut strings)
            .map_err(|error| {
                PyAssertionError::new_err(format!("{mode:?}: {error:?}; raw stack: {raw:?}"))
            })?;
        let mut table = Vec::new();
        strings.clone_pprof_table(&mut table);
        let actual: Vec<_> = resolved
            .iter()
            .rev()
            .map(|frame| {
                (
                    table[frame.function_name.index as usize].clone(),
                    table[frame.file_name.index as usize].clone(),
                    frame.line,
                )
            })
            .collect();
        let wanted: Vec<_> = expected
            .iter()
            .map(|(name, filename, first, current)| {
                (
                    name.clone(),
                    filename.clone(),
                    match mode {
                        Lines::LastInstruction => *current,
                        Lines::First => *first,
                        Lines::NoLine => 0,
                    },
                )
            })
            .collect();
        if actual != wanted {
            return Err(PyAssertionError::new_err(format!(
                "{mode:?}:\nexpected root-to-leaf stack: {wanted:#?}\n\
                 actual root-to-leaf stack: {actual:#?}\nraw stack: {raw:#?}"
            )));
        }
        if count > 1 {
            assert_profile_weight(resolved, strings, &wanted, count)?;
        }
    }
    STACKS_CHECKED.fetch_add(1, Ordering::Relaxed);
    Ok(1)
}

fn assert_profile_weight(
    frames: &[FFIFrame],
    strings: StringTable,
    expected: &[(String, String, i32)],
    count: usize,
) -> PyResult<()> {
    let profile =
        crate::signal_backend::tests::profile_for_resolved_stack(frames, strings, &[2, count - 2]);
    let actual: Vec<_> = profile
        .sample
        .iter()
        .map(|sample| {
            let stack: Vec<_> = sample
                .location_id
                .iter()
                .rev()
                .flat_map(|id| {
                    let location = profile
                        .location
                        .iter()
                        .find(|location| location.id == *id)
                        .unwrap();
                    location.line.iter().map(|line| {
                        let function = profile
                            .function
                            .iter()
                            .find(|function| function.id == line.function_id)
                            .unwrap();
                        (
                            profile.string_table[function.name as usize].as_str(),
                            profile.string_table[function.filename as usize].as_str(),
                            line.line,
                        )
                    })
                })
                .collect();
            (stack, sample.value.clone())
        })
        .collect();
    let stack: Vec<_> = expected
        .iter()
        .map(|(name, filename, line)| (name.as_str(), filename.as_str(), i64::from((*line).max(0))))
        .collect();
    // Two identical weighted samples must aggregate to the full count at 100 Hz.
    let wanted = vec![(stack, vec![count as i64 * 10_000_000])];
    if actual != wanted {
        return Err(PyAssertionError::new_err(format!(
            "expected profile stacks and weights: {wanted:#?}\nactual: {actual:#?}\nfull profile: {profile:#?}"
        )));
    }
    Ok(())
}

fn source_line(marker: &str) -> i32 {
    source_line_in(SOURCE, marker)
}

fn source_line_in(source: &str, marker: &str) -> i32 {
    let lines: Vec<_> = source
        .lines()
        .enumerate()
        .filter(|(_, line)| {
            line.split_once("# ")
                .is_some_and(|(_, label)| label == marker)
        })
        .map(|(index, _)| index as i32 + 1)
        .collect();
    assert_eq!(lines.len(), 1, "expected one source marker {marker:?}");
    lines[0]
}

fn expected_frame(name: &str, filename: &str, first: &str, current: &str) -> ExpectedFrame {
    (
        name.to_owned(),
        filename.to_owned(),
        source_line(first),
        source_line(current),
    )
}

fn module<'py>(py: Python<'py>, source: &str, filename: &str, name: &str) -> Bound<'py, PyModule> {
    let module = PyModule::from_code(
        py,
        &CString::new(source).unwrap(),
        &CString::new(filename).unwrap(),
        &CString::new(name).unwrap(),
    )
    .unwrap();
    module
        .add_function(wrap_pyfunction!(assert_stack, &module).unwrap())
        .unwrap();
    module
}

fn init() {
    Python::initialize();
    // SAFETY: these tests preserve recovery handlers throughout all walks.
    unsafe { kindasafe_init::init() }.unwrap();
    // SAFETY: recovery is initialized.
    assert_eq!(
        Python::attach(|py| unsafe { thread_state::init(py) }),
        Ok(())
    );
}

#[test]
fn thread_state_is_found_only_on_threads_that_have_one() {
    let _guard = crate::signal_sampler::METRICS_LOCK.lock().unwrap();
    init();
    let unwind = || unwind::unwind(&mut [Frame::default(); 1]).map(<[Frame]>::len);
    let on_thread = |attach: bool| {
        std::thread::spawn(move || {
            let before = unwind();
            if !attach {
                return (before, before, before);
            }
            let (attached, detached) = Python::attach(|py| (unwind(), py.detach(unwind)));
            (before, attached, detached)
        })
        .join()
        .unwrap()
    };
    let missing = Err(unwind::Error::NoThreadState);
    // pyo3's own frames are not Python frames. From 3.15 the chain still has the thread
    // state's base frame, which is skipped; before, the state has no current frame.
    let no_frame = Err(unwind::Error::EmptyStack);
    assert_eq!(on_thread(false), (missing, missing, missing));
    // A thread keeps its state while detached.
    assert_eq!(on_thread(true), (missing, no_frame, no_frame));
    assert_eq!(
        Python::attach(|py| (unwind(), py.detach(unwind))),
        (no_frame, no_frame)
    );
}

#[test]
fn resolves_real_cpython_stack_shapes() {
    let _guard = crate::signal_sampler::METRICS_LOCK.lock().unwrap();
    init();
    Python::attach(|py| {
        let foreign = module(py, FOREIGN_SOURCE, FOREIGN_FILENAME, "resolver_foreign");
        for (index, filename) in ["frames.py", "frames_é.py", "frames_中.py", "frames_🐍.py"]
            .into_iter()
            .enumerate()
        {
            let module = module(py, SOURCE, filename, &format!("resolver_shapes_{index}"));
            module.setattr("foreign", &foreign).unwrap();
            let frame = |name: &str, marker: &str| {
                expected_frame(
                    name,
                    filename,
                    &format!("first: {marker}"),
                    &format!("call: {marker}"),
                )
            };
            let mut comprehension = vec![frame("comprehension", "comprehension")];
            // PEP 709 inlines list comprehensions from CPython 3.12 onward.
            if !cfg!(Py_3_12) {
                comprehension.push(expected_frame(
                    "comprehension.<locals>.<listcomp>",
                    filename,
                    "call: comprehension",
                    "call: comprehension",
                ));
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
                        frame("Café.café", "café"),
                        frame("Café.中文", "中文"),
                        frame("Café.𐐀", "𐐀"),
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
                    "empty_lines",
                    vec![
                        frame("empty_lines", "empty_lines"),
                        (
                            "empty_lines_leaf".into(),
                            filename.into(),
                            source_line("first: empty_lines_leaf"),
                            -1,
                        ),
                    ],
                ),
                (
                    "unmapped_lines",
                    vec![
                        frame("unmapped_lines", "unmapped_lines"),
                        (
                            "unmapped_lines_middle".into(),
                            filename.into(),
                            source_line("first: unmapped_lines_middle"),
                            -1,
                        ),
                        frame("mapped_lines_leaf", "mapped_lines_leaf"),
                    ],
                ),
                (
                    "malformed_lines",
                    vec![
                        frame("malformed_lines", "malformed_lines"),
                        (
                            "malformed_lines_leaf".into(),
                            filename.into(),
                            source_line("first: malformed_lines_leaf"),
                            -1,
                        ),
                    ],
                ),
                (
                    "long_unicode_names",
                    vec![
                        frame("long_unicode_names", "long_unicode_names"),
                        (
                            "中".repeat(2000),
                            "🐍".repeat(2000),
                            source_line("first: long_unicode_leaf"),
                            source_line("call: long_unicode_leaf"),
                        ),
                    ],
                ),
                ("comprehension", comprehension),
                (
                    "c_reentry",
                    vec![
                        frame("c_reentry", "c_reentry"),
                        frame("map_leaf", "map_leaf"),
                    ],
                ),
                (
                    "exceptions",
                    vec![frame("exceptions", "exceptions"), frame("direct", "direct")],
                ),
                (
                    "cross_module",
                    vec![
                        frame("cross_module", "cross_module"),
                        ("leaf".into(), FOREIGN_FILENAME.into(), 1, 2),
                    ],
                ),
            ];
            for (entry, expected) in cases {
                module.setattr("expected", expected.clone()).unwrap();
                foreign.setattr("expected", expected).unwrap();
                let before = STACKS_CHECKED.load(Ordering::Relaxed);
                let result = module
                    .getattr(entry)
                    .unwrap()
                    .call0()
                    .unwrap_or_else(|error| panic!("{filename}: {entry}: {error}"));
                assert_eq!(result.extract::<usize>().unwrap(), 1, "{filename}: {entry}");
                assert_eq!(
                    STACKS_CHECKED.load(Ordering::Relaxed),
                    before + 1,
                    "{filename}: {entry}"
                );
            }
            for depth in [0, 4, 32] {
                let mut expected = vec![frame("recursive", "recursive"); depth];
                expected.push(expected_frame(
                    "recursive",
                    filename,
                    "first: recursive",
                    "leaf: recursive",
                ));
                module.setattr("expected", expected).unwrap();
                let before = STACKS_CHECKED.load(Ordering::Relaxed);
                let result = module
                    .getattr("recursive")
                    .unwrap()
                    .call1((depth,))
                    .unwrap_or_else(|error| panic!("{filename}: recursive({depth}): {error}"));
                assert_eq!(
                    result.extract::<usize>().unwrap(),
                    1,
                    "{filename}: recursive({depth})"
                );
                assert_eq!(
                    STACKS_CHECKED.load(Ordering::Relaxed),
                    before + 1,
                    "{filename}: recursive({depth})"
                );
            }
        }
    });
}

/// Raises `SIGPROF` on the calling thread `samples` times: each delivery records one sample.
#[pyfunction]
fn sample(samples: usize) -> usize {
    for _ in 0..samples {
        // SAFETY: no memory preconditions. The test installed the sampler's handler.
        assert_eq!(unsafe { libc::raise(libc::SIGPROF) }, 0);
    }
    samples
}

#[test]
fn signal_samples_carry_the_tracing_context_of_the_sampled_thread() {
    let _guard = crate::signal_sampler::METRICS_LOCK.lock().unwrap();
    init();
    let mut records = Records::new(Lines::LastInstruction);
    records.discard();
    unwind::METRICS.take_drop_counts();
    let span_a = TracingContext {
        span_id: 0x8000_0000_0000_00a1,
        span_name: 0,
        trace_id: 0xa1a2_a3a4_a5a6_a7a8_a9aa_abac_adae_afb0,
    };
    let span_b = TracingContext {
        span_id: 0xb1,
        span_name: 0,
        trace_id: 0xb2,
    };
    let handler = SignalHandler::install(Timer::SIGNAL, super::signal_handler).unwrap();
    Python::attach(|py| {
        let module = PyModule::from_code(
            py,
            &CString::new(TRACING_SOURCE).unwrap(),
            c"tracing_stacks.py",
            c"tracing_stacks",
        )
        .unwrap();
        module
            .add_function(wrap_pyfunction!(sample, &module).unwrap())
            .unwrap();
        for function in [
            wrap_pyfunction!(tracing_context::set_tracing_context, &module),
            wrap_pyfunction!(tracing_context::clear_tracing_context, &module),
            wrap_pyfunction!(tracing_context::register_span_name, &module),
        ] {
            module.add_function(function.unwrap()).unwrap();
        }
        for (name, value) in [
            ("SPAN_A", u128::from(span_a.span_id)),
            ("TRACE_A", span_a.trace_id),
            ("SPAN_B", u128::from(span_b.span_id)),
            ("TRACE_B", span_b.trace_id),
        ] {
            module.setattr(name, value).unwrap();
        }
        module
            .getattr("main")
            .unwrap()
            .call0()
            .unwrap_or_else(|error| panic!("{error}"));
    });
    drop(handler);
    let mut buffer = ProfileBuffer::new();
    buffer.add_records(&mut records);
    assert_eq!(
        unwind::consumer()
            .unwrap()
            .pop(&mut [Default::default(); unwind::MAX_RECORD]),
        None,
        "one drain batch holds every sample"
    );
    let range = TimeRange::new(
        std::time::UNIX_EPOCH,
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(10),
    )
    .unwrap();
    let profile = buffer.report(100, &range).unwrap();

    let mut actual: Vec<_> = profile
        .sample
        .iter()
        .map(|sample| {
            let stack: Vec<_> = sample
                .location_id
                .iter()
                .rev()
                .flat_map(|id| {
                    let location = profile.location.iter().find(|l| l.id == *id).unwrap();
                    location.line.iter().map(|line| {
                        let function = profile
                            .function
                            .iter()
                            .find(|f| f.id == line.function_id)
                            .unwrap();
                        (
                            profile.string_table[function.name as usize].clone(),
                            profile.string_table[function.filename as usize].clone(),
                            line.line,
                        )
                    })
                })
                .collect();
            let labels: Vec<_> = sample
                .label
                .iter()
                .map(|label| {
                    (
                        profile.string_table[label.key as usize].clone(),
                        profile.string_table[label.str as usize].clone(),
                    )
                })
                .collect();
            (stack, labels, sample.value.clone())
        })
        .collect();
    actual.sort();
    let frame = |name: &str, marker: &str| {
        (
            name.to_owned(),
            "tracing_stacks.py".to_owned(),
            i64::from(source_line_in(TRACING_SOURCE, marker)),
        )
    };
    let labels = |context: TracingContext, name: &str| {
        vec![
            ("span_id".to_owned(), format!("{:016x}", context.span_id)),
            ("span_name".to_owned(), name.to_owned()),
            ("trace_id".to_owned(), format!("{:032x}", context.trace_id)),
        ]
    };
    let traced = |root: (String, String, i64)| {
        vec![
            root,
            frame("traced", "call: traced"),
            frame("handle", "call: handle"),
        ]
    };
    let untraced = |root| vec![root, frame("untraced", "call: untraced")];
    // Every sample of the run is one of these, with exactly its own thread's labels, and
    // nothing was dropped. One sample is 10ms at 100 Hz.
    let mut expected = vec![
        (
            untraced(frame("main", "untraced: main")),
            vec![],
            vec![2 * 10_000_000],
        ),
        (
            traced(frame("main", "traced: main")),
            labels(span_a, "GET /a"),
            vec![3 * 10_000_000],
        ),
        (
            untraced(frame("worker", "untraced: worker")),
            vec![],
            vec![7 * 10_000_000],
        ),
        (
            traced(frame("worker", "traced: worker")),
            labels(span_b, "worker span"),
            vec![5 * 10_000_000],
        ),
    ];
    expected.sort();
    assert_eq!(actual, expected, "full profile: {profile:#?}");
}
