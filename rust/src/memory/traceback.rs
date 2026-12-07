//! Traceback collection for sampled allocations.
//!
//! Port of dd's `_memalloc_tb.{h,cpp}` (`traceback_t`) together with Pyroscope's
//! `Pyroscope.h` (`Pyroscope::Sample`), the adapter that stored dd's samples and
//! exported them to the Rust profile builder instead of Datadog's `Sample`.
//!
//! A [`Traceback`] is created (or reused from the heap tracker's pool) for every
//! sampled allocation, inside the allocator hook. It walks the current thread's
//! Python frames with direct struct reads (see [`super::frame`]), interns the
//! names, and holds the frames and the allocation's values until the heap
//! tracker exports them: once right away as an allocation sample, and with every
//! heap profile while the allocation is live.
//!
//! The C++ heap tracker that is not ported yet owns tracebacks through the
//! `extern "C"` functions at the end of this file (declared in
//! `rust/include/pyroscope_ffi.h`; `dd-trace-py/pyroscope/Traceback.h` wraps them
//! in dd's `traceback_t`).
//!
//! Interning and exporting take the string-table and profile-builder locks, one
//! at a time and never nested, and only allocate with the Rust allocator (libc
//! `malloc`), which never re-enters the Python allocator hooks.

use pyo3::ffi::PyMemAllocatorDomain;

use super::frame;
use crate::encode::interner;
use crate::encode::pprof::ffi::{FFIFrame, FFIInternedString, FFISampleValues};

/// The maximum number of frames we can collect for a traceback.
/// Limited by the backend's maximum accepted frame count.
#[allow(
    dead_code,
    reason = "checked by the C++ hooks through the cbindgen header until they are ported"
)]
pub const TRACEBACK_MAX_NFRAME: u16 = 600;

/// Hard cap on raw frame-chain traversal.
/// Keep this separate from [`TRACEBACK_MAX_NFRAME`] so skipped or malformed frames
/// cannot leave the allocator-hook walk effectively unbounded. Set above the
/// backend frame limit while still keeping allocator-hook traversal finite.
const TRACEBACK_MAX_WALKED_NFRAME: usize = 1024;

/// The maximum number of traceback samples we can store in the heap profiler
/// (dd: `UINT16_MAX`, spelled out for cbindgen).
#[allow(
    dead_code,
    reason = "used by the C++ heap tracker through the cbindgen header until it is ported"
)]
pub const TRACEBACK_ARRAY_MAX_COUNT: usize = 65535;
const _: () = assert!(TRACEBACK_ARRAY_MAX_COUNT == u16::MAX as usize);

const fn zero_values() -> FFISampleValues {
    FFISampleValues {
        alloc_space: 0,
        alloc_count: 0,
        heap_space: 0,
        heap_count: 0,
    }
}

/// Pyroscope's `Pyroscope::Sample`: interned frames, innermost first, and the
/// values of one sampled allocation.
pub(crate) struct Sample {
    frames: Vec<FFIFrame>,
    max_nframes: usize,
    values: FFISampleValues,
    truncated: bool,
}

impl Sample {
    fn new(max_nframes: usize) -> Self {
        Self {
            // Room for the frames and the truncation marker, so that neither
            // the walk nor the export reallocates.
            frames: Vec::with_capacity(max_nframes + 1),
            max_nframes,
            values: zero_values(),
            truncated: false,
        }
    }

    fn push_frame_impl(
        &mut self,
        function_name: FFIInternedString,
        file_name: FFIInternedString,
        line: i32,
    ) {
        self.frames.push(FFIFrame {
            function_name,
            file_name,
            line,
        });
    }

    /// Interns the names and appends a frame, or records the drop once the
    /// frame buffer is full.
    fn push_frame(&mut self, function_name: &str, file_name: &str, line: i32) {
        if self.frames.len() >= self.max_nframes {
            self.incr_dropped_frames();
            return;
        }
        let function_name = interner::intern(function_name);
        let file_name = interner::intern(file_name);
        self.push_frame_impl(function_name, file_name, line);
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
        self.values = zero_values();
        self.frames.clear();
        self.truncated = false;
    }

