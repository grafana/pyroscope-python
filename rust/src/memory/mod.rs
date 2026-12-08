mod alloc;
#[cfg(all(test, not(miri)))]
mod cpython_tests;
mod frame;
#[cfg_attr(
    Py_3_12,
    allow(
        dead_code,
        reason = "the heap tracker only disables the GC before 3.12"
    )
)]
mod gc_guard;
mod gil_cell;
mod heap;
mod linetable;
mod random;
mod reentrant;
#[cfg(test)]
#[rustfmt::skip]
mod sampling_reference;
mod traceback;

use crate::encode::pprof::InternedFrame;
use crate::utils::TimeRange;
use pyo3::prelude::*;
use traceback::SampleValues;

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

    alloc::memalloc_start(
        py,
        config.max_nframe,
        config.heap_sample_size,
        config.enable_mem_domain,
    )
}

pub fn stop(py: Python<'_>) {
    alloc::memalloc_stop(py);
    implementation::clear_samples();
}

pub fn postfork_child(_py: Python<'_>) {
    // SAFETY: the GIL is held.
    unsafe {
        heap::memalloc_heap_postfork_child();
    }
    implementation::postfork_child();
}

fn push_sample(frames: &[InternedFrame], values: &SampleValues) {
    implementation::push_sample(frames, values);
}

pub fn dump_pprof(heap_sample_size: u64, time_range: &TimeRange) -> Option<Vec<u8>> {
    implementation::dump_pprof(heap_sample_size, time_range)
}

mod implementation {
    use super::traceback::SampleValues;
    use crate::encode::pprof::{FunctionMirror, InternedFrame, MemoryProfile, PProfBuilder};
    use crate::forksafety::LeakableMutex;
    use crate::utils::TimeRange;
    use prost::Message;
    use pyo3::prelude::*;
    use std::ops::{Deref, DerefMut};

    static PROFILE_BUILDER: LeakableMutex<PProfBuilder<MemoryProfile>> = LeakableMutex::new();

    pub fn push_sample(frames: &[InternedFrame], values: &SampleValues) {
        if let Ok(mut pb) = PROFILE_BUILDER.mutex().lock() {
            pb.add_sample(
                frames.iter().map(|frame| {
                    (
                        FunctionMirror {
                            name: frame.function_name,
                            filename: frame.file_name,
                        },
                        i64::from(frame.line),
                    )
                }),
                // In the order of MemoryProfile's sample types: alloc_objects,
                // alloc_space, inuse_objects, inuse_space.
                [
                    values.alloc_count as i64,
                    values.alloc_space as i64,
                    values.heap_count as i64,
                    values.heap_space as i64,
                ],
            );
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
    /// `crate::encode::interner` is shared by every profiler and cleared by
    /// `ffikit::stop_profilers`.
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
        let profile = Python::try_attach(|py| {
            // Flush the heap inuse samples.
            super::alloc::memalloc_heap_py(py);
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
