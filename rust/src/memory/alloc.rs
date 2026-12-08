//! The allocator hooks of the memory profiler, and its start and stop.
//!
//! Port of dd's `_memalloc.cpp` (with `_pymacro.h`, whose `_PY312_AND_LATER`
//! is pyo3's `Py_3_12` cfg here). [`memalloc_start`] wraps the allocator of
//! the `PYMEM_DOMAIN_OBJ` domain (`PyObject_Malloc` & co.) and, from Python
//! 3.12 and if enabled, of the `PYMEM_DOMAIN_MEM` domain (`PyMem_Malloc` &
//! co.) with the hooks below. They call the original allocator and report each
//! allocation to the heap tracker ([`heap::memalloc_heap_track_invokes_cpython`])
//! and each free to it ([`heap::memalloc_heap_untrack_no_cpython`]).
//!
//! # The GIL
//!
//! The OBJ and MEM allocators are only called with the GIL held, so the hooks
//! never run concurrently with each other or with start/stop, and dd protects
//! the state they share (the contexts, `memalloc_enabled`, the heap tracker)
//! with the GIL alone: [`GilCell`] here. (`PYMEM_DOMAIN_RAW` may be called
//! without the GIL and is not hooked.) The one exception is the saved
//! allocator, which dd publishes with an atomic pointer into a two-slot buffer
//! ([`SavedAllocator`]). Free-threaded CPython is unsupported: the build
//! rejects `Py_GIL_DISABLED`.
//!
//! # The MEM domain
//!
//! MEM-domain hooks make allocations visible that the OBJ hook does not see:
//! list `ob_item` arrays, `bytearray` buffers from Python 3.13 (which moved
//! them from `PyObject_Malloc` to `PyMem_Malloc`), and other C-level buffers.
//! dd (PR #17886) only installs them on Python 3.12 and later: earlier
//! versions run the GC inline during allocation, which can use-after-free
//! through the MEM realloc path (dd's PROF-11496, PR #14550). The OBJ hook
//! works around this by disabling the GC while it collects a traceback (see
//! [`heap::memalloc_heap_track_invokes_cpython`]); dd left extending that to
//! the MEM domain to a follow-up. On Python 3.11, `enable_mem_domain` has no
//! effect.
//!
//! dd keeps separate copies of the hook functions for the MEM domain
//! (`memalloc_*_mem`), reading a separate saved-allocator buffer and atomic,
//! "so each function can be reverted independently of the other". Here both
//! domains share the hook functions, and each hook finds its domain's context
//! and saved allocator through `ctx` ([`MemallocContext`]): the state of the
//! two domains stays as separate as in dd.

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};

use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::ffi::{PyMem_GetAllocator, PyMem_SetAllocator, PyMemAllocatorDomain, PyMemAllocatorEx};
use pyo3::prelude::*;

use super::gil_cell::GilCell;
use super::heap::{self, MAX_HEAP_SAMPLE_SIZE};
use super::reentrant;
use super::traceback::TRACEBACK_MAX_NFRAME;

/// dd's `memalloc_context_t`, which the hooks receive as `ctx`, together with
/// the saved allocator of its domain (dd's `g_saved_alloc_*` globals for the
/// OBJ domain, `g_saved_alloc_mem_*` for the MEM domain).
struct MemallocContext {
    /// The domain we are tracking. dd assigns it in `memalloc_start`; it never
    /// changes, so it is set here.
    domain: PyMemAllocatorDomain,
    /// The maximum number of frames collected in stack traces. Set by
    /// [`memalloc_start`].
    max_nframe: GilCell<u16>,
    /// The allocator the hooks forward to.
    saved_alloc: SavedAllocator,
}

/// We only support being started once, so we use a global context for the
/// whole module. If we ever want to be started multiple times, we'd need a
/// more object-oriented approach and allocate a context per object.
/// (dd's `global_memalloc_ctx`.)
static GLOBAL_MEMALLOC_CTX: MemallocContext =
    MemallocContext::new(PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ);

/// dd's `global_memalloc_ctx_mem`: the context of the MEM-domain hooks.
#[cfg(Py_3_12)]
static GLOBAL_MEMALLOC_CTX_MEM: MemallocContext =
    MemallocContext::new(PyMemAllocatorDomain::PYMEM_DOMAIN_MEM);

/// dd's `memalloc_enabled`: between a successful [`memalloc_start`] and the
/// next [`memalloc_stop`].
static MEMALLOC_ENABLED: GilCell<bool> = GilCell::new(false);

/// dd's `memalloc_mem_installed`: true only while MEM-domain hooks are
/// installed (between start() with the caller's mem_domain_enabled=true and
/// the next stop()).
#[cfg(Py_3_12)]
static MEMALLOC_MEM_INSTALLED: GilCell<bool> = GilCell::new(false);

// Pyroscope patch: dd's memalloc_fork_handler_once_flag is not needed: the
// heap tracker's fork handler (heap::memalloc_heap_postfork_child) is called
// from the os.register_at_fork handler that lib.rs registers.

