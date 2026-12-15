//! Traceback collection for sampled allocations.
//!
//! A [`Traceback`] is created (or reused from the heap tracker's pool) for every
//! sampled allocation, inside the allocator hook. It walks the current thread's
//! Python frames with `pyroscope-python-unwind`, resolves them with
//! `pyroscope-python-resolve`, both reading with plain loads ([`Direct`]),
//! interns the names, and holds the frames and the allocation's values until the
//! heap tracker exports them: once right away as an allocation sample, and with
//! every heap profile while the allocation is live.
//!
//! Interning and exporting take the string-table and profile-builder locks, one
//! at a time and never nested, and only allocate with the Rust allocator (libc
//! `malloc`), which never re-enters the Python allocator hooks. The walk takes
//! the string-table lock once for all its frames, and the heap export the
//! profile-builder lock once for all its samples.

use pyo3::ffi::{PyMemAllocatorDomain, PyThreadState};
use pyroscope_python_resolve::{self as resolve, Direct, Lines, PYO3Types, Resolver};
use pyroscope_python_unwind::{self as unwind, Frame};

use super::gil_cell::GilCell;
use crate::encode::interner::Interner;
use crate::encode::pprof::{MemoryProfile, PProfBuilder, StringID, ffi::FFIFrame};

/// The maximum number of frames we can collect for a traceback.
/// Limited by the backend's maximum accepted frame count.
pub(crate) const TRACEBACK_MAX_NFRAME: u16 = 600;

/// Cap on the frames walked, skipped ones included, so that skipped or
/// malformed frames cannot make the walk in the allocator hook unbounded.
const TRACEBACK_MAX_WALKED_NFRAME: usize = 1024;

/// The maximum number of traceback samples we can store in the heap profiler.
pub(crate) const TRACEBACK_ARRAY_MAX_COUNT: usize = u16::MAX as usize;

/// What every walk reuses: room for the longest one, and the resolver's
/// buffers. Created by the first walk, and kept. The walks run with the
/// profiled GIL, which [`GilCell`] stands for.
static WALK: GilCell<Option<Walk>> = GilCell::new(None);

struct Walk {
    frames: Vec<Frame>,
    resolver: Resolver<PYO3Types, Direct>,
}

/// The values of one sampled allocation.
#[derive(Default)]
pub(crate) struct SampleValues {
    pub(crate) alloc_space: usize,
    pub(crate) alloc_count: usize,
    pub(crate) heap_space: usize,
    pub(crate) heap_count: usize,
}

/// Interned frames, innermost first, and the values of one sampled allocation.
pub(crate) struct Sample {
    frames: Vec<FFIFrame>,
    values: SampleValues,
}

impl Sample {
    fn new() -> Self {
        Self {
            // No reserve: a walk reserves exactly its frames.
            frames: Vec::new(),
            values: SampleValues::default(),
        }
    }