    /// Pushes the frames and values to the memory profile builder. On the first
    /// export after a truncated walk, the countless `<truncated>` frame is
    /// appended on the root side, once: it stays in the frames for later (heap)
    /// exports.
    pub(crate) fn export_sample(&mut self) {
        if self.truncated {
            const MARKER: &str = "<truncated>";
            let id = interner::intern(MARKER);
            let file_name = FFIInternedString { index: id.index };
            self.push_frame_impl(id, file_name, 0);
            self.truncated = false;
        }
        // pyroscope_push_sample, which Pyroscope.h called, drops empty stacks.
        if self.frames.is_empty() {
            return;
        }
        super::push_sample(&self.frames, &self.values);
    }

    /// Pyroscope patch: appends one countless `<truncated>` frame where upstream
    /// appends `<N frame(s) omitted>`.
    fn incr_dropped_frames(&mut self) {
        self.truncated = true;
    }

    #[cfg(test)]
    pub(crate) fn frames(&self) -> &[FFIFrame] {
        &self.frames
    }

    #[cfg(test)]
    pub(crate) fn values(&self) -> &FFISampleValues {
        &self.values
    }

    #[cfg(test)]
    pub(crate) fn truncated(&self) -> bool {
        self.truncated
    }
}

/// dd's `traceback_t`. Its `birth_ns` is not kept: Pyroscope exports no
/// object ages.
pub struct Traceback {
    pub(crate) sample: Sample,
}

impl Traceback {
    /// dd's constructor: also collects frames from the current Python frame
    /// chain, see [`Traceback::init_sample`].
    pub(crate) fn new(
        size: usize,
        weighted_size: usize,
        max_nframe: u16,
        domain: PyMemAllocatorDomain,
    ) -> Self {
        let mut tb = Self {
            sample: Sample::new(max_nframe.into()),
        };
        if max_nframe == 0 {
            return tb;
        }
        tb.init_sample(size, weighted_size, max_nframe, domain);
        tb
    }

    /// dd's `traceback_t::init_sample`: initialize/populate this traceback with
    /// allocation data and collect frames. Assumes sample buffers are already
    /// clean (cleared when returned to the pool). Stack walking uses direct
    /// CPython struct reads to avoid allocator reentry from refcount churn
    /// while still collecting Python frames.
    ///
    /// Must be called with the GIL held, as the allocator hooks are.
    pub(crate) fn init_sample(
        &mut self,
        size: usize,
        weighted_size: usize,
        max_nframe: u16,
        domain: PyMemAllocatorDomain,
    ) {
        // Size 0 allocations are legal and we can hypothetically sample them,
        // e.g. if an allocation during sampling pushes us over the next sampling threshold,
        // but we can't sample it, so we sample the next allocation which happens to be 0
        // bytes. Defensively make sure size isn't 0.
        let adjusted_size = if size > 0 { size } else { 1 };
        let scaled_count = weighted_size as f64 / adjusted_size as f64;
        let count = scaled_count as usize;

        self.sample.push_alloc(weighted_size, count);
        // Pyroscope patch: the allocator domain is not exported by the Rust
        // profile builder.
        let _ = domain;

        // dd's push_threadinfo_to_sample is not ported: Pyroscope::Sample's
        // push_threadinfo was a no-op (no thread labels), so its
        // PyThread_get_thread_ident / PyThread_get_thread_native_id calls had
        // no effect.
        push_stacktrace_to_sample_no_refcount(&mut self.sample, max_nframe);
    }
}