impl MemallocContext {
    const fn new(domain: PyMemAllocatorDomain) -> Self {
        Self {
            domain,
            max_nframe: GilCell::new(0),
            saved_alloc: SavedAllocator::new(),
        }
    }

    /// The `ctx` the hooks of this context are installed with.
    fn as_ctx(&'static self) -> *mut c_void {
        ptr::from_ref(self).cast_mut().cast()
    }

    /// The context of a hook call.
    ///
    /// # Safety
    ///
    /// `ctx` comes from [`MemallocContext::as_ctx`]: it is the `ctx` that
    /// [`MemallocContext::install`] installed the hooks with.
    unsafe fn from_ctx(ctx: *mut c_void) -> &'static Self {
        // SAFETY: see above; the contexts are statics.
        unsafe { &*ctx.cast::<Self>().cast_const() }
    }

    /// Track an allocation of `size` bytes at `ptr`, which the saved allocator
    /// just returned, in the heap tracker.
    ///
    /// # Safety
    ///
    /// The calling thread holds the GIL, as an OBJ or MEM allocator hook does.
    unsafe fn track(&self, ptr: *mut c_void, size: usize) {
        // SAFETY: the GIL is held; the closure only copies the value.
        let max_nframe = unsafe { self.max_nframe.with(|max_nframe| *max_nframe) };
        // SAFETY: the GIL is held, and no GIL-protected state is borrowed.
        unsafe { heap::memalloc_heap_track_invokes_cpython(max_nframe, ptr, size, self.domain) };
    }

    /// The hooks of this context's domain.
    fn hooks(&'static self) -> PyMemAllocatorEx {
        PyMemAllocatorEx {
            ctx: self.as_ctx(),
            malloc: Some(memalloc_malloc),
            calloc: Some(memalloc_calloc),
            realloc: Some(memalloc_realloc),
            free: Some(memalloc_free),
        }
    }

    /// Install the hooks on this context's domain, after saving the domain's
    /// current allocator for them (dd's per-domain block in `memalloc_start`).
    ///
    /// # Safety
    ///
    /// The calling thread holds the GIL. Called by [`memalloc_start`] only,
    /// while the hooks are not installed.
    unsafe fn install(&'static self) {
        let mut alloc = self.hooks();

        // SAFETY: the GIL is held; called by memalloc_start only.
        unsafe { self.saved_alloc.save(self.domain) };
        // SAFETY: `alloc` is a complete allocator; CPython copies it. The hooks
        // forward to the allocator saved above.
        unsafe { PyMem_SetAllocator(self.domain, &mut alloc) };
    }

    /// Put the saved allocator back on this context's domain (dd's
    /// per-domain block in `memalloc_stop`).
    ///
    /// # Safety
    ///
    /// The calling thread holds the GIL. Called by [`memalloc_stop`] only,
    /// while the hooks are installed.
    unsafe fn uninstall(&self) {
        // Load atomically so we see the fully-written slot published by
        // start().
        if let Some(mut restore) = self.saved_alloc.load() {
            // SAFETY: `restore` is the allocator the domain had before start().
            unsafe { PyMem_SetAllocator(self.domain, &mut restore) };
        }
    }
}

/// Two-slot buffer for atomically publishing the saved (original) allocator,
/// one per hooked domain (dd's `g_saved_alloc_buf`, `g_saved_alloc_slot` and
/// `g_saved_alloc_pub`, and their `_mem` copies).
///
/// Each start() cycle writes into the slot at index `slot` (then flips the
/// index) and then atomically publishes the pointer via `published`. Hooks
/// load the pointer atomically, so a hook from cycle N always refers to
/// `buf[N%2]` while start() for cycle N+1 writes to `buf[(N+1)%2]`. These are
/// disjoint memory locations, so no data race exists on the struct fields
/// themselves.
///
/// The MEM domain has its own buffer and atomic pair, so that each domain's
/// lifecycle is fully isolated from the other's.
struct SavedAllocator {
    /// dd's `g_saved_alloc_buf`.
    buf: [UnsafeCell<PyMemAllocatorEx>; 2],
    /// dd's `g_saved_alloc_slot`: the slot the next start() writes.
    slot: GilCell<usize>,
    /// dd's `g_saved_alloc_pub`: the slot the hooks read; null until the
    /// first start(). stop() leaves it set (see `memalloc_stop`).
    published: AtomicPtr<PyMemAllocatorEx>,
}

/// An empty allocator, until `PyMem_GetAllocator` fills one in.
const NO_ALLOCATOR: PyMemAllocatorEx = PyMemAllocatorEx {
    ctx: ptr::null_mut(),
    malloc: None,
    calloc: None,
    realloc: None,
    free: None,
};

// SAFETY: `buf` is only written by `save`, with the GIL held, into the slot
// that is not published, and then published with a release store; it is only
// read through `published`, after an acquire load (see the type docs).
unsafe impl Sync for SavedAllocator {}

impl SavedAllocator {
    const fn new() -> Self {
        Self {
            buf: [UnsafeCell::new(NO_ALLOCATOR), UnsafeCell::new(NO_ALLOCATOR)],
            slot: GilCell::new(0),
            published: AtomicPtr::new(ptr::null_mut()),
        }
    }

