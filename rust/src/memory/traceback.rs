use pyo3::ffi::{PyMemAllocatorDomain, PyThreadState};
use pyroscope_python_resolve::{Direct, Lines, PYO3Types, Resolver};
use pyroscope_python_unwind::{self as unwind, Frame, MAX_FRAMES, Metrics};
use std::sync::atomic::Ordering;

use super::gil_cell::GilCell;
use crate::encode::interner::string_table;
use crate::encode::pprof::{
    MemoryProfile, PProfBuilder,
    ffi::{FFIFrame, FFIInternedString},
};

pub(crate) const TRACEBACK_MAX_NFRAME: u16 = MAX_FRAMES as u16;

pub(super) static DROPPED_COUNT: Metrics = Metrics::new();
pub(super) static DROPPED_SPACE: Metrics = Metrics::new();

pub(crate) const TRACEBACK_ARRAY_MAX_COUNT: usize = u16::MAX as usize;

static WALK: GilCell<Option<Walk>> = GilCell::new(None);

struct Walk {
    frames: Vec<Frame>,
    resolver: Resolver<PYO3Types, Direct>,
}

#[derive(Default)]
pub(crate) struct SampleValues {
    pub(crate) alloc_space: usize,
    pub(crate) alloc_count: usize,
    pub(crate) heap_space: usize,
    pub(crate) heap_count: usize,
}

pub(crate) struct Sample {
    frames: Vec<FFIFrame>,
    values: SampleValues,
}

impl Sample {
    fn new() -> Self {
        Self {
            frames: Vec::new(),
            values: SampleValues::default(),
        }
    }

    pub(crate) fn push_alloc(&mut self, size: usize, count: usize) {
        self.values.alloc_space = self.values.alloc_space.wrapping_add(size);
        self.values.alloc_count = self.values.alloc_count.wrapping_add(count);
    }

    pub(crate) fn push_heap(&mut self, size: usize, count: usize) {
        self.values.heap_space = self.values.heap_space.wrapping_add(size);
        self.values.heap_count = self.values.heap_count.wrapping_add(count);
    }

    pub(crate) fn reset_alloc(&mut self) {
        self.values.alloc_space = 0;
        self.values.alloc_count = 0;
    }

    pub(crate) fn clear(&mut self) {
        self.values = SampleValues::default();
        self.frames.clear();
    }

    pub(crate) fn export_sample(&self) {
        super::with_profile_builder(|pb| self.export_sample_to(pb));
    }

    pub(crate) fn export_sample_to(&self, pb: &mut PProfBuilder<MemoryProfile>) {
        if self.frames.is_empty() {
            return;
        }
        super::add_sample(pb, &self.frames, &self.values);
    }

    #[cfg(all(test, not(miri)))]
    pub(crate) fn frames(&self) -> &[FFIFrame] {
        &self.frames
    }

    #[cfg(all(test, not(miri)))]
    pub(crate) fn frames_capacity(&self) -> usize {
        self.frames.capacity()
    }

    #[cfg(test)]
    pub(crate) fn values(&self) -> &SampleValues {
        &self.values
    }
}

pub(crate) struct Traceback {
    pub(crate) sample: Sample,
}

impl Traceback {
    pub(crate) unsafe fn new(
        size: usize,
        weighted_size: usize,
        max_nframe: u16,
        domain: PyMemAllocatorDomain,
        tstate: *mut PyThreadState,
    ) -> Self {
        let mut tb = Self {
            sample: Sample::new(),
        };
        if max_nframe == 0 {
            return tb;
        }
        unsafe { tb.init_sample(size, weighted_size, max_nframe, domain, tstate) };
        tb
    }

    pub(crate) unsafe fn init_sample(
        &mut self,
        size: usize,
        weighted_size: usize,
        max_nframe: u16,
        domain: PyMemAllocatorDomain,
        tstate: *mut PyThreadState,
    ) {
        self.sample
            .push_alloc(weighted_size, alloc_count(size, weighted_size));
        let _ = domain;

        unsafe {
            WALK.with(|walk| {
                let walk = walk.get_or_insert_with(|| Walk {
                    frames: Vec::new(),
                    resolver: Resolver::new(LINES),
                });
                walk.push_frames(&mut self.sample, max_nframe, tstate);
            });
        }
    }
}

pub(super) fn alloc_count(size: usize, weighted_size: usize) -> usize {
    let adjusted_size = if size > 0 { size } else { 1 };
    let scaled_count = weighted_size as f64 / adjusted_size as f64;
    scaled_count as usize
}

impl Walk {
    unsafe fn push_frames(
        &mut self,
        sample: &mut Sample,
        max_nframe: u16,
        tstate: *mut PyThreadState,
    ) {
        debug_assert!(sample.frames.is_empty());
        let max_nframe = usize::from(max_nframe);
        if self.frames.len() < max_nframe {
            self.frames.resize(max_nframe, Frame::default());
        }
        let stack = unsafe {
            unwind::unwind_thread_state::<Direct>(tstate as usize, &mut self.frames[..max_nframe])
        };
        let frames = match stack {
            Ok(frames) => frames,
            Err(error) => {
                DROPPED_COUNT.record(error, sample.values.alloc_count);
                DROPPED_SPACE.record(error, sample.values.alloc_space);
                return;
            }
        };
        let mut strings = string_table().lock().unwrap_or_else(|e| e.into_inner());
        match unsafe { self.resolver.resolve_stack(frames, &mut strings) } {
            Ok(frames) => {
                sample.frames.reserve_exact(frames.len());
                sample.frames.extend(frames.iter().map(|frame| FFIFrame {
                    function_name: FFIInternedString {
                        index: frame.function_name.index,
                    },
                    file_name: FFIInternedString {
                        index: frame.file_name.index,
                    },
                    line: frame.line,
                }));
            }
            Err(_) => {
                DROPPED_COUNT
                    .resolve_error
                    .fetch_add(sample.values.alloc_count, Ordering::Relaxed);
                DROPPED_SPACE
                    .resolve_error
                    .fetch_add(sample.values.alloc_space, Ordering::Relaxed);
            }
        }
    }
}

const LINES: Lines = Lines::LastInstruction;
