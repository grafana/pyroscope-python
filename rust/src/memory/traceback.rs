//! Traceback collection for sampled allocations.
//!
//! A [`Traceback`] is created (or reused from the heap tracker's pool) for every
//! sampled allocation, inside the allocator hook. It walks the current thread's
//! Python frames with direct struct reads (see [`super::frame`]), interns the
//! names, and holds the frames and the allocation's values until the heap
//! tracker exports them: once right away as an allocation sample, and with every
//! heap profile while the allocation is live.
//!
//! Interning and exporting take the string-table and profile-builder locks, one
//! at a time and never nested, and only allocate with the Rust allocator (libc
//! `malloc`), which never re-enters the Python allocator hooks. The walk takes
//! the string-table lock once for all its frames, and the heap export the
//! profile-builder lock once for all its samples.

use pyo3::ffi::{PyMemAllocatorDomain, PyThreadState};

use super::frame;
use super::gil_cell::GilCell;
use crate::encode::interner::Interner;
use crate::encode::pprof::{InternedFrame, MemoryProfile, PProfBuilder, StringID};

/// The maximum number of frames we can collect for a traceback.
/// Limited by the backend's maximum accepted frame count.
pub(crate) const TRACEBACK_MAX_NFRAME: u16 = 600;

/// Cap on the frames walked, skipped ones included, so that skipped or
/// malformed frames cannot make the walk in the allocator hook unbounded.
const TRACEBACK_MAX_WALKED_NFRAME: usize = 1024;

/// The maximum number of traceback samples we can store in the heap profiler.
pub(crate) const TRACEBACK_ARRAY_MAX_COUNT: usize = u16::MAX as usize;

/// The buffer that every walk fills (see [`Sample::begin_walk`]), with room
/// for the longest one: `max_nframe` frames and the truncation marker.
/// Allocated by the first walk, and kept. The walks run with the profiled GIL,
/// which [`GilCell`] stands for.
static WALK_BUFFER: GilCell<Vec<InternedFrame>> = GilCell::new(Vec::new());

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
    frames: Vec<InternedFrame>,
    max_nframes: usize,
    values: SampleValues,
    truncated: bool,
}

impl Sample {
    fn new(max_nframes: usize) -> Self {
        Self {
            // No reserve: a walk fills WALK_BUFFER, and the sample keeps
            // exactly its frames (see end_walk).
            frames: Vec::new(),
            max_nframes,
            values: SampleValues::default(),
            truncated: false,
        }
    }

    /// Starts a walk. Until [`Sample::end_walk`], the frames are pushed into
    /// `buffer`, which takes the place of the sample's own, empty, frames; it
    /// has room for `max_nframe` frames and the truncation marker, so the walk
    /// does not reallocate.
    fn begin_walk(&mut self, buffer: &mut Vec<InternedFrame>, max_nframe: u16) {
        // A new sample, or one cleared when it was returned to the pool.
        debug_assert!(self.frames.is_empty() && buffer.is_empty());
        buffer.reserve_exact(usize::from(max_nframe) + 1);
        std::mem::swap(&mut self.frames, buffer);
    }

    /// Ends a walk started with [`Sample::begin_walk`]. The sample gets its
    /// own frames back, with the walked frames moved in, and `buffer` is
    /// empty again.
    ///
    /// The frames get exactly the room they need, which keeps tracked samples
    /// small. A pooled sample keeps the room of its earlier samples and
    /// reallocates only for a deeper stack than any of them. (Rust allocates
    /// with libc `malloc`, so this does not re-enter the hooks.)
    fn end_walk(&mut self, buffer: &mut Vec<InternedFrame>) {
        std::mem::swap(&mut self.frames, buffer);
        // Exactly, as `append` alone would grow the room amortized.
        self.frames.reserve_exact(buffer.len());
        self.frames.append(buffer);
    }

    fn push_frame_impl(&mut self, function_name: StringID, file_name: StringID, line: i32) {
        self.frames.push(InternedFrame {
            function_name,
            file_name,
            line,
        });
    }