    /// Write the saved (original) allocator of `domain` into whichever slot is
    /// NOT currently being read by hooks from the previous cycle, then publish
    /// the pointer atomically. Because start() and the previous stop() hold
    /// the GIL sequentially, all in-flight hooks from the prior cycle are
    /// already using the *old* slot; writing to the new slot is therefore
    /// data-race-free.
    ///
    /// # Safety
    ///
    /// The calling thread holds the GIL, and this is the only writer: called
    /// once per start(), before the hooks are installed.
    unsafe fn save(&self, domain: PyMemAllocatorDomain) {
        // SAFETY: the GIL is held; the closure only flips the index.
        let slot = unsafe {
            self.slot.with(|slot| {
                let current = *slot;
                *slot = 1 - current;
                current
            })
        };
        let saved = self.buf[slot].get();
        // SAFETY: `saved` is valid for writes and not published, so no hook
        // reads it (see above).
        unsafe { PyMem_GetAllocator(domain, saved) };
        self.published.store(saved, Ordering::Release);
    }

    /// A copy of the published allocator, or `None` before the first start().
    fn load(&self) -> Option<PyMemAllocatorEx> {
        let saved = self.published.load(Ordering::Acquire);
        // SAFETY: a published slot is not written again until a later start()
        // has flipped to the other slot and back, and the acquire load makes
        // the write before its publication visible.
        (!saved.is_null()).then(|| unsafe { saved.read() })
    }
}

/// dd's `memalloc_free` (and `memalloc_free_mem`).
extern "C" fn memalloc_free(ctx: *mut c_void, ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }

    // Abort in test builds if we're re-entering from the malloc hook.
    // In production we can't abort or skip untrack (skipping would leak heap
    // tracker entries), so we just let it proceed — direct struct access
    // frame walking avoids calling CPython APIs that could free and is thus
    // safe.
    if cfg!(memalloc_assert_on_reentry) && reentrant::memalloc_on_thread() {
        reentrant::abort_free_reentry();
    }

    // SAFETY: CPython calls the hook with the ctx it was installed with.
    let memalloc_ctx = unsafe { MemallocContext::from_ctx(ctx) };
    // Load atomically so we see a consistent slot written by start() even if
    // a concurrent restart is in progress. A NULL guard matches alloc and
    // realloc: leaking is safer than crashing through a torn pointer.
    let Some(alloc) = memalloc_ctx.saved_alloc.load() else {
        return;
    };
    let Some(free) = alloc.free else {
        return;
    };
    // SAFETY: the OBJ and MEM allocators are called with the GIL held.
    unsafe { heap::memalloc_heap_untrack_no_cpython(ptr) };
    free(alloc.ctx, ptr);
}

/// dd's `memalloc_alloc` (and `memalloc_alloc_mem`): the malloc and calloc
/// hooks.
fn memalloc_alloc(use_calloc: bool, ctx: *mut c_void, nelem: usize, elsize: usize) -> *mut c_void {
    // SAFETY: CPython calls the hooks with the ctx they were installed with.
    let memalloc_ctx = unsafe { MemallocContext::from_ctx(ctx) };

    // Load the saved allocator atomically. `published` points into a two-slot
    // buffer; start() always writes to the slot that no in-flight hook from
    // the previous cycle is reading, so the struct copy below is
    // data-race-free. A NULL guard matches realloc and free.
    let Some(alloc) = memalloc_ctx.saved_alloc.load() else {
        return ptr::null_mut();
    };

    // size_t arithmetic, as in dd: calloc fails rather than return a block
    // whose size overflows, so a tracked size never wraps.
    let size = nelem.wrapping_mul(elsize);
    let ptr = if use_calloc {
        let Some(calloc) = alloc.calloc else {
            return ptr::null_mut();
        };
        calloc(alloc.ctx, nelem, elsize)
    } else {
        let Some(malloc) = alloc.malloc else {
            return ptr::null_mut();
        };
        malloc(alloc.ctx, size)
    };

    if !ptr.is_null() {
        // SAFETY: the OBJ and MEM allocators are called with the GIL held.
        unsafe { memalloc_ctx.track(ptr, size) };
    }

    ptr
}

/// dd's `memalloc_malloc` (and `memalloc_malloc_mem`).
extern "C" fn memalloc_malloc(ctx: *mut c_void, size: usize) -> *mut c_void {
    memalloc_alloc(false, ctx, 1, size)
}

/// dd's `memalloc_calloc` (and `memalloc_calloc_mem`).
extern "C" fn memalloc_calloc(ctx: *mut c_void, nelem: usize, elsize: usize) -> *mut c_void {
    memalloc_alloc(true, ctx, nelem, elsize)
}

