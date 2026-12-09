// Derived from Datadog's dd-trace-py memory profiler (Copyright 2016-Present Datadog, Inc.), used under the Apache License 2.0.

//! The memory profiler: allocator hooks, a heap tracker, and the memory
//! profile they export to.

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

use std::ops::{Deref, DerefMut};

use prost::Message;
use pyo3::prelude::*;

use crate::encode::pprof::{FunctionMirror, InternedFrame, MemoryProfile, PProfBuilder};
use crate::forksafety::LeakableMutex;
use crate::utils::TimeRange;
use traceback::SampleValues;

#[derive(Clone)]
pub struct Config {
    pub enabled: bool,
    pub enable_mem_domain: bool,
    pub max_nframe: u16,
    pub heap_sample_size: u64,
}

/// The memory profile of the current upload window: the allocation samples,
/// pushed as allocations are sampled, and the heap samples, pushed by each
/// [`dump_pprof`].
static PROFILE_BUILDER: LeakableMutex<PProfBuilder<MemoryProfile>> = LeakableMutex::new();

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

/// Uninstalls the allocator hooks, deletes the heap tracker, and discards the
/// samples buffered for the next memory profile.
///
/// Every hook that pushes a sample holds the profiled GIL (the hooks of
/// threads that do not hold it only forward the call, see the module docs of
/// `alloc`) and `stop()` itself holds that GIL, so no hook can be mid-push
/// when the samples are discarded. Without that, samples buffered by a
/// stopped session (or inherited from the parent after fork, since the
/// fork-child handler also goes through `stop()`) would leak into the next
/// session's first profile.
///
/// Interned strings are deliberately *not* dropped here: the table in
/// `crate::encode::interner` is shared by every profiler and cleared by
/// `ffikit::stop_profilers`.
pub fn stop(py: Python<'_>) {
    alloc::memalloc_stop(py);
    let mut pb = PROFILE_BUILDER
        .mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    pb.reset();
}

pub fn postfork_child(py: Python<'_>) {
    heap::memalloc_heap_postfork_child(py);
    #[cfg(not(miri))]
    PROFILE_BUILDER.leak_and_reset();
    #[cfg(miri)]
    let _ = PROFILE_BUILDER.leak_and_reset();
}

/// Runs `f` with the memory profile's builder locked, unless the lock is
/// poisoned. Lock order: take the string table's lock first, if both are
/// needed (see `crate::encode::interner::string_table`).
fn with_profile_builder(f: impl FnOnce(&mut PProfBuilder<MemoryProfile>)) {
    if let Ok(mut pb) = PROFILE_BUILDER.mutex().lock() {
        f(&mut pb);
    }
}

/// Adds the sample of one traceback to the memory profile `pb`: its frames,
/// innermost first, and its values in the order of [`MemoryProfile`]'s sample
/// types (alloc_objects, alloc_space, inuse_objects, inuse_space).
fn add_sample(
    pb: &mut PProfBuilder<MemoryProfile>,
    frames: &[InternedFrame],
    values: &SampleValues,
) {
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
        [
            values.alloc_count as i64,
            values.alloc_space as i64,
            values.heap_count as i64,
            values.heap_space as i64,
        ],
    );
}

pub fn dump_pprof(heap_sample_size: u64, time_range: &TimeRange) -> Option<Vec<u8>> {
    // try_attach skips the flush while finalizing on 3.13+ only; on
    // older Pythons the atexit hook is the actual protection.
    let profile = Python::try_attach(|py| {
        // Flush the heap inuse samples.
        alloc::memalloc_heap_py(py);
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
