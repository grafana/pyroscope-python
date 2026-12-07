//! CPython allocation and heap profiler: a Rust port of Datadog dd-trace-py's memalloc
//! (`ddtrace/profiling/collector/_memalloc*.cpp`), staying close to its structure:
//!
//! | module        | upstream                                                     |
//! |---------------|--------------------------------------------------------------|
//! | this file     | `_memalloc.cpp`: allocator hooks, start and stop              |
//! | [`heap`]      | `_memalloc_heap.cpp`: sampling and the live-allocation table  |
//! | `traceback`   | `_memalloc_tb.cpp`: stack collection                          |
//! | `reentrant`   | `_memalloc_reentrant.h`                                       |
//! | `sample`      | `Pyroscope::Sample` of the former dd-trace-py fork             |
//! | `rng`         | libstdc++'s `minstd_rand` and `exponential_distribution`      |
//!
//! Unlike upstream, the stack of a sampled allocation comes from the signal sampler's walker
//! (`pyroscope_python_unwind`) and resolver (`pyroscope_python_resolve`), which read through
//! kindasafe. Their rules apply: an invalid frame owner or code object, a chain longer than
//! the walker visits, or a failed resolution replaces the whole stack with one marker frame,
//! and names are decoded from any Unicode representation.
//!
//! [`start`] wraps the `PYMEM_DOMAIN_OBJ` allocator, and from CPython 3.12 optionally
//! `PYMEM_DOMAIN_MEM`. Allocations are sampled by bytes allocated with a Poisson process of
//! mean `heap_sample_size`. A sampled allocation's Python stack is read by direct struct reads,
//! exported to the [`Sink`] at once as an allocation sample, and kept as a live heap sample
//! until the memory is freed. [`export_heap`] exports the live heap samples.
//!
//! Both domains require the GIL for every call. The hooks are process-wide, though, and from
//! CPython 3.12 a subinterpreter can have its own GIL, so threads of different interpreters run
//! the hooks concurrently. Only threads of the main interpreter touch the heap tracker: while
//! other interpreters exist, the hooks of their threads, and of a thread without a thread
//! state, only delegate to the saved allocator (see [`tracking_thread`]). An interpreter with its own GIL also has its own
//! object allocator, so it never frees memory the main interpreter tracks. With that, the main
//! GIL protects all state here: [`start`], [`stop`], [`export_heap`] and [`postfork_child`]
//! must be called with it from the main interpreter. Upstream assumes a single GIL and races
//! on its tracker under own-GIL subinterpreters. Supports CPython 3.11 to 3.15, default (GIL)
//! build, 64-bit targets.

#[cfg(any(PyPy, GraalPy, Py_GIL_DISABLED, Py_LIMITED_API))]
compile_error!("memalloc requires a default GIL CPython build with the full C API");

mod heap;
mod reentrant;
mod rng;
mod sample;
mod traceback;

pub use heap::MAX_HEAP_SAMPLE_SIZE;
pub use traceback::{TRACEBACK_MAX_NFRAME, TRUNCATED_MARKER};

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU16, AtomicUsize, Ordering};
use pyo3_ffi::{PyMem_GetAllocator, PyMem_SetAllocator, PyMemAllocatorDomain, PyMemAllocatorEx};
use pyroscope_pprof::StringTable;
use pyroscope_pprof::ffi::{FFIFrame, FFISampleValues};