/// dd's `memalloc_realloc` (and `memalloc_realloc_mem`).
extern "C" fn memalloc_realloc(ctx: *mut c_void, ptr: *mut c_void, new_size: usize) -> *mut c_void {
    // SAFETY: CPython calls the hook with the ctx it was installed with.
    let memalloc_ctx = unsafe { MemallocContext::from_ctx(ctx) };
    // Load atomically — same two-slot scheme as memalloc_alloc.
    let Some(alloc) = memalloc_ctx.saved_alloc.load() else {
        return ptr::null_mut();
    };
    let Some(realloc) = alloc.realloc else {
        return ptr::null_mut();
    };
    let ptr2 = realloc(alloc.ctx, ptr, new_size);
    // The GIL is held here since we're using PYMEM_DOMAIN_OBJ (or
    // PYMEM_DOMAIN_MEM).
    // TODO(dsn): With Python free-threading, allocators must be thread-safe
    // even for non-RAW domains. We may need to add synchronization here in the
    // future to avoid races between realloc and untrack. (Free-threaded
    // CPython is unsupported here.)
    //
    // SAFETY (both branches): the GIL is held.
    if !ptr2.is_null() {
        unsafe {
            heap::memalloc_heap_untrack_no_cpython(ptr);
            memalloc_ctx.track(ptr2, new_size);
        }
    } else if new_size == 0 && !ptr.is_null() {
        // realloc(ptr, 0) is implementation-defined: some allocators
        // (including glibc) free ptr and return NULL. In that case ptr is gone
        // and must be untracked so allocs_m doesn't keep a dangling/stale
        // entry forever. When new_size > 0 and ptr2 == NULL the allocation
        // failed; ptr is still valid and must stay tracked, so we only act on
        // new_size == 0.
        unsafe { heap::memalloc_heap_untrack_no_cpython(ptr) };
    }

    ptr2
}

/// dd's `memalloc_start`: create the heap tracker and install the allocator
/// hooks.
///
/// Pyroscope's C ABI version of it returned 0, or -1 with a Python exception
/// set, instead of being a Python extension-module callback; this returns the
/// exception. Fails if the profiler is already started or an argument is out
/// of range, and then changes nothing.
pub(crate) fn memalloc_start(
    _py: Python<'_>,
    max_nframe: u16,
    heap_sample_size: u64,
    enable_mem_domain: bool,
) -> PyResult<()> {
    // The GIL is held (the token) for every GilCell section and CPython call
    // below; the sections only read or write plain values.

    // SAFETY: see above.
    if unsafe { MEMALLOC_ENABLED.with(|enabled| *enabled) } {
        return Err(PyRuntimeError::new_err(
            "the memalloc module is already started",
        ));
    }

    // Pyroscope patch: the Rust profile builder owns profiler initialization,
    // so Datadog's ddup state is not started here (dd: ddup_start()).

    // dd registers the heap tracker's fork handler here, with pthread_atfork,
    // to clear the heap tracker state before running any Python code in the
    // child (otherwise it can lead to undefined behaviors and/or crashes,
    // ref: incident-48649), once per process. Pyroscope patch: lib.rs calls
    // it from an os.register_at_fork handler, so it follows Python's fork
    // lifecycle and is not invoked twice.

    // Pyroscope patch: dd seeds libc's rand() from the
    // _DD_MEMALLOC_DEBUG_RNG_SEED environment variable here, for its older
    // sampler. The heap tracker draws from its own engine (see
    // super::random), so the seed would only change the process-wide libc
    // generator, which the profiler does not use; not ported.

    if !(1..=TRACEBACK_MAX_NFRAME).contains(&max_nframe) {
        return Err(PyValueError::new_err(format!(
            "the number of frames must be in range [1; {TRACEBACK_MAX_NFRAME}]"
        )));
    }

    // SAFETY: see above.
    unsafe {
        GLOBAL_MEMALLOC_CTX
            .max_nframe
            .with(|ctx_max_nframe| *ctx_max_nframe = max_nframe);
    }

    if heap_sample_size > u64::from(MAX_HEAP_SAMPLE_SIZE) {
        return Err(PyValueError::new_err(format!(
            "the heap sample size must be in range [0; {MAX_HEAP_SAMPLE_SIZE}]"
        )));
    }

    // SAFETY: the GIL is held.
    if !unsafe { heap::memalloc_heap_tracker_init_no_cpython(heap_sample_size as u32) } {
        return Err(PyRuntimeError::new_err("failed to initialize heap tracker"));
    }

    // SAFETY: the GIL is held, and the hooks are not installed (not enabled).
    unsafe { GLOBAL_MEMALLOC_CTX.install() };

    #[cfg(Py_3_12)]
    if enable_mem_domain {
        // SAFETY: as for the OBJ domain above.
        unsafe {
            GLOBAL_MEMALLOC_CTX_MEM
                .max_nframe
                .with(|ctx_max_nframe| *ctx_max_nframe = max_nframe);
            GLOBAL_MEMALLOC_CTX_MEM.install();
            MEMALLOC_MEM_INSTALLED.with(|installed| *installed = true);
        }
    }
    // MEM-domain hooks are only installed on Python 3.12+ (see the module
    // docs).
    #[cfg(not(Py_3_12))]
    let _ = enable_mem_domain;

    // SAFETY: see above.
    unsafe { MEMALLOC_ENABLED.with(|enabled| *enabled = true) };

    Ok(())
}

