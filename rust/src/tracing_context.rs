//! The tracing context recorded by the Signal CPU profiler.
//!
//! Like async-profiler's `setTracingContext` and `setTraceId` in pyroscope-java, each thread keeps
//! the span it runs in pthread specifics: the span ID, the index of the span name in a registry of
//! names, and the two halves of the trace ID. The `SIGPROF` callback reads them for the interrupted
//! thread, and the drain thread turns them into `span_id`, `span_name` and `trace_id` sample labels.
//! The PySpy profiler does not read them.
//!
//! The values are pthread specifics rather than thread locals of this extension because the
//! extension is loaded with `dlopen`: its thread locals are in dynamic TLS, and the first access
//! from a thread can allocate and lock in the dynamic loader, which the signal handler must not do.
//! POSIX does not list `pthread_getspecific` as async-signal-safe, but glibc, musl and macOS read
//! the value from the calling thread's own control block without locks or allocation.
//!
//! A thread writes only its own values, and the handler that reads them interrupts that same
//! thread: there is interruption, but no concurrency. The span ID is the valid flag. A set clears it
//! first, writes the other keys and writes the new span ID last; a clear clears it first. A sample
//! that lands in between has no context instead of a mixed one, and the handler reads the other
//! keys only while the span ID is set.
//!
//! glibc stores a value before the sequence number that marks it current, and its
//! `pthread_getspecific` discards a value whose sequence number is stale. A sample that lands
//! between the two stores of the first non-null write of a key on a thread erases that value, so
//! the thread has no context until its next set. Clearing the span ID first gives that key its
//! sequence number before the first span ID is written, unless glibc keeps the key in its second
//! level, which it allocates only for a non-null value: only keys numbered 32 and above.

use std::collections::HashMap;
use std::fmt::Write;
use std::sync::{Arc, Mutex, OnceLock};

use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyroscope_pprof::{StringLabel, StringTable};
pub use pyroscope_python_unwind::TracingContext;

use crate::forksafety::LeakableMutex;

pub const SPAN_ID_LABEL: &str = "span_id";
pub const SPAN_NAME_LABEL: &str = "span_name";
pub const TRACE_ID_LABEL: &str = "trace_id";

struct Keys {
    span_id: libc::pthread_key_t,
    span_name: libc::pthread_key_t,
    trace_id_hi: libc::pthread_key_t,
    trace_id_lo: libc::pthread_key_t,
}

/// Created by the first set, never deleted. `OnceLock::get` is a single atomic load, which the
/// signal handler may do.
static KEYS: OnceLock<Keys> = OnceLock::new();

fn create_key() -> std::io::Result<libc::pthread_key_t> {
    let mut key = 0;
    // SAFETY: `key` is valid for writes. The values are integers, so there is no destructor.
    match unsafe { libc::pthread_key_create(&mut key, None) } {
        0 => Ok(key),
        error => Err(std::io::Error::from_raw_os_error(error)),
    }
}

fn keys() -> PyResult<&'static Keys> {
    static ERROR: OnceLock<String> = OnceLock::new();
    static INIT: Mutex<()> = Mutex::new(());
    if let Some(keys) = KEYS.get() {
        return Ok(keys);
    }
    let _init = INIT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(keys) = KEYS.get() {
        return Ok(keys);
    }
    if let Some(error) = ERROR.get() {
        return Err(PyRuntimeError::new_err(error.clone()));
    }
    let keys = (|| {
        Ok::<_, std::io::Error>(Keys {
            span_id: create_key()?,
            span_name: create_key()?,
            trace_id_hi: create_key()?,
            trace_id_lo: create_key()?,
        })
    })();
    match keys {
        Ok(keys) => Ok(KEYS.get_or_init(|| keys)),
        Err(error) => {
            let error = ERROR.get_or_init(|| format!("failed to create a pthread key: {error}"));
            Err(PyRuntimeError::new_err(error.clone()))
        }
    }
}

fn set(key: libc::pthread_key_t, value: u64) -> PyResult<()> {
    // SAFETY: `key` was created by `keys` and is never deleted.
    match unsafe { libc::pthread_setspecific(key, value as usize as *const libc::c_void) } {
        0 => Ok(()),
        error => Err(PyRuntimeError::new_err(format!(
            "failed to set the tracing context: {}",
            std::io::Error::from_raw_os_error(error)
        ))),
    }
}