/// Where samples go. Called with the GIL held from inside the allocator hooks, so it must not
/// allocate through CPython's `PyMem_*` / `PyObject_*` allocators or run Python code.
pub trait Sink: Sync {
    /// Runs `f` with the table that the names of pushed frames are interned in.
    fn with_strings(&self, f: &mut dyn FnMut(&mut StringTable));
    /// Receives one sample: frames leaf first, interned in [`Sink::with_strings`]'s table.
    fn push(&self, frames: &[FFIFrame], values: &FFISampleValues);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartError {
    AlreadyStarted,
    InvalidMaxNframe,
    InvalidHeapSampleSize,
    HeapTrackerInit,
}

impl StartError {
    /// Upstream raises `ValueError` for these and `RuntimeError` otherwise.
    pub fn is_value_error(self) -> bool {
        matches!(self, Self::InvalidMaxNframe | Self::InvalidHeapSampleSize)
    }
}

impl core::fmt::Display for StartError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::AlreadyStarted => f.write_str("the memalloc module is already started"),
            Self::InvalidMaxNframe => write!(
                f,
                "the number of frames must be in range [1; {TRACEBACK_MAX_NFRAME}]"
            ),
            Self::InvalidHeapSampleSize => write!(
                f,
                "the heap sample size must be in range [0; {MAX_HEAP_SAMPLE_SIZE}]"
            ),
            Self::HeapTrackerInit => f.write_str("failed to initialize heap tracker"),
        }
    }
}

impl std::error::Error for StartError {}

/// The original allocator of a domain, saved by [`start`], in one of two slots.
struct SavedSlot(UnsafeCell<PyMemAllocatorEx>);

// SAFETY: a slot is written only by `start` with the GIL held, while no hook can read it: hooks
// of the previous cycle read the other slot (see `DomainState`).
unsafe impl Sync for SavedSlot {}

const EMPTY_ALLOCATOR: PyMemAllocatorEx = PyMemAllocatorEx {
    ctx: core::ptr::null_mut(),
    malloc: None,
    calloc: None,
    realloc: None,
    free: None,
};

/// The hooks' context for one allocator domain.
///
/// The saved (original) allocator is published atomically through a two-slot buffer. Each
/// [`start`] writes into the slot at `slot` (then flips it) and publishes a pointer to it in
/// `published`. Hooks load the pointer, so a hook from cycle N always refers to `saved[N % 2]`
/// while `start` for cycle N+1 writes `saved[(N + 1) % 2]`: disjoint memory, no data race on
/// the struct fields.
struct DomainState {
    domain: PyMemAllocatorDomain,
    /// The maximum number of frames collected in stack traces.
    max_nframe: AtomicU16,
    saved: [SavedSlot; 2],
    slot: AtomicUsize,
    published: AtomicPtr<PyMemAllocatorEx>,
    /// True while this domain's hooks are installed.
    installed: AtomicBool,
}

impl DomainState {
    const fn new(domain: PyMemAllocatorDomain) -> Self {
        Self {
            domain,
            max_nframe: AtomicU16::new(0),
            saved: [
                SavedSlot(UnsafeCell::new(EMPTY_ALLOCATOR)),
                SavedSlot(UnsafeCell::new(EMPTY_ALLOCATOR)),
            ],
            slot: AtomicUsize::new(0),
            published: AtomicPtr::new(core::ptr::null_mut()),
            installed: AtomicBool::new(false),
        }
    }

    fn ctx(&'static self) -> *mut c_void {
        core::ptr::from_ref(self).cast_mut().cast()
    }

    /// The saved allocator, or `None` before the first start. A null guard in every hook:
    /// leaking is safer than crashing through a torn pointer.
    #[inline(always)]
    fn saved(&self) -> Option<PyMemAllocatorEx> {
        let saved = self.published.load(Ordering::Acquire);
        // SAFETY: a published slot is never written again while published (see the type docs).
        (!saved.is_null()).then(|| unsafe { saved.read() })
    }