/// dd's `memalloc_stop`: uninstall the allocator hooks and delete the heap
/// tracker.
///
/// Pyroscope patch: idempotent (dd raises when it is not started).
pub(crate) fn memalloc_stop(_py: Python<'_>) {
    // The GIL is held (the token) for every GilCell section and CPython call
    // below; the sections only read or write plain values.

    // SAFETY: see above.
    if !unsafe { MEMALLOC_ENABLED.with(|enabled| *enabled) } {
        return;
    }

    // First, uninstall our wrappers. There may still be calls to our wrapper
    // in progress, if they happened to release the GIL.
    // NB: We're assuming here that this is not called concurrently with
    // iter_events or memalloc_heap. The higher-level collector deals with
    // this.
    //
    // SAFETY: the GIL is held, and the hooks are installed (enabled).
    unsafe { GLOBAL_MEMALLOC_CTX.uninstall() };

    #[cfg(Py_3_12)]
    // SAFETY: see above.
    if unsafe { MEMALLOC_MEM_INSTALLED.with(|installed| *installed) } {
        // SAFETY: the GIL is held, and the MEM hooks are installed.
        unsafe { GLOBAL_MEMALLOC_CTX_MEM.uninstall() };
        // Pyroscope patch: deliberately leave the MEM domain's published
        // allocator pointing at the valid saved allocator (mirroring the OBJ
        // path above, which never nulls it). Once PyMem_SetAllocator has
        // restored the real MEM allocator, CPython no longer dispatches frees
        // to our hook, so a stale pointer is harmless. Nulling it here would
        // make an in-flight memalloc_free load NULL and fast-exit without
        // delegating to the underlying free, leaking that allocation.
        // SAFETY: see above.
        unsafe { MEMALLOC_MEM_INSTALLED.with(|installed| *installed = false) };
    }

    // SAFETY: the GIL is held.
    unsafe { heap::memalloc_heap_tracker_deinit_no_cpython() };

    // SAFETY: see above.
    unsafe { MEMALLOC_ENABLED.with(|enabled| *enabled = false) };
}

/// dd's `memalloc_heap_py`: export the live heap samples to the memory
/// profile.
///
/// Pyroscope patch: a no-op when not started (dd raises).
pub(crate) fn memalloc_heap_py(_py: Python<'_>) {
    // SAFETY: the GIL is held (the token); the closure only copies the value.
    if !unsafe { MEMALLOC_ENABLED.with(|enabled| *enabled) } {
        return;
    }

    // SAFETY: the GIL is held.
    unsafe { heap::memalloc_heap_no_cpython() };
}

#[cfg(all(test, not(miri)))]
mod tests {
    use std::ffi::{CStr, c_void};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use pyo3::ffi;
    use pyo3::types::{PyModule, PyTuple};

    use super::super::cpython_tests::{Frame, Sample, lock, take_samples, truncated};
    use super::*;

    const OBJ: PyMemAllocatorDomain = PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ;
    const MEM: PyMemAllocatorDomain = PyMemAllocatorDomain::PYMEM_DOMAIN_MEM;

    /// A domain's allocator, comparable.
    type Allocator = [usize; 5];

    fn comparable(alloc: PyMemAllocatorEx) -> Allocator {
        [
            alloc.ctx as usize,
            alloc.malloc.map_or(0, |f| f as usize),
            alloc.calloc.map_or(0, |f| f as usize),
            alloc.realloc.map_or(0, |f| f as usize),
            alloc.free.map_or(0, |f| f as usize),
        ]
    }

    /// The current allocators of the OBJ and MEM domains.
    fn allocators() -> (Allocator, Allocator) {
        let get = |domain| {
            let mut alloc = NO_ALLOCATOR;
            // SAFETY: the callers hold the GIL.
            unsafe { PyMem_GetAllocator(domain, &mut alloc) };
            comparable(alloc)
        };
        (get(OBJ), get(MEM))
    }

    /// The hooks, as installed on the domain of `memalloc_ctx`.
    fn hooks(memalloc_ctx: &'static MemallocContext) -> Allocator {
        comparable(memalloc_ctx.hooks())
    }

    fn assert_error<E: pyo3::PyTypeInfo>(py: Python<'_>, result: PyResult<()>, message: &str) {
        let err = result.expect_err(message);
        assert!(err.is_instance_of::<E>(py), "{err}");
        assert_eq!(err.value(py).to_string(), message);
    }

    /// The Python call sites of the tests, one C call each.
    const FILENAME: &str = "memalloc_hooks.py";
    const SOURCE: &CStr = c"def obj_malloc_site(size):
    obj_malloc(size)
def obj_calloc_site(nelem, elsize):
    obj_calloc(nelem, elsize)
def obj_realloc_site(size):
    obj_realloc(size)
def obj_free_site():
    obj_free()
def mem_malloc_site(size):
    mem_malloc(size)
def mem_free_site():
    mem_free()
def nested_site(size):
    obj_malloc_site(size)
def track_site(size):
    track(size)
";

    fn site(name: &str, line: i64) -> Frame {
        (name.to_owned(), FILENAME.to_owned(), line)
    }