    /// Interns the names with `strings` and appends a frame, or records the
    /// drop once the frame buffer is full.
    fn push_frame(
        &mut self,
        strings: &mut Interner,
        function_name: &str,
        file_name: &str,
        line: i32,
    ) {
        if self.frames.len() >= self.max_nframes {
            self.incr_dropped_frames();
            return;
        }
        let function_name = strings.intern(function_name);
        let file_name = strings.intern(file_name);
        self.push_frame_impl(function_name, file_name, line);
    }

    /// Ends a walk: after a truncated one, appends the countless
    /// `<truncated>` frame on the root side, once.
    ///
    /// The walk appends it, with its string-table lock, so that exports
    /// intern nothing: the heap export can then hold the profile builder's
    /// lock for all its samples, which the lock order (string table first)
    /// would not allow if it interned.
    fn push_truncation_marker(&mut self, strings: &mut Interner) {
        if self.truncated {
            const MARKER: &str = "<truncated>";
            let id = strings.intern(MARKER);
            self.push_frame_impl(id, id, 0);
            self.truncated = false;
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
        self.truncated = false;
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

    /// Frames were dropped: see [`Sample::push_truncation_marker`].
    fn incr_dropped_frames(&mut self) {
        self.truncated = true;
    }

    #[cfg(all(test, not(miri)))]
    pub(crate) fn frames(&self) -> &[InternedFrame] {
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

    #[cfg(all(test, not(miri)))]
    pub(crate) fn truncated(&self) -> bool {
        self.truncated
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
            sample: Sample::new(max_nframe.into()),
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
        // nothing in the walk calls into CPython or uses WALK_BUFFER.
        unsafe {
            WALK_BUFFER.with(|buffer| {
                self.sample.begin_walk(buffer, max_nframe);
                push_stacktrace_to_sample_no_refcount(&mut self.sample, max_nframe, tstate);
                self.sample.end_walk(buffer);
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

/// Pushes the frames of `tstate` to the sample, innermost first.
///
/// The frames are read directly (see [`super::frame`]), not with
/// `PyThreadState_GetFrame()` / `PyFrame_GetBack()` / `PyFrame_GetCode()`:
/// those return new references, and inside an allocator hook their INCREF /
/// DECREF pairs can themselves allocate or free.
///
/// # Safety
///
/// The calling thread holds the GIL, and `tstate` is its attached thread
/// state.
unsafe fn push_stacktrace_to_sample_no_refcount(
    sample: &mut Sample,
    max_nframe: u16,
    tstate: *mut PyThreadState,
) {
    // SAFETY (here and in the loop): the GIL is held and tstate is this
    // thread's, so every frame reached from it is on the current thread's
    // frame chain and keeps its code object alive; see the frame module docs.
    let current_frame = unsafe { frame::get_frame_from_tstate(tstate) };
    // One string-table lock for the whole walk. Nothing in the walk takes
    // another lock or calls into CPython.
    let mut strings = Interner::lock();
    if current_frame.is_null() {
        sample.push_frame(&mut strings, "<no Python frames>", "<unknown>", 0);
        return;
    }

    let mut pushed_frames: u16 = 0;
    let mut walked_frames: usize = 0;
    let mut current = current_frame;
    while !current.is_null() {
        walked_frames += 1;
        if walked_frames > TRACEBACK_MAX_WALKED_NFRAME {
            sample.incr_dropped_frames();
            break;
        }

        if pushed_frames >= max_nframe {
            sample.incr_dropped_frames();
            break;
        }

        // SAFETY: see above.
        unsafe {
            let code = frame::get_code_if_not_skip(current);
            if !code.is_null() {
                let name = frame::unicode_to_str_no_alloc(frame::get_code_name(code));
                let filename = frame::unicode_to_str_no_alloc(frame::get_code_filename(code));
                let line = frame::memalloc_get_lineno(current, code);

                sample.push_frame(&mut strings, name, filename, line);
                pushed_frames += 1;
            }
            current = frame::get_previous_frame(current);
        }
    }
    sample.push_truncation_marker(&mut strings);
}