    /// Saves the current allocator of the domain and installs the hooks.
    ///
    /// # Safety
    /// The GIL must be held and the hooks must not be installed.
    unsafe fn install(&'static self, max_nframe: u16) {
        self.max_nframe.store(max_nframe, Ordering::Relaxed);
        let mut current = EMPTY_ALLOCATOR;
        // SAFETY: the caller holds the GIL.
        unsafe { PyMem_GetAllocator(self.domain, &mut current) };
        if current.ctx == self.ctx() {
            // Only our hooks use this context. They are still installed: another wrapper (such as tracemalloc) saved them
            // while we ran, our stop() replaced that wrapper, and its own stop restored our
            // hooks. Saving them as the original allocator would make every hook call itself,
            // so keep the original saved and published by the previous start. Upstream saves
            // them and recurses until the stack overflows.
            if self.saved().is_some() {
                self.installed.store(true, Ordering::Relaxed);
                return;
            }
        }
        // Write the slot that no in-flight hook from the previous cycle is reading: start() and
        // the previous stop() hold the GIL sequentially, so those hooks use the old slot.
        let slot = self.slot.load(Ordering::Relaxed);
        self.slot.store(1 - slot, Ordering::Relaxed);
        let saved = self.saved[slot].0.get();
        let mut hooks = PyMemAllocatorEx {
            ctx: self.ctx(),
            malloc: Some(memalloc_malloc),
            calloc: Some(memalloc_calloc),
            realloc: Some(memalloc_realloc),
            free: Some(memalloc_free),
        };
        // SAFETY: the caller holds the GIL; `saved` is unpublished; PyMem_SetAllocator copies
        // `hooks`.
        unsafe {
            saved.write(current);
            self.published.store(saved, Ordering::Release);
            PyMem_SetAllocator(self.domain, &mut hooks);
        }
        self.installed.store(true, Ordering::Relaxed);
    }

    /// Restores the saved allocator, if the hooks are installed.
    ///
    /// Deliberately leaves `published` pointing at the valid saved allocator. Once
    /// PyMem_SetAllocator has restored the real allocator, CPython no longer dispatches to our
    /// hooks, so a stale pointer is harmless. Nulling it would make a hook still in flight
    /// fast-exit without delegating to the underlying allocator, leaking that allocation.
    ///
    /// # Safety
    /// The GIL must be held.
    unsafe fn uninstall(&self) {
        if !self.installed.swap(false, Ordering::Relaxed) {
            return;
        }
        if let Some(mut restore) = self.saved() {
            // SAFETY: the caller holds the GIL; PyMem_SetAllocator copies `restore`.
            unsafe { PyMem_SetAllocator(self.domain, &mut restore) };
        }
    }
}

static OBJ: DomainState = DomainState::new(PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ);
#[cfg(Py_3_12)]
static MEM: DomainState = DomainState::new(PyMemAllocatorDomain::PYMEM_DOMAIN_MEM);

/// Only one profiler at a time: a global context for the whole module.
static ENABLED: AtomicBool = AtomicBool::new(false);

/// The main interpreter, saved by [`start`]. Only its threads touch the heap tracker.
#[cfg(Py_3_12)]
static MAIN_INTERPRETER: AtomicPtr<pyo3_ffi::PyInterpreterState> =
    AtomicPtr::new(core::ptr::null_mut());

#[cfg(Py_3_12)]
unsafe extern "C" {
    /// CPython's runtime state; its layout is checked by `python-offsets`.
    static _PyRuntime: u8;
}

/// Whether the calling hook may touch the heap tracker: the thread holds the main GIL.
///
/// While the main interpreter is the only one, every thread in a hook holds the main GIL. That
/// is the common case, so it costs one load: CPython links a new interpreter at the head of its
/// list before any of its code runs, and unlinks it after its threads are gone and its thread
/// state is detached, freeing only through the raw domain after that. Otherwise the thread
/// state decides. Makes no allocation and runs no Python code.
#[inline(always)]
fn tracking_thread() -> bool {
    #[cfg(Py_3_12)]
    {
        // SAFETY: `interpreters.head` of the runtime state is a pointer-sized, aligned field
        // that CPython stores under its HEAD_LOCK; a relaxed load cannot tear on 64-bit
        // targets, and a stale value is covered above.
        let head = unsafe {
            let field = core::ptr::addr_of!(_PyRuntime)
                .byte_add(pyroscope_python_offsets::RUNTIME_INTERPRETERS_HEAD)
                .cast_mut()
                .cast::<*mut pyo3_ffi::PyInterpreterState>();
            AtomicPtr::from_ptr(field).load(Ordering::Relaxed)
        };
        if head != MAIN_INTERPRETER.load(Ordering::Relaxed) {
            return in_main_interpreter();
        }
    }
    true
}