    /// The block each domain's call sites work on.
    static OBJ_PTR: AtomicUsize = AtomicUsize::new(0);
    static MEM_PTR: AtomicUsize = AtomicUsize::new(0);

    // The C calls of the call sites. They return nothing: a returned int would
    // be another allocation at the same stack. (SAFETY, all of them: the GIL
    // is held.)
    #[pyfunction]
    fn obj_malloc(size: usize) {
        OBJ_PTR.store(
            unsafe { ffi::PyObject_Malloc(size) } as usize,
            Ordering::Relaxed,
        );
    }

    #[pyfunction]
    fn obj_calloc(nelem: usize, elsize: usize) {
        let ptr = unsafe { ffi::PyObject_Calloc(nelem, elsize) };
        OBJ_PTR.store(ptr as usize, Ordering::Relaxed);
    }

    #[pyfunction]
    fn obj_realloc(size: usize) {
        let ptr = OBJ_PTR.load(Ordering::Relaxed) as *mut c_void;
        let ptr2 = unsafe { ffi::PyObject_Realloc(ptr, size) };
        // A failed realloc keeps the block, except realloc(ptr, 0), which
        // (with FAILING) freed it.
        if !ptr2.is_null() || size == 0 {
            OBJ_PTR.store(ptr2 as usize, Ordering::Relaxed);
        }
    }

    #[pyfunction]
    fn obj_free() {
        let ptr = OBJ_PTR.swap(0, Ordering::Relaxed);
        unsafe { ffi::PyObject_Free(ptr as *mut c_void) };
    }

    #[pyfunction]
    fn mem_malloc(size: usize) {
        MEM_PTR.store(
            unsafe { ffi::PyMem_Malloc(size) } as usize,
            Ordering::Relaxed,
        );
    }

    #[pyfunction]
    fn mem_free() {
        let ptr = MEM_PTR.swap(0, Ordering::Relaxed);
        unsafe { ffi::PyMem_Free(ptr as *mut c_void) };
    }

    /// What a hook reports for an allocation of `size` bytes at a made-up
    /// address, without an allocation.
    #[pyfunction]
    fn track(size: usize) {
        unsafe { heap::memalloc_heap_track_invokes_cpython(128, ptr::dangling_mut(), size, OBJ) };
    }

