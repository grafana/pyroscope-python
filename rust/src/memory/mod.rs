mod alloc;
#[cfg(all(test, not(miri)))]
mod cpython_tests;
mod gil_cell;
mod heap;
mod random;
mod reentrant;
mod traceback;

use std::ops::{Deref, DerefMut};

use prost::Message;
use pyo3::prelude::*;

use crate::encode::pprof::{
    FunctionMirror, MemoryProfile, PProfBuilder, StringTable, ffi::FFIFrame,
};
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

fn with_profile_builder(f: impl FnOnce(&mut PProfBuilder<MemoryProfile>)) {
    if let Ok(mut pb) = PROFILE_BUILDER.mutex().lock() {
        f(&mut pb);
    }
}

fn add_sample(pb: &mut PProfBuilder<MemoryProfile>, frames: &[FFIFrame], values: &SampleValues) {
    pb.add_sample(
        frames.iter().map(|frame| {
            (
                FunctionMirror {
                    name: (&frame.function_name).into(),
                    filename: (&frame.file_name).into(),
                },
                i64::from(frame.line.max(0)),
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

fn record_dropped_samples(strings: &mut StringTable, pb: &mut PProfBuilder<MemoryProfile>) {
    let counts = traceback::DROPPED_COUNT.take_drop_counts();
    let spaces = traceback::DROPPED_SPACE.take_drop_counts();
    for ((reason, alloc_count), (_, alloc_space)) in counts.into_iter().zip(spaces) {
        if alloc_count == 0 && alloc_space == 0 {
            continue;
        }
        let frame = FFIFrame {
            function_name: (&strings.add(&format!("[dropped: {reason}]"))).into(),
            file_name: (&strings.add("")).into(),
            line: 0,
        };
        let values = SampleValues {
            alloc_count,
            alloc_space,
            ..SampleValues::default()
        };
        add_sample(pb, &[frame], &values);
    }
}

pub fn dump_pprof(heap_sample_size: u64, time_range: &TimeRange) -> Option<Vec<u8>> {
    // try_attach skips the flush while finalizing on 3.13+ only; on
    // older Pythons the atexit hook is the actual protection.
    let profile = Python::try_attach(|py| {
        alloc::memalloc_heap_py(py);
        let st = crate::encode::interner::string_table().lock();
        let pb = PROFILE_BUILDER.mutex().lock();
        match (st, pb) {
            (Ok(mut st), Ok(mut pb)) => {
                record_dropped_samples(st.deref_mut(), &mut pb);
                pb.set_profile_type(st.deref_mut(), heap_sample_size);
                pb.take_profile_and_reset(st.deref(), time_range)
            }
            _ => None,
        }
    })??;
    Some(profile.encode_to_vec())
}