/// Whether the calling thread's thread state belongs to the main interpreter, so it holds the
/// main GIL. A thread without a thread state holds no GIL.
#[cfg(Py_3_12)]
#[cold]
#[inline(never)]
fn in_main_interpreter() -> bool {
    // SAFETY: reads the calling thread's current thread state, or null.
    let tstate = unsafe { pyo3_ffi::compat::PyThreadState_GetUnchecked() };
    // SAFETY: a live, non-null thread state of the calling thread.
    !tstate.is_null()
        && unsafe { pyo3_ffi::PyThreadState_GetInterpreter(tstate) }
            == MAIN_INTERPRETER.load(Ordering::Relaxed)
}

/// # Safety
/// `ctx` must be the context [`DomainState::install`] registered.
#[inline(always)]
unsafe fn domain<'a>(ctx: *mut c_void) -> &'a DomainState {
    // SAFETY: the caller's contract; the contexts are statics.
    unsafe { &*ctx.cast_const().cast::<DomainState>() }
}

extern "C" fn memalloc_free(ctx: *mut c_void, ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    // Abort in test builds when re-entering from the malloc hook. In production we can't
    // abort or skip untracking (skipping would leak heap tracker entries), so we proceed:
    // the frame walk makes no CPython call that could free.
    #[cfg(feature = "assert-on-reentry")]
    if reentrant::on_thread() {
        reentrant::abort_reentry("malloc -> free");
    }
    // SAFETY: CPython passes back the context the hooks were installed with.
    let state = unsafe { domain(ctx) };
    let Some(alloc) = state.saved() else {
        return;
    };
    let Some(free) = alloc.free else {
        return;
    };
    if tracking_thread() {
        heap::untrack_no_cpython(ptr);
    }
    free(alloc.ctx, ptr);
}

#[inline(always)]
fn memalloc_alloc(use_calloc: bool, ctx: *mut c_void, nelem: usize, elsize: usize) -> *mut c_void {
    // SAFETY: CPython passes back the context the hooks were installed with.
    let state = unsafe { domain(ctx) };
    let Some(alloc) = state.saved() else {
        return core::ptr::null_mut();
    };
    let ptr = if use_calloc {
        let Some(calloc) = alloc.calloc else {
            return core::ptr::null_mut();
        };
        calloc(alloc.ctx, nelem, elsize)
    } else {
        let Some(malloc) = alloc.malloc else {
            return core::ptr::null_mut();
        };
        malloc(alloc.ctx, nelem.wrapping_mul(elsize))
    };
    if !ptr.is_null() && tracking_thread() {
        // SAFETY: an allocator hook with the main GIL held, after the allocation succeeded.
        unsafe {
            heap::track_invokes_cpython(
                state.max_nframe.load(Ordering::Relaxed),
                ptr,
                nelem.wrapping_mul(elsize),
            )
        };
    }
    ptr
}

extern "C" fn memalloc_malloc(ctx: *mut c_void, size: usize) -> *mut c_void {
    memalloc_alloc(false, ctx, 1, size)
}

extern "C" fn memalloc_calloc(ctx: *mut c_void, nelem: usize, elsize: usize) -> *mut c_void {
    memalloc_alloc(true, ctx, nelem, elsize)
}