    fn push_frame(&mut self, function_name: StringID, file_name: StringID, line: i32) {
        self.frames.push(FFIFrame {
            function_name: (&function_name).into(),
            file_name: (&file_name).into(),
            line,
        });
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

    /// Pushes the frames and values to the memory profile. A sample without
    /// frames is not exported.
    pub(crate) fn export_sample(&self) {
        super::with_profile_builder(|pb| self.export_sample_to(pb));
    }

    /// [`Sample::export_sample`] into the memory profile's builder, which the
    /// caller locked (for many samples).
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

/// The frames and values of one sampled allocation.
pub(crate) struct Traceback {
    pub(crate) sample: Sample,
}

impl Traceback {
    /// A new traceback, initialized with [`Traceback::init_sample`].
    ///
    /// # Safety
    ///
    /// As for [`Traceback::init_sample`], unless `max_nframe` is 0: then no
    /// frame is read and `tstate` is not used.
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
        // SAFETY: see above.
        unsafe { tb.init_sample(size, weighted_size, max_nframe, domain, tstate) };
        tb
    }

    /// Initializes this traceback with the allocation's values and the frames
    /// of `tstate`. The sample is clean: new, or cleared when it was returned
    /// to the pool.
    ///
    /// # Safety
    ///
    /// The calling thread holds the profiled GIL (see [`super::gil_cell`]), as
    /// the allocator hooks that sample do, and `tstate` is its attached thread
    /// state.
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
        // The memory profile does not record the domain.
        let _ = domain;

        // SAFETY: the calling thread holds the profiled GIL (see above), and
        // nothing in the walk calls into CPython or uses WALK.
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

/// The allocation count of a sample: how many allocations of `size` bytes its
/// weighted size stands for.
pub(super) fn alloc_count(size: usize, weighted_size: usize) -> usize {
    // A 0-byte allocation can be sampled, e.g. when a reentrant allocation
    // reached the target: the next allocation is sampled, whatever its size.
    let adjusted_size = if size > 0 { size } else { 1 };
    let scaled_count = weighted_size as f64 / adjusted_size as f64;
    scaled_count as usize
}

impl Walk {
    /// Pushes the frames of `tstate` to the sample, innermost first, at most
    /// `max_nframe` of them, with the countless `<truncated>` frame on the
    /// root side if the walk stopped before the end of the chain. A walk that
    /// finds no frame pushes a placeholder, so that the sample is kept.
    ///
    /// The frames are read directly, not with `PyThreadState_GetFrame()` /
    /// `PyFrame_GetBack()` / `PyFrame_GetCode()`: those return new references,
    /// and inside an allocator hook their INCREF / DECREF pairs can themselves
    /// allocate or free.
    ///
    /// # Safety
    ///
    /// The calling thread holds the GIL, and `tstate` is its attached thread
    /// state.
    unsafe fn push_frames(
        &mut self,
        sample: &mut Sample,
        max_nframe: u16,
        tstate: *mut PyThreadState,
    ) {
        // A new sample, or one cleared when it was returned to the pool.
        debug_assert!(sample.frames.is_empty());
        let max_nframe = usize::from(max_nframe);
        if self.frames.len() < max_nframe {
            self.frames.resize(max_nframe, Frame::default());
        }
        // SAFETY (the walk and every resolution below): the GIL is held and
        // tstate is this thread's, so its frame chain does not change, and
        // every frame on it keeps its code object, with the code's names and
        // line table, alive and unchanged.
        let stack = unsafe {
            unwind::unwind_thread_state::<Direct, TRACEBACK_MAX_WALKED_NFRAME>(
                tstate as usize,
                &mut self.frames[..max_nframe],
            )
        };
        // One string-table lock for the whole walk. Nothing in the walk takes
        // another lock or calls into CPython.
        let mut strings = Interner::lock();
        let stack = match stack {
            Ok(stack) => stack,
            Err(unwind::Error::NoThreadState | unwind::Error::EmptyStack) => {
                let id = strings.intern("<no Python frames>");
                sample.push_frame(id, strings.intern(UNKNOWN), 0);
                return;
            }
            // A chain that CPython does not build.
            Err(_) => {
                let id = strings.intern(UNKNOWN);
                sample.push_frame(id, id, 0);
                return;
            }
        };
        // Exactly the room of the frames: tracked samples stay small, and a
        // pooled sample reallocates only for a deeper stack than its earlier
        // ones. (Rust allocates with libc `malloc`, so this does not re-enter
        // the hooks.)
        sample
            .frames
            .reserve_exact(stack.frames.len() + usize::from(stack.truncated));
        for frame in stack.frames {
            let name = unsafe { self.resolver.function_name(frame) };
            let name = strings.intern(name.unwrap_or(UNKNOWN));
            let file = unsafe { self.resolver.file_name(frame) };
            let file = strings.intern(file.unwrap_or(UNKNOWN));
            let line = unsafe { line(frame) };
            sample.push_frame(name, file, line);
        }
        // The walk interns the marker, so that exports intern nothing: the
        // heap export can then hold the profile builder's lock for all its
        // samples, which the lock order (string table first) would not allow
        // if it interned.
        if stack.truncated {
            let id = strings.intern("<truncated>");
            sample.push_frame(id, id, 0);
        }
    }
}

/// A frame's line is that of its current instruction.
const LINES: Lines = Lines::LastInstruction;

/// The name of what the walk cannot resolve.
const UNKNOWN: &str = "<unknown>";

/// The line of `frame` as the memory profile records it: 0 for an instruction
/// without one.
///
/// # Safety
///
/// As for [`resolve::line`] with [`Direct`].
#[inline(always)]
pub(super) unsafe fn line(frame: &Frame) -> i32 {
    unsafe { resolve::line::<PYO3Types, Direct>(frame, LINES) }.map_or(0, |line| line.max(0))
}
