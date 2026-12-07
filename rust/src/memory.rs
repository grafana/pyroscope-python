use crate::utils::TimeRange;
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;

#[derive(Clone)]
pub struct Config {
    pub enabled: bool,
    pub enable_mem_domain: bool,
    pub max_nframe: u16,
    pub heap_sample_size: u64,
}

pub fn start(_py: Python<'_>, config: &Config) -> PyResult<()> {
    if !config.enabled {
        return Ok(());
    }
    // The hooks walk and resolve stacks through kindasafe, like the signal sampler.
    // SAFETY: kindasafe serializes and caches initialization, including failures. SDK users
    // must coordinate other SIGSEGV/SIGBUS users during installation, preserve the installed
    // handlers across profiler restarts, and keep chained callbacks compatible and loaded, as
    // documented in README.md and the unwinder.
    unsafe { kindasafe_init::init() }.map_err(|error| {
        PyRuntimeError::new_err(format!(
            "failed to install memory fault handlers: {error:?}"
        ))
    })?;
    // SAFETY: the Python token proves the GIL is held, and recovery was installed above.
    unsafe {
        pyroscope_memalloc::start(
            config.max_nframe,
            config.heap_sample_size,
            config.enable_mem_domain,
            &implementation::SINK,
        )
    }
    .map_err(|err| {
        if err.is_value_error() {
            PyValueError::new_err(err.to_string())
        } else {
            PyRuntimeError::new_err(err.to_string())
        }
    })
}

pub fn stop(_py: Python<'_>) {
    // SAFETY: the Python token proves the GIL is held.
    unsafe { pyroscope_memalloc::stop() };
    implementation::clear_samples();
}

/// Runs from `os.register_at_fork(after_in_child=...)`, with the GIL held.
pub fn postfork_child() {
    // SAFETY: Python runs after_in_child hooks with the GIL held.
    unsafe { pyroscope_memalloc::postfork_child() };
    implementation::postfork_child();
}

pub fn dump_pprof(heap_sample_size: u64, time_range: &TimeRange) -> Option<Vec<u8>> {
    implementation::dump_pprof(heap_sample_size, time_range)
}

mod implementation {
    use crate::encode::pprof::ffi::{FFIFrame, FFISampleValues};
    use crate::encode::pprof::{MemoryProfile, PProfBuilder, StringTable};
    use crate::forksafety::LeakableMutex;
    use crate::utils::TimeRange;
    use prost::Message;
    use pyo3::prelude::*;
    use std::ops::{Deref, DerefMut};

    static PROFILE_BUILDER: LeakableMutex<PProfBuilder<MemoryProfile>> = LeakableMutex::new();

    /// Receives the profiler's samples inside the allocator hooks, with the GIL held. Both
    /// locks it takes are only held briefly and never across Python code; the global
    /// allocator is the system one, not CPython's.
    pub(super) struct Sink;

    pub(super) static SINK: Sink = Sink;

    impl pyroscope_memalloc::Sink for Sink {
        fn with_strings(&self, f: &mut dyn FnMut(&mut StringTable)) {
            if let Ok(mut strings) = crate::encode::interner::string_table().lock() {
                f(&mut strings);
            }
        }

        fn push(&self, frames: &[FFIFrame], values: &FFISampleValues) {
            if frames.is_empty() {
                return;
            }
            if let Ok(mut pb) = PROFILE_BUILDER.mutex().lock() {
                pb.add_ffi_sample(frames, values);
            }
        }
    }

    pub fn postfork_child() {
        #[cfg(not(miri))]
        PROFILE_BUILDER.leak_and_reset();
        #[cfg(miri)]
        let _ = PROFILE_BUILDER.leak_and_reset();
    }

    /// Discard the samples buffered for the next memory profile.
    ///
    /// Called from `stop()` after the allocator hooks are uninstalled. Every
    /// hook runs with the GIL held and `stop()` itself holds the GIL, so no
    /// hook can be mid-push here. Without this, samples buffered by a stopped
    /// session (or inherited from the parent after fork, since the fork-child
    /// handler also goes through `stop()`) would leak into the next session's
    /// first profile.
    ///
    /// Interned strings are deliberately *not* dropped here: the table in
    /// `crate::encode::interner` is cleared by `ffikit::stop_profilers`.
    pub fn clear_samples() {
        let mut pb = PROFILE_BUILDER
            .mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        pb.reset();
    }

    pub fn dump_pprof(heap_sample_size: u64, time_range: &TimeRange) -> Option<Vec<u8>> {
        // try_attach skips the flush while finalizing on 3.13+ only; on
        // older Pythons the atexit hook is the actual protection.
        let profile = Python::try_attach(|_| {
            // SAFETY: attached, so the GIL is held.
            unsafe { pyroscope_memalloc::export_heap() };
            let st = crate::encode::interner::string_table().lock();
            let pb = PROFILE_BUILDER.mutex().lock();
            match (st, pb) {
                (Ok(mut st), Ok(mut pb)) => {
                    pb.set_profile_type(st.deref_mut(), heap_sample_size);
                    pb.take_profile_and_reset(st.deref(), time_range)
                }
                _ => None,
            }
        })??;
        Some(profile.encode_to_vec())
    }
}
