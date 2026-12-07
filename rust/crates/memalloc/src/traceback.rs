//! A sampled allocation's stack and values, collected with the signal sampler's walker and
//! resolver.

use crate::Sink;
use crate::sample::Sample;
use pyroscope_pprof::StringTable;
use pyroscope_pprof::ffi::FFIFrame;
use pyroscope_python_resolve::{Lines, PYO3Types, Resolver};
use pyroscope_python_unwind::{Direct, Error, Frame, MAX_FRAMES, unwind_thread_state};

/// The maximum number of frames collected for a traceback, limited by the backend's maximum
/// accepted frame count. The walker visits at most [`MAX_FRAMES`] frames, so a smaller
/// `max_nframe` is the effective limit.
pub const TRACEBACK_MAX_NFRAME: u16 = 600;

/// The maximum number of tracked allocations (live heap samples).
pub(crate) const TRACEBACK_ARRAY_MAX_COUNT: usize = u16::MAX as usize;

/// The frame appended when frames were dropped, and the only frame of a stack deeper than the
/// walker visits.
pub const TRUNCATED_MARKER: &str = "<truncated>";

/// The walker's frame buffer and the resolver's decoding storage, allocated once per profiler
/// session, outside the hooks' hot path.
pub(crate) struct StackReader {
    frames: Vec<Frame>,
    resolver: Resolver<PYO3Types, Direct>,
}

impl StackReader {
    pub(crate) fn new() -> Self {
        Self {
            frames: vec![Frame::default(); MAX_FRAMES],
            resolver: Resolver::new(Lines::LastInstruction),
        }
    }
}

pub(crate) struct Traceback {
    pub(crate) sample: Sample,
}

impl Traceback {
    /// Collects the current thread's Python frames.
    ///
    /// # Safety
    /// The GIL must be held, from inside the allocator hook or with the calling thread's frame
    /// chain otherwise live, on a thread of the main interpreter: the stack is read with plain
    /// loads.
    pub(crate) unsafe fn new(
        size: usize,
        weighted_size: usize,
        max_nframe: u16,
        reader: &mut StackReader,
        sink: &dyn Sink,
    ) -> Box<Self> {
        let mut traceback = Box::new(Self {
            sample: Sample::new(usize::from(max_nframe)),
        });
        if max_nframe != 0 {
            // SAFETY: the caller's contract.
            unsafe { traceback.init_sample(size, weighted_size, max_nframe, reader, sink) };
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
        reader: &mut StackReader,
        sink: &dyn Sink,
    ) {
        // Size 0 allocations are legal and can be sampled, e.g. when an allocation made while
        // sampling pushed the counter over the threshold. Defensively make sure size isn't 0.
        let adjusted_size = size.max(1);
        let count = (weighted_size as f64 / adjusted_size as f64) as usize;
        self.sample.push_alloc(weighted_size, count);

        // SAFETY: the caller's contract.
        unsafe { push_stacktrace(&mut self.sample, max_nframe, reader, sink) };
    }
}

/// The single frame that stands for a stack the walker could not collect. The sample keeps its
/// weight under it, so the profile totals stay unbiased.
fn unwind_error_marker(error: Error) -> &'static str {
    match error {
        Error::NoThreadState => "<no thread state>",
        Error::EmptyStack => "<no Python frames>",
        Error::Truncated => TRUNCATED_MARKER,
        Error::Read => "<unreadable frame>",
        Error::InvalidCodeType => "<invalid code object>",
        Error::InvalidFrameOwner => "<invalid frame owner>",
    }
}

/// A marker frame, with the marker as both function and file name.
fn marker(strings: &mut StringTable, name: &str) -> FFIFrame {
    let id = strings.add(name);
    FFIFrame {
        function_name: (&id).into(),
        file_name: (&id).into(),
        line: 0,
    }
}

/// Collects the calling thread's frames, innermost first, keeping at most `max_nframe` and a
/// [`TRUNCATED_MARKER`] when there were more, and pushes them to `sample`.
///
/// The walker reads frame and code pointers without changing refcounts: inside the allocator
/// hook each `Py_INCREF` / `Py_DECREF` pair could itself allocate or free, re-entering the hook.
///
/// # Safety
/// As for [`Traceback::new`].
unsafe fn push_stacktrace(
    sample: &mut Sample,
    max_nframe: u16,
    reader: &mut StackReader,
    sink: &dyn Sink,
) {
    // PyThreadState_Get would abort the process when there is no thread state. The unchecked
    // variant keeps the hook alive and reports the condition as a frame instead.
    // SAFETY: reads the calling thread's thread-state pointer.
    let tstate = unsafe { pyo3_ffi::compat::PyThreadState_GetUnchecked() } as usize;
    let StackReader { frames, resolver } = reader;
    // SAFETY: the caller's contract. The calling thread's chain is live and only this thread,
    // holding the GIL, changes it; its frames keep their code objects alive.
    let stack = unsafe { unwind_thread_state::<Direct>(tstate, frames) };
    sink.with_strings(&mut |strings| {
        let stack = match stack {
            Ok(stack) => stack,
            Err(error) => {
                sample.push_frame(marker(strings, unwind_error_marker(error)));
                return;
            }
        };
        let kept = &stack[..stack.len().min(usize::from(max_nframe))];
        // Count 0: the signal sampler's metrics describe its own samples.
        // SAFETY: as for the walk; the code objects keep their names and line tables alive,
        // and nothing runs Python code or frees objects while the hook resolves them.
        match unsafe { resolver.resolve_stack(kept, 0, strings) } {
            Ok(resolved) => {
                for frame in resolved {
                    // -1 means no source line; profiles carry 0 there, like the CPU profile's.
                    sample.push_frame(FFIFrame {
                        line: frame.line.max(0),
                        ..*frame
                    });
                }
                if kept.len() < stack.len() {
                    sample.push_frame(marker(strings, TRUNCATED_MARKER));
                }
            }
            Err(_) => sample.push_frame(marker(strings, "<unresolved frames>")),
        }
    });
}