/// Reads the calling thread's context. Called from the signal handler.
#[inline]
pub fn current() -> TracingContext {
    let Some(keys) = KEYS.get() else {
        return TracingContext::NONE;
    };
    // SAFETY: the keys are never deleted. See the module docs for the use in a signal handler.
    let get = |key| unsafe { libc::pthread_getspecific(key) } as usize as u64;
    let span_id = get(keys.span_id);
    if span_id == 0 {
        return TracingContext::NONE;
    }
    TracingContext {
        span_id,
        span_name: get(keys.span_name),
        trace_id: u128::from(get(keys.trace_id_hi)) << 64 | u128::from(get(keys.trace_id_lo)),
    }
}

fn set_context(context: TracingContext) -> PyResult<()> {
    let keys = keys()?;
    set(keys.span_id, 0)?;
    if !context.is_set() {
        return Ok(());
    }
    set(keys.span_name, context.span_name)?;
    set(keys.trace_id_hi, (context.trace_id >> 64) as u64)?;
    set(keys.trace_id_lo, context.trace_id as u64)?;
    set(keys.span_id, context.span_id)
}

/// Sets the tracing context of the calling thread: the W3C span ID and trace ID as integers, and a
/// span name index from `register_span_name` (0 for none). The Signal CPU profiler labels the
/// thread's samples with it until the next `set_tracing_context` or `clear_tracing_context`.
/// A zero `span_id` clears the context.
#[pyfunction]
pub fn set_tracing_context(span_id: u64, span_name: u64, trace_id: u128) -> PyResult<()> {
    set_context(TracingContext {
        span_id,
        span_name,
        trace_id,
    })
}

/// Clears the tracing context of the calling thread.
#[pyfunction]
pub fn clear_tracing_context() -> PyResult<()> {
    if KEYS.get().is_none() {
        return Ok(());
    }
    set_context(TracingContext::NONE)
}

#[derive(Default)]
struct SpanNames {
    ids: HashMap<Arc<str>, u64>,
    /// Name of index `i + 1`. Append-only, so copies of a prefix stay valid.
    names: Vec<Arc<str>>,
}

/// Names live as long as the process: index lookups by the drain thread never miss, and one index
/// keeps naming one string. A name the process registers is never freed.
static SPAN_NAMES: LeakableMutex<SpanNames> = LeakableMutex::new();

fn span_names() -> std::sync::MutexGuard<'static, SpanNames> {
    SPAN_NAMES.mutex().lock().unwrap_or_else(|e| e.into_inner())
}

/// Returns the index of `name` for `set_tracing_context`, registering it on first use. Indexes are
/// greater than zero. A registered name stays in memory for the life of the process, so do not
/// register unbounded sets of names.
#[pyfunction]
pub fn register_span_name(name: &str) -> u64 {
    let mut names = span_names();
    if let Some(&id) = names.ids.get(name) {
        return id;
    }
    let name: Arc<str> = name.into();
    names.names.push(name.clone());
    let id = names.names.len() as u64;
    names.ids.insert(name, id);
    id
}

/// Keeps the parent's names unless the fork caught a thread holding the registry lock.
pub fn postfork_child() {
    if SPAN_NAMES.mutex().try_lock().is_err() {
        #[cfg(not(miri))]
        SPAN_NAMES.leak_and_reset();
        #[cfg(miri)]
        let _ = SPAN_NAMES.leak_and_reset();
    }
}

/// Turns tracing contexts into sample labels on the drain thread.
#[derive(Default)]
pub struct Labels {
    /// A copy of a prefix of the registry, refreshed when a context names an index past it.
    names: Vec<Arc<str>>,
    text: String,
    labels: Vec<StringLabel>,
}

impl Labels {
    fn span_name(&mut self, index: u64) -> Option<&str> {
        let index = usize::try_from(index).ok()?.checked_sub(1)?;
        if index >= self.names.len() {
            let registry = span_names();
            self.names
                .extend_from_slice(registry.names.get(self.names.len()..).unwrap_or_default());
        }
        self.names.get(index).map(|name| &**name)
    }