    /// The module of the call sites. Created before the profiler starts: the
    /// functions it defines are allocated at module-level frames of the file.
    fn hooks_module(py: Python<'_>) -> Bound<'_, PyModule> {
        let module =
            PyModule::from_code(py, SOURCE, c"memalloc_hooks.py", c"memalloc_hooks").unwrap();
        for function in [
            wrap_pyfunction!(obj_malloc, &module),
            wrap_pyfunction!(obj_calloc, &module),
            wrap_pyfunction!(obj_realloc, &module),
            wrap_pyfunction!(obj_free, &module),
            wrap_pyfunction!(mem_malloc, &module),
            wrap_pyfunction!(mem_free, &module),
            wrap_pyfunction!(track, &module),
        ] {
            module.add_function(function.unwrap()).unwrap();
        }
        module
    }

    fn call(module: &Bound<'_, PyModule>, entry: &str, args: &[usize]) {
        let args = PyTuple::new(module.py(), args).unwrap();
        module.getattr(entry).unwrap().call1(args).unwrap();
    }

    /// The samples of the call sites: those whose leaf frame is in the test
    /// module. Everything else the test allocates has no Python frames (a
    /// `<no Python frames>` sample before 3.15, nothing from 3.15), and other
    /// test threads allocate in other code.
    fn site_samples() -> Vec<Sample> {
        take_samples()
            .into_iter()
            .filter(|(stack, _)| stack.last().is_some_and(|(_, file, _)| file == FILENAME))
            .collect()
    }

    /// CPython's OBJ allocator, which the hook test puts under the hooks
    /// behind `fake_*`.
    static REAL_OBJ: SavedAllocator = SavedAllocator::new();
    /// A block whose realloc fails; like glibc's, a realloc of it to 0 bytes
    /// frees it and returns NULL.
    static FAILING: AtomicUsize = AtomicUsize::new(0);

    fn real_obj() -> PyMemAllocatorEx {
        REAL_OBJ.load().unwrap()
    }

    extern "C" fn fake_malloc(_ctx: *mut c_void, size: usize) -> *mut c_void {
        let real = real_obj();
        real.malloc.unwrap()(real.ctx, size)
    }

    extern "C" fn fake_calloc(_ctx: *mut c_void, nelem: usize, elsize: usize) -> *mut c_void {
        let real = real_obj();
        real.calloc.unwrap()(real.ctx, nelem, elsize)
    }

    extern "C" fn fake_realloc(_ctx: *mut c_void, ptr: *mut c_void, size: usize) -> *mut c_void {
        let real = real_obj();
        if !ptr.is_null() && ptr as usize == FAILING.load(Ordering::Relaxed) {
            // Clear FAILING before the block is freed, so that no other
            // thread's block at the same address can match.
            if size == 0 && FAILING.swap(0, Ordering::Relaxed) == ptr as usize {
                real.free.unwrap()(real.ctx, ptr);
            }
            return ptr::null_mut();
        }
        real.realloc.unwrap()(real.ctx, ptr, size)
    }

    extern "C" fn fake_free(_ctx: *mut c_void, ptr: *mut c_void) {
        let real = real_obj();
        real.free.unwrap()(real.ctx, ptr);
    }

    /// Stops the profiler on drop, also when a test fails, and puts CPython's
    /// OBJ allocator back if `fake_*` replaced it.
    struct Cleanup {
        fake_obj: bool,
    }

    impl Cleanup {
        fn new() -> Self {
            Self { fake_obj: false }
        }

        /// Puts `fake_*` on the OBJ domain, so the hooks save and forward to
        /// it.
        fn with_fake_obj_allocator(_py: Python<'_>) -> Self {
            let mut fake = PyMemAllocatorEx {
                ctx: ptr::null_mut(),
                malloc: Some(fake_malloc),
                calloc: Some(fake_calloc),
                realloc: Some(fake_realloc),
                free: Some(fake_free),
            };
            // SAFETY: the GIL is held. fake_* forward everything else to the
            // allocator saved first.
            unsafe {
                REAL_OBJ.save(OBJ);
                PyMem_SetAllocator(OBJ, &mut fake);
            }
            Self { fake_obj: true }
        }
    }

    impl Drop for Cleanup {
        fn drop(&mut self) {
            Python::attach(|py| {
                memalloc_stop(py);
                if self.fake_obj {
                    FAILING.store(0, Ordering::Relaxed);
                    let mut real = real_obj();
                    // SAFETY: the GIL is held; the hooks are not installed.
                    unsafe { PyMem_SetAllocator(OBJ, &mut real) };
                }
            });
        }
    }

    /// dd's argument checks, the state a failed start leaves (nothing
    /// installed, no heap tracker) and what start and stop install.
    #[test]
    fn start_checks_its_arguments_and_installs_the_hooks_once() {
        let _guard = lock();
        Python::attach(|py| {
            let module = hooks_module(py);
            let _cleanup = Cleanup::new();
            let original = allocators();
            let frames = "the number of frames must be in range [1; 600]";
            assert_error::<PyValueError>(py, memalloc_start(py, 0, 0, true), frames);
            assert_error::<PyValueError>(py, memalloc_start(py, 601, 0, true), frames);
            assert_error::<PyValueError>(
                py,
                memalloc_start(py, 600, u64::from(u32::MAX) + 1, true),
                "the heap sample size must be in range [0; 4294967295]",
            );
            assert_eq!(allocators(), original);

            // SAFETY (heap calls): the GIL is held. No tracker was left behind.
            assert!(unsafe { heap::memalloc_heap_tracker_init_no_cpython(0) });
            // Heap samples are only exported while started, even if a tracker
            // exists (start never leaves one).
            call(&module, "track_site", &[100]);
            let track_site = vec![site("track_site", 16)];
            assert_eq!(site_samples(), [(track_site.clone(), vec![1, 100, 0, 0])]);
            memalloc_heap_py(py);
            assert_eq!(site_samples(), []);
            unsafe { heap::memalloc_heap_no_cpython() };
            assert_eq!(site_samples(), [(track_site, vec![0, 0, 1, 100])]);
            // And an existing tracker fails the start.
            assert_error::<PyRuntimeError>(
                py,
                memalloc_start(py, 128, 0, true),
                "failed to initialize heap tracker",
            );
            assert_eq!(allocators(), original);
            unsafe { heap::memalloc_heap_tracker_deinit_no_cpython() };

            // The bounds are accepted. Without the MEM domain, only OBJ is
            // hooked.
            memalloc_start(py, 600, u64::from(u32::MAX), false).unwrap();
            let obj_hooks = hooks(&GLOBAL_MEMALLOC_CTX);
            assert_eq!(allocators(), (obj_hooks, original.1));
            // Started once: a second start fails and does not wrap the hooks.
            assert_error::<PyRuntimeError>(
                py,
                memalloc_start(py, 128, 0, true),
                "the memalloc module is already started",
            );
            assert_eq!(allocators(), (obj_hooks, original.1));
            // The tracker exists while started.
            assert!(!unsafe { heap::memalloc_heap_tracker_init_no_cpython(0) });

            // Stop restores the allocators and deletes the tracker; it is
            // idempotent.
            memalloc_stop(py);
            assert_eq!(allocators(), original);
            assert!(unsafe { heap::memalloc_heap_tracker_init_no_cpython(0) });
            unsafe { heap::memalloc_heap_tracker_deinit_no_cpython() };
            memalloc_stop(py);
            assert_eq!(allocators(), original);

            // With the MEM domain (hooked from Python 3.12), twice: each start
            // saves the allocators into the other slot.
            #[cfg(Py_3_12)]
            let mem_hooks = hooks(&GLOBAL_MEMALLOC_CTX_MEM);
            #[cfg(not(Py_3_12))]
            let mem_hooks = original.1;
            for _ in 0..2 {
                memalloc_start(py, 1, 0, true).unwrap();
                assert_eq!(allocators(), (obj_hooks, mem_hooks));
                memalloc_stop(py);
                assert_eq!(allocators(), original);
            }
        });
    }

    /// The hooks report each allocation, reallocation and free of the domains
    /// they wrap to the heap tracker, with dd's realloc semantics. With a
    /// sample size of 0 every allocation is sampled, weighs its own size and
    /// counts once; the profile holds its allocation sample once and its heap
    /// sample with every export while it is live.
    #[test]
    fn hooks_report_allocations_reallocations_and_frees() {
        let _guard = lock();
        Python::attach(|py| {
            let module = hooks_module(py);
            let call = |entry: &str, args: &[usize]| call(&module, entry, args);
            let _cleanup = Cleanup::with_fake_obj_allocator(py);

            memalloc_start(py, 128, 0, true).unwrap();
            take_samples();

            let malloc_site = vec![site("obj_malloc_site", 2)];
            call("obj_malloc_site", &[1000]);
            assert_eq!(
                site_samples(),
                [(malloc_site.clone(), vec![1, 1000, 1, 1000])]
            );
            assert_eq!(site_samples(), [(malloc_site, vec![0, 0, 1, 1000])]);

            // A realloc untracks the old block and tracks the new one.
            let realloc_site = vec![site("obj_realloc_site", 6)];
            call("obj_realloc_site", &[2000]);
            assert_eq!(
                site_samples(),
                [(realloc_site.clone(), vec![1, 2000, 1, 2000])]
            );
            // A failed realloc keeps the block, which stays tracked.
            FAILING.store(OBJ_PTR.load(Ordering::Relaxed), Ordering::Relaxed);
            call("obj_realloc_site", &[3000]);
            assert_ne!(OBJ_PTR.load(Ordering::Relaxed), 0);
            assert_eq!(
                site_samples(),
                [(realloc_site.clone(), vec![0, 0, 1, 2000])]
            );
            // A realloc to 0 bytes that frees the block and returns NULL
            // untracks it.
            call("obj_realloc_site", &[0]);
            assert_eq!(OBJ_PTR.load(Ordering::Relaxed), 0);
            assert_eq!(site_samples(), []);
            // A realloc of NULL allocates.
            call("obj_realloc_site", &[500]);
            assert_eq!(site_samples(), [(realloc_site, vec![1, 500, 1, 500])]);
            // A free untracks.
            call("obj_free_site", &[]);
            assert_eq!(site_samples(), []);

            // A calloc is tracked with nelem * elsize bytes.
            call("obj_calloc_site", &[10, 100]);
            let calloc_site = vec![site("obj_calloc_site", 4)];
            assert_eq!(site_samples(), [(calloc_site, vec![1, 1000, 1, 1000])]);
            call("obj_free_site", &[]);
            assert_eq!(site_samples(), []);

            // The MEM domain is hooked from Python 3.12.
            call("mem_malloc_site", &[5000]);
            let mem_site = vec![site("mem_malloc_site", 10)];
            let expected = if cfg!(Py_3_12) {
                vec![(mem_site, vec![1, 5000, 1, 5000])]
            } else {
                vec![]
            };
            assert_eq!(site_samples(), expected);
            call("mem_free_site", &[]);
            assert_eq!(site_samples(), []);

            // Once stopped, nothing is tracked or exported.
            memalloc_stop(py);
            call("obj_malloc_site", &[1000]);
            call("mem_malloc_site", &[1000]);
            assert_eq!(site_samples(), []);
            call("obj_free_site", &[]);
            call("mem_free_site", &[]);

            // Restarted with another frame limit and without the MEM domain.
            memalloc_start(py, 1, 0, false).unwrap();
            take_samples();
            call("nested_site", &[1000]);
            let nested = vec![truncated(), site("obj_malloc_site", 2)];
            assert_eq!(site_samples(), [(nested.clone(), vec![1, 1000, 1, 1000])]);
            call("mem_malloc_site", &[1000]);
            assert_eq!(site_samples(), [(nested, vec![0, 0, 1, 1000])]);
            call("obj_free_site", &[]);
            call("mem_free_site", &[]);
            assert_eq!(site_samples(), []);
        });
    }

    /// Assert builds abort on a free from inside the malloc hook, with dd's
    /// message. The free runs in a child process running only this test.
    #[cfg(memalloc_assert_on_reentry)]
    #[test]
    fn free_inside_the_malloc_hook_aborts_in_assert_builds() {
        use std::os::unix::process::ExitStatusExt;

        const CHILD: &str = "PYROSCOPE_TEST_FREE_REENTRY_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let _guard = super::super::reentrant::ReentrantGuard::acquire();
            // The check comes first: the block and the context are not used.
            memalloc_free(GLOBAL_MEMALLOC_CTX.as_ctx(), ptr::dangling_mut());
            unreachable!("the free returned");
        }

        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "memory::alloc::tests::free_inside_the_malloc_hook_aborts_in_assert_builds",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert_eq!(out.status.signal(), Some(libc::SIGABRT), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            "[memalloc] FATAL: reentrant allocator hook detected: malloc -> free\n",
            "{out:?}"
        );
    }
}