extern "C" fn memalloc_realloc(ctx: *mut c_void, ptr: *mut c_void, new_size: usize) -> *mut c_void {
    // SAFETY: CPython passes back the context the hooks were installed with.
    let state = unsafe { domain(ctx) };
    let Some(alloc) = state.saved() else {
        return core::ptr::null_mut();
    };
    let Some(realloc) = alloc.realloc else {
        return core::ptr::null_mut();
    };
    let ptr2 = realloc(alloc.ctx, ptr, new_size);
    if !tracking_thread() {
        return ptr2;
    }
    if !ptr2.is_null() {
        heap::untrack_no_cpython(ptr);
        // SAFETY: an allocator hook with the main GIL held, after the allocation succeeded.
        unsafe {
            heap::track_invokes_cpython(state.max_nframe.load(Ordering::Relaxed), ptr2, new_size)
        };
    } else if new_size == 0 && !ptr.is_null() {
        // realloc(ptr, 0) is implementation-defined: some allocators (including glibc) free
        // ptr and return NULL. Then ptr is gone and must be untracked so the table doesn't keep
        // a stale entry forever. When new_size > 0 and the result is NULL the allocation
        // failed: ptr is still valid and must stay tracked.
        heap::untrack_no_cpython(ptr);
    }
    ptr2
}

/// Starts the profiler: creates the heap tracker and installs the allocator hooks.
///
/// `enable_mem_domain` also hooks `PYMEM_DOMAIN_MEM` on CPython 3.12+ and is ignored before.
///
/// # Safety
/// The GIL must be held. kindasafe recovery must have been initialized successfully, and its
/// `SIGSEGV`/`SIGBUS` handlers must stay installed and those signals unblocked on every thread
/// that allocates while the profiler runs: a sampled allocation walks and resolves its stack
/// through kindasafe, and a failed read can crash the process if these do not hold.
pub unsafe fn start(
    max_nframe: u16,
    heap_sample_size: u64,
    enable_mem_domain: bool,
    sink: &'static dyn Sink,
) -> Result<(), StartError> {
    if ENABLED.load(Ordering::Relaxed) {
        return Err(StartError::AlreadyStarted);
    }
    if !(1..=TRACEBACK_MAX_NFRAME).contains(&max_nframe) {
        return Err(StartError::InvalidMaxNframe);
    }
    let Ok(heap_sample_size) = u32::try_from(heap_sample_size) else {
        return Err(StartError::InvalidHeapSampleSize);
    };
    if !heap::tracker_init(heap_sample_size, sink) {
        return Err(StartError::HeapTrackerInit);
    }

    // SAFETY: the caller holds the GIL; the hooks are not installed while ENABLED is false.
    unsafe {
        #[cfg(Py_3_12)]
        MAIN_INTERPRETER.store(pyo3_ffi::PyInterpreterState_Main(), Ordering::Relaxed);
        OBJ.install(max_nframe);
        #[cfg(Py_3_12)]
        if enable_mem_domain {
            MEM.install(max_nframe);
        }
    }
    #[cfg(not(Py_3_12))]
    let _ = enable_mem_domain;

    ENABLED.store(true, Ordering::Relaxed);
    Ok(())
}

/// Stops the profiler: restores the original allocators and drops the heap tracker. A no-op
/// when not started.
///
/// Assumes no concurrent [`export_heap`]; the caller serializes them.
///
/// # Safety
/// The GIL must be held.
pub unsafe fn stop() {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    // First, uninstall our wrappers.
    // SAFETY: the caller holds the GIL.
    unsafe {
        OBJ.uninstall();
        #[cfg(Py_3_12)]
        MEM.uninstall();
    }
    heap::tracker_deinit();
    ENABLED.store(false, Ordering::Relaxed);
}

/// Exports every live heap sample to the sink. A no-op when not started.
///
/// # Safety
/// The GIL must be held.
pub unsafe fn export_heap() {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    heap::export_heap_no_cpython();
}

/// Clears the heap tracker in a forked child, before any Python code runs. The hooks stay
/// installed; call [`stop`] to remove them.
///
/// # Safety
/// The GIL must be held (as in `os.register_at_fork(after_in_child=...)`).
pub unsafe fn postfork_child() {
    heap::postfork_child();
}
