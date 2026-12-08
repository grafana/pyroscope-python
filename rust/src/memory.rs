use crate::encode::pprof::ffi::{FFIFrame, FFISampleValues};
use crate::utils::TimeRange;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;

#[derive(Clone)]
pub struct Config {
    pub enabled: bool,
    pub enable_mem_domain: bool,
    pub max_nframe: u16,
    pub heap_sample_size: u64,
}

pub fn start(py: Python<'_>, config: &Config) -> PyResult<()> {
    if !config.enabled {
        return Ok(());
    }

    unsafe {
        if let Some(err) = PyErr::take(py) {
            return Err(err);
        }

        let status = implementation::memalloc_start(
            config.max_nframe,
            config.heap_sample_size,
            config.enable_mem_domain,
        );
        let err = PyErr::take(py);
        match (status, err) {
            (0, None) => Ok(()),
            (0, Some(err)) => {
                implementation::memalloc_stop();
                implementation::clear_samples();
                Err(err)
            }
            (_, Some(err)) => Err(err),
            (_, None) => Err(PyRuntimeError::new_err(
                "memory profiler failed to start without setting a Python exception",
            )),
        }
    }
}

pub fn stop(_py: Python<'_>) {
    unsafe {
        implementation::memalloc_stop();
    }
    implementation::clear_samples();
}

pub fn postfork_child() {
    unsafe {
        implementation::memalloc_heap_postfork_child();
    }
    implementation::postfork_child();
}

pub fn push_sample(frames: &[FFIFrame], values: &FFISampleValues) {
    implementation::push_sample(frames, values);
}

pub fn dump_pprof(heap_sample_size: u64, time_range: &TimeRange) -> Option<Vec<u8>> {
    implementation::dump_pprof(heap_sample_size, time_range)
}

mod implementation {
    use crate::encode::pprof::ffi::{FFIFrame, FFISampleValues};
    use crate::encode::pprof::{MemoryProfile, PProfBuilder};
    use crate::forksafety::LeakableMutex;
    use crate::utils::TimeRange;
    use prost::Message;
    use pyo3::prelude::*;

    static PROFILE_BUILDER: LeakableMutex<PProfBuilder<MemoryProfile>> = LeakableMutex::new();

    unsafe extern "C" {
        pub fn memalloc_start(
            max_nframe: u16,
            heap_sample_size: u64,
            enable_mem_domain: bool,
        ) -> i32;
        pub fn memalloc_stop();
        // flush heap inuse samples
        pub fn memalloc_heap_py();
        pub fn memalloc_heap_postfork_child();
    }

    pub fn push_sample(frames: &[FFIFrame], values: &FFISampleValues) {
        if let Ok(mut pb) = PROFILE_BUILDER.mutex().lock() {
            pb.add_ffi_sample(frames, values);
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
    /// Interned strings are deliberately *not* dropped here: this is also
    /// reached from `start()`'s rollback, and the table in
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
            unsafe {
                memalloc_heap_py();
            }
            let st = crate::encode::interner::string_table().lock();
            let pb = PROFILE_BUILDER.mutex().lock();
            match (st, pb) {
                // The shared table keeps every string interned since the
                // profiler started, and live heap samples keep its IDs across
                // uploads. Upload only the strings this profile references.
                (Ok(st), Ok(mut pb)) => {
                    pb.take_compacted_profile_and_reset(&st, heap_sample_size, time_range)
                }
                _ => None,
            }
        })??;
        Some(profile.encode_to_vec())
    }
}
