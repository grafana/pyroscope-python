//! A sampled allocation's stack and values. Port of `_memalloc_tb.cpp`.

use crate::Sink;
use crate::frame;
use crate::sample::Sample;

/// The maximum number of frames collected for a traceback, limited by the backend's maximum
/// accepted frame count.
pub const TRACEBACK_MAX_NFRAME: u16 = 600;

/// Hard cap on raw frame-chain traversal, separate from [`TRACEBACK_MAX_NFRAME`] so skipped or
/// malformed frames cannot leave the allocator-hook walk effectively unbounded.
pub(crate) const TRACEBACK_MAX_WALKED_NFRAME: usize = 1024;

/// The maximum number of tracked allocations (live heap samples).
pub(crate) const TRACEBACK_ARRAY_MAX_COUNT: usize = u16::MAX as usize;

pub(crate) struct Traceback {
    pub(crate) sample: Sample,
    // Upstream also records a monotonic birth timestamp; Pyroscope profiles do not carry it.
}

impl Traceback {
    /// Collects the current thread's Python frames.
    ///
    /// # Safety
    /// The GIL must be held, from inside the allocator hook or with the calling thread's frame
    /// chain otherwise live.
    pub(crate) unsafe fn new(
        size: usize,
        weighted_size: usize,
        max_nframe: u16,
        sink: &dyn Sink,
    ) -> Box<Self> {
        let mut traceback = Box::new(Self {
            sample: Sample::new(usize::from(max_nframe)),
        });
        if max_nframe != 0 {
            // SAFETY: the caller's contract.
            unsafe { traceback.init_sample(size, weighted_size, max_nframe, sink) };
        }
        traceback
    }

    /// Populates this traceback with allocation data and frames. Assumes the sample is clean
    /// (cleared when returned to the pool).
    ///
    /// # Safety
    /// As for [`Traceback::new`].
    pub(crate) unsafe fn init_sample(
        &mut self,
        size: usize,
        weighted_size: usize,
        max_nframe: u16,
        sink: &dyn Sink,
    ) {
        // Size 0 allocations are legal and can be sampled, e.g. when an allocation made while
        // sampling pushed the counter over the threshold. Defensively make sure size isn't 0.
        let adjusted_size = size.max(1);
        let count = (weighted_size as f64 / adjusted_size as f64) as usize;
        self.sample.push_alloc(weighted_size, count);
        // Upstream pushes the allocator domain and the thread id here. Pyroscope exports neither.

        // SAFETY: the caller's contract.
        unsafe { push_stacktrace_to_sample_no_refcount(&mut self.sample, max_nframe, sink) };
    }
}

/// Collects frames from the current thread's frame chain and pushes them to `sample`.
///
/// Reads frame pointers directly (borrowed, no refcount change) instead of
/// `PyThreadState_GetFrame` / `PyFrame_GetBack` / `PyFrame_GetCode`, which return new
/// references: inside the allocator hook each `Py_INCREF` / `Py_DECREF` pair could itself
/// allocate or free, re-entering the hook.
///
/// # Safety
/// As for [`Traceback::new`].
unsafe fn push_stacktrace_to_sample_no_refcount(
    sample: &mut Sample,
    max_nframe: u16,
    sink: &dyn Sink,
) {
    // Upstream calls PyThreadState_Get, which aborts the process when there is no thread state.
    // The unchecked variant keeps the hook alive and reports the condition as a frame instead.
    // SAFETY: reads the calling thread's thread-state pointer.
    let tstate = unsafe { pyo3_ffi::compat::PyThreadState_GetUnchecked() };
    if tstate.is_null() {
        sample.push_frame(sink, "<no thread state>", "<unknown>", 0);
        return;
    }

    // SAFETY: the calling thread's live thread state, with the GIL held.
    let mut current = unsafe { frame::frame_from_tstate(tstate) };
    if current.is_null() {
        sample.push_frame(sink, "<no Python frames>", "<unknown>", 0);
        return;
    }

    let mut pushed_frames = 0u16;
    let mut walked_frames = 0usize;
    while !current.is_null() {
        // Safety cap on raw traversal, independent of emitted frames.
        walked_frames += 1;
        if walked_frames > TRACEBACK_MAX_WALKED_NFRAME {
            sample.incr_dropped_frames();
            break;
        }
        // Once the frame cap is reached, record that deeper frames were omitted and stop before
        // doing more line-number or filename work.
        if pushed_frames >= max_nframe {
            sample.incr_dropped_frames();
            break;
        }

        // SAFETY: `current` is on the calling thread's live chain; the GIL keeps it and its
        // code object alive for the duration of the walk.
        unsafe {
            if let Some(code) = frame::code_if_not_skip(current) {
                let name = frame::unicode_to_str_no_alloc(frame::code_name(code));
                let filename = frame::unicode_to_str_no_alloc(frame::code_filename(code));
                let line = frame::lineno(current, code);
                sample.push_frame(sink, name, filename, line);
                pushed_frames += 1;
            }
            current = frame::previous(current);
        }
    }
}