    /// The labels of a sample taken in `context`, interned in `strings`. Empty without context.
    /// An unknown span name or a zero trace ID is left out.
    pub fn of(&mut self, context: TracingContext, strings: &mut StringTable) -> &[StringLabel] {
        self.labels.clear();
        if !context.is_set() {
            return &self.labels;
        }
        self.text.clear();
        write!(self.text, "{:016x}", context.span_id).unwrap();
        self.labels.push(StringLabel {
            key: strings.add(SPAN_ID_LABEL),
            value: strings.add(&self.text),
        });
        if let Some(name) = self.span_name(context.span_name) {
            let value = strings.add(name);
            self.labels.push(StringLabel {
                key: strings.add(SPAN_NAME_LABEL),
                value,
            });
        }
        if context.trace_id != 0 {
            self.text.clear();
            write!(self.text, "{:032x}", context.trace_id).unwrap();
            self.labels.push(StringLabel {
                key: strings.add(TRACE_ID_LABEL),
                value: strings.add(&self.text),
            });
        }
        &self.labels
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contexts_are_per_thread_and_span_id_zero_clears() {
        let name = register_span_name("tracing_context::tests::per_thread");
        let context = TracingContext {
            span_id: u64::MAX,
            span_name: name,
            trace_id: u128::MAX - 1,
        };
        set_context(context).unwrap();
        assert_eq!(current(), context);
        let other = std::thread::spawn(current).join().unwrap();
        assert_eq!(other, TracingContext::NONE);
        let replaced = TracingContext {
            span_id: 1,
            span_name: 0,
            trace_id: 0,
        };
        set_tracing_context(1, 0, 0).unwrap();
        assert_eq!(current(), replaced);
        set_tracing_context(0, name, 7).unwrap();
        assert_eq!(current(), TracingContext::NONE);
        set_context(context).unwrap();
        clear_tracing_context().unwrap();
        assert_eq!(current(), TracingContext::NONE);
        // A new thread starts without context even though keys exist.
        let fresh = std::thread::spawn(|| {
            let before = current();
            set_context(TracingContext {
                span_id: 2,
                span_name: 3,
                trace_id: 4,
            })
            .unwrap();
            (before, current())
        })
        .join()
        .unwrap();
        assert_eq!(
            fresh,
            (
                TracingContext::NONE,
                TracingContext {
                    span_id: 2,
                    span_name: 3,
                    trace_id: 4
                }
            )
        );
        assert_eq!(current(), TracingContext::NONE);
    }

    #[test]
    fn span_names_have_stable_nonzero_indexes() {
        let a = register_span_name("tracing_context::tests::a");
        let b = register_span_name("tracing_context::tests::b");
        assert!(a > 0 && b > 0 && a != b);
        assert_eq!(register_span_name("tracing_context::tests::a"), a);
        let mut labels = Labels::default();
        assert_eq!(labels.span_name(a), Some("tracing_context::tests::a"));
        // Registered after the drain side copied the registry.
        let c = register_span_name("tracing_context::tests::c");
        assert_eq!(labels.span_name(c), Some("tracing_context::tests::c"));
        assert_eq!(labels.span_name(b), Some("tracing_context::tests::b"));
        assert_eq!(labels.span_name(0), None);
        assert_eq!(labels.span_name(u64::MAX), None);
    }

    #[test]
    fn labels_format_ids_as_fixed_width_lowercase_hex() {
        let name = register_span_name("GET /users/{id}");
        let mut strings = StringTable::new();
        let mut labels = Labels::default();
        let mut text = |context, strings: &mut StringTable| {
            let labels = labels.of(context, strings).to_vec();
            let mut table = Vec::new();
            strings.clone_pprof_table(&mut table);
            labels
                .iter()
                .map(|label| {
                    (
                        table[label.key.index as usize].clone(),
                        table[label.value.index as usize].clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let pairs = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|&(k, v)| (k.to_owned(), v.to_owned()))
                .collect::<Vec<_>>()
        };
        assert_eq!(text(TracingContext::NONE, &mut strings), pairs(&[]));
        assert_eq!(
            text(
                TracingContext {
                    span_id: 0xab,
                    span_name: name,
                    trace_id: 0x0102_0000_0000_0000_0000_0000_0000_00ff,
                },
                &mut strings
            ),
            pairs(&[
                ("span_id", "00000000000000ab"),
                ("span_name", "GET /users/{id}"),
                ("trace_id", "010200000000000000000000000000ff"),
            ])
        );
        assert_eq!(
            text(
                TracingContext {
                    span_id: u64::MAX,
                    span_name: 0,
                    trace_id: 0,
                },
                &mut strings
            ),
            pairs(&[("span_id", "ffffffffffffffff")])
        );
        // An index nobody registered is left out rather than guessed.
        assert_eq!(
            text(
                TracingContext {
                    span_id: 1,
                    span_name: u64::MAX,
                    trace_id: u128::MAX,
                },
                &mut strings
            ),
            pairs(&[
                ("span_id", "0000000000000001"),
                ("trace_id", "ffffffffffffffffffffffffffffffff"),
            ])
        );
    }
}