/// dd's `push_stacktrace_to_sample_no_refcount`: collect frames from the
/// current thread's frame chain and push them to the sample, innermost first.
///
/// Uses the helpers of [`super::frame`] for direct internal CPython frame
/// access instead of the public `PyThreadState_GetFrame()` /
/// `PyFrame_GetBack()` / `PyFrame_GetCode()` APIs. Those public APIs return new
/// references, meaning every frame visited would require an INCREF + DECREF
/// pair. Inside an allocator hook those refcount operations can themselves
/// trigger re-entrant allocations or frees, leading to undefined behaviour.
///
/// By reading frame pointers directly (borrowed references, no refcount
/// change) we eliminate that risk and reduce per-frame overhead.
fn push_stacktrace_to_sample_no_refcount(sample: &mut Sample, max_nframe: u16) {
    // SAFETY: PyThreadState_Get, which dd calls, only loads the calling
    // thread's state (from _PyRuntime on 3.11, from libpython's thread-local
    // _Py_tss_tstate on 3.12+): no allocation, no lock, no Python object is
    // touched. The thread holds the GIL in the allocator hook, so it has an
    // attached thread state, whose thread-local it wrote when it attached.
    // (This is a normal call on the thread itself, not a signal handler, so
    // the signal sampler's TLS restrictions do not apply.) Without a thread
    // state, PyThreadState_Get fails fatally rather than return NULL; the NULL
    // check below is dd's.
    let tstate = unsafe { pyo3::ffi::PyThreadState_Get() };
    if tstate.is_null() {
        sample.push_frame("<no thread state>", "<unknown>", 0);
        return;
    }

    // SAFETY (here and in the loop): the GIL is held and tstate is this
    // thread's, so every frame reached from it is on the current thread's
    // frame chain and keeps its code object alive; see the frame module docs.
    let current_frame = unsafe { frame::get_frame_from_tstate(tstate) };
    if current_frame.is_null() {
        sample.push_frame("<no Python frames>", "<unknown>", 0);
        return;
    }

    let mut pushed_frames: u16 = 0;
    let mut walked_frames: usize = 0;
    let mut current = current_frame;
    while !current.is_null() {
        // Safety cap on raw frame-chain traversal, independent of emitted
        // frames, so allocator-hook walking always stays finite.
        walked_frames += 1;
        if walked_frames > TRACEBACK_MAX_WALKED_NFRAME {
            sample.incr_dropped_frames();
            break;
        }

        // Once we've reached the frame cap, record that deeper frames were
        // omitted and stop before doing more line-number or filename work.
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

                sample.push_frame(name, filename, line);
                pushed_frames += 1;
            }
            current = frame::get_previous_frame(current);
        }
    }
}

// Temporary C ABI for the C++ heap tracker (dd-trace-py/pyroscope/Traceback.h),
// until it is ported. A handle is a `Box<Traceback>` owned by one C++
// `traceback_t`, which calls these with the GIL held. cbindgen copies the docs
// into the header, so they stay short.

/// dd's `traceback_t` constructor; collects the current thread's frames.
/// Unsafe: needs the GIL. Free the result with `pyroscope_traceback_free`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pyroscope_traceback_new(
    size: usize,
    weighted_size: usize,
    max_nframe: u16,
    domain: PyMemAllocatorDomain,
) -> *mut Traceback {
    Box::into_raw(Box::new(Traceback::new(
        size,
        weighted_size,
        max_nframe,
        domain,
    )))
}

/// Free a traceback from `pyroscope_traceback_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pyroscope_traceback_free(tb: *mut Traceback) {
    // SAFETY: tb comes from pyroscope_traceback_new and is not used afterwards.
    drop(unsafe { Box::from_raw(tb) });
}

/// `traceback_t::init_sample`. Unsafe: needs the GIL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pyroscope_traceback_init_sample(
    tb: *mut Traceback,
    size: usize,
    weighted_size: usize,
    max_nframe: u16,
    domain: PyMemAllocatorDomain,
) {
    // SAFETY: tb is live, and only its owner (with the GIL) calls this.
    unsafe { &mut *tb }.init_sample(size, weighted_size, max_nframe, domain);
}

/// `traceback_t::sample.clear()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pyroscope_traceback_clear(tb: *mut Traceback) {
    // SAFETY: tb is live, and only its owner (with the GIL) calls this.
    unsafe { &mut *tb }.sample.clear();
}

/// `traceback_t::sample.export_sample()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pyroscope_traceback_export_sample(tb: *mut Traceback) {
    // SAFETY: tb is live, and only its owner (with the GIL) calls this.
    unsafe { &mut *tb }.sample.export_sample();
}

/// `traceback_t::sample.reset_alloc()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pyroscope_traceback_reset_alloc(tb: *mut Traceback) {
    // SAFETY: tb is live, and only its owner (with the GIL) calls this.
    unsafe { &mut *tb }.sample.reset_alloc();
}

/// `traceback_t::sample.push_heap(size, count)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pyroscope_traceback_push_heap(
    tb: *mut Traceback,
    size: usize,
    count: usize,
) {
    // SAFETY: tb is live, and only its owner (with the GIL) calls this.
    unsafe { &mut *tb }.sample.push_heap(size, count);
}
