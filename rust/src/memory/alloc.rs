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
//! # Threads and GILs
//!
//! `PyMem_SetAllocator` sets one allocator per domain for the whole process,
//! so every thread that allocates through a hooked domain runs the hooks. dd
//! assumes that all of them hold the GIL, so that the hooks never run
//! concurrently with each other or with start/stop, and protects the state
//! they share (the contexts, the heap tracker) with the GIL alone:
//! [`GilCell`] here. That holds on Python 3.11, where every interpreter shares
//! one GIL. From Python 3.12 (PEP 684) it does not: a subinterpreter with its
//! own GIL (`concurrent.interpreters` on 3.14, `_interpreters` on 3.13,
//! `_xxsubinterpreters` with `isolated=True` on 3.12) runs the same hooks
//! while it holds *its* GIL, in parallel with the threads of the main
//! interpreter, and dd's design then corrupts the heap tracker. (Reproducer:
//! three `concurrent.interpreters` subinterpreters that allocate while the
//! main interpreter does, with the memory profiler on, aborted with "double
//! free or corruption" in every run.) The same goes for a caller that breaks
//! the GIL contract of the OBJ and MEM domains, e.g. `PyObject_Malloc`
//! through `ctypes`, which releases the GIL.
//!
//! Pyroscope deviation: the hooks only touch GIL-protected state after
//! [`MemallocContext::tracks_calling_thread`] found that the calling thread
//! holds the *profiled GIL*, the GIL of the interpreter that started the
//! profiler: from 3.12, that the thread has an attached thread state whose
//! interpreter uses that GIL. A thread that holds another GIL, or none, gets
//! the saved allocator's result and nothing else: its allocations are not
//! profiled. The check compares GILs, not interpreters, so subinterpreters
//! that share the main interpreter's GIL (the legacy kind, as `mod_wsgi`
//! creates) are profiled as before. It costs each hook a call to
//! `PyThreadState_GetUnchecked`, two loads and a compare. On 3.11 the hooks
//! only check that their domain is tracked, and callers must hold the GIL.
//!
//! So every access to GIL-protected state is made with the profiled GIL held:
//! by the hooks after that check, and by start, stop, the heap export and the
//! fork handler, which hold a [`Python`] token of the profiled interpreter.
//! (`PYMEM_DOMAIN_RAW` may be called without the GIL and is not hooked.) The
//! exceptions are the state that the hooks of every thread read: the saved
//! allocator, which dd publishes with an atomic pointer into a two-slot
//! buffer ([`SavedAllocator`]), and the tracked GIL of each context, an
//! atomic. Free-threaded CPython is unsupported: the build rejects
//! `Py_GIL_DISABLED`.
//!
//! A block that a profiled thread allocated and another GIL's thread frees is
//! not untracked; see "Stale entries" in [`heap`]'s module docs.
//!
//! CPython installs an allocator with a plain struct copy, and
//! `PyObject_Malloc` & co. read its `malloc` and `ctx` fields without
//! synchronization, so a thread of another GIL that allocates while start or
//! stop runs can see a mix of the old and the new allocator (with any
//! allocator layer, tracemalloc included). For the hooks' side of that mix,
//! each domain has its own hook functions, which find their context
//! statically and ignore `ctx` (see `domain_hooks!`).
//!
//! # Other allocator layers
//!
//! The allocators of a domain form a chain: each layer (tracemalloc, another
//! profiler) saves the allocator it found when it started, forwards to it,
//! and puts it back when it stops. dd saves whatever is installed when it
//! starts and puts it back when it stops, whatever is installed then. With
//! another layer, that breaks the chain (reproducers for each):
//! - tracemalloc started first (e.g. `PYTHONTRACEMALLOC=1`) and stopped while
//!   the profiler runs: `tracemalloc.stop()` puts back what it saved, which
//!   also removes the hooks, and frees its state. The profiler's stop (or the
//!   atexit one, at a normal exit) then put tracemalloc's stopped hooks back,
//!   which crashed at the next allocation on 3.11 and 3.12.
//! - tracemalloc started after the profiler: the profiler's stop removed
//!   tracemalloc's hooks too, while tracemalloc still believed it traced. When
//!   tracemalloc stopped, it put the profiler's hooks back, and the next start
//!   saved the hooks themselves as the allocator to forward to: the free hook
//!   looped forever with the GIL held, and the malloc hook overflowed the
//!   stack.
//!
//! Pyroscope deviation, per domain (`MemallocContext::install` and
//! `uninstall`), with `chained` recording that the hooks are, or may still
//! be, in the domain's chain:
//! - Stop puts the saved allocator back only if the hooks are on top. Below
//!   another layer, which saved them and forwards to them, they stay in the
//!   chain and pass every call through: the domain stops being tracked, and
//!   the hooks, their context and the published saved allocator stay valid
//!   (they are statics, and the published slot is never cleared). A later
//!   stop, also while not started, takes them out once they are on top again.
//! - Start never saves the hooks themselves. On top already (put back by a
//!   layer that stopped), they forward to the published saved allocator,
//!   which is the allocator below them: the hooks are only ever installed
//!   right after it is published, a layer that saved them puts them back
//!   above that same allocator, and the next save only comes after a stop
//!   found them on top and took them out. Start reuses it and only enables
//!   tracking.
//! - Start with the hooks left below another layer cannot see whether they
//!   are still in the chain: a layer below them that stopped may have taken
//!   them out with it, as `tracemalloc.stop()` does. It probes: one block
//!   allocated and freed through the domain while the hooks track, with
//!   sampling suspended ([`heap::memalloc_heap_count_bytes_no_sampling`]).
//!   If the hooks saw it, they are re-enabled where they are. If not, nothing
//!   in the chain calls them (a layer that forwards some allocations only
//!   could, and is not supported), and they are installed again, which
//!   publishes a new saved allocator.
//! - Otherwise start saves the current allocator and installs the hooks, as
//!   dd does.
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
//! `heap::memalloc_heap_track_sampled_invokes_cpython`); dd left extending
//! that to the MEM domain to a follow-up. On Python 3.11, `enable_mem_domain`
//! has no effect.
//!
//! dd keeps separate copies of the hook functions for the MEM domain
//! (`memalloc_*_mem`), reading a separate saved-allocator buffer and atomic,
//! "so each function can be reverted independently of the other". So does
//! this module: each [`MemallocContext`] holds its domain's saved allocator
//! and state, and `domain_hooks!` defines its hook functions.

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
    /// The hook functions of the domain (dd's `memalloc_*` functions for the
    /// OBJ domain, `memalloc_*_mem` for the MEM domain).
    hooks: Hooks,
    /// The maximum number of frames collected in stack traces. Set by
    /// [`memalloc_start`].
    max_nframe: GilCell<u16>,
    /// The allocator the hooks forward to.
    saved_alloc: SavedAllocator,
    /// Pyroscope: the profiled GIL while the domain is tracked, null while the
    /// hooks pass every call through (see the module docs). Atomic: the
    /// hooks of every thread read it.
    tracked_gil: AtomicPtr<c_void>,
    /// Pyroscope: the hooks are, or may still be, in the domain's allocator
    /// chain: from their installation until a stop finds them on top and
    /// puts the saved allocator back.
    chained: GilCell<bool>,
}

/// The hook functions of one domain.
struct Hooks {
    malloc: extern "C" fn(*mut c_void, usize) -> *mut c_void,
    calloc: extern "C" fn(*mut c_void, usize, usize) -> *mut c_void,
    realloc: extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void,
    free: extern "C" fn(*mut c_void, *mut c_void),
}

/// We only support being started once, so we use a global context for the
/// whole module. If we ever want to be started multiple times, we'd need a
/// more object-oriented approach and allocate a context per object.
/// (dd's `global_memalloc_ctx`.)
static GLOBAL_MEMALLOC_CTX: MemallocContext = MemallocContext::new(
    PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ,
    Hooks {
        malloc: memalloc_malloc,
        calloc: memalloc_calloc,
        realloc: memalloc_realloc,
        free: memalloc_free,
    },
);

/// dd's `global_memalloc_ctx_mem`: the context of the MEM-domain hooks.
#[cfg(Py_3_12)]
static GLOBAL_MEMALLOC_CTX_MEM: MemallocContext = MemallocContext::new(
    PyMemAllocatorDomain::PYMEM_DOMAIN_MEM,
    Hooks {
        malloc: memalloc_malloc_mem,
        calloc: memalloc_calloc_mem,
        realloc: memalloc_realloc_mem,
        free: memalloc_free_mem,
    },
);

/// dd's `memalloc_enabled`: between a successful [`memalloc_start`] and the
/// next [`memalloc_stop`].
static MEMALLOC_ENABLED: GilCell<bool> = GilCell::new(false);

// dd's memalloc_mem_installed (true while the MEM-domain hooks are installed)
// is the MEM context's tracked_gil here: hooks can stay installed after a
// stop (see the module docs).

// Pyroscope patch: dd's memalloc_fork_handler_once_flag is not needed: the
// heap tracker's fork handler (heap::memalloc_heap_postfork_child) is called
// from the os.register_at_fork handler that lib.rs registers.

/// The size of the block that [`MemallocContext::install`] probes the chain
/// with.
const PROBE_SIZE: usize = 64;

impl MemallocContext {
    const fn new(domain: PyMemAllocatorDomain, hooks: Hooks) -> Self {
        Self {
            domain,
            hooks,
            max_nframe: GilCell::new(0),
            saved_alloc: SavedAllocator::new(),
            tracked_gil: AtomicPtr::new(ptr::null_mut()),
            chained: GilCell::new(false),
        }
    }

    /// The `ctx` the hooks of this context are installed with. The hooks
    /// ignore it; it identifies them (see [`MemallocContext::is_hooks`]).
    fn as_ctx(&'static self) -> *mut c_void {
        ptr::from_ref(self).cast_mut().cast()
    }

    /// Whether the calling thread's allocations are tracked: the domain is
    /// tracked and, from Python 3.12, the thread holds the profiled GIL.
    /// Otherwise the hooks only forward the call and touch no GIL-protected
    /// state (see the module docs).
    #[inline(always)]
    fn tracks_calling_thread(&self) -> bool {
        // Relaxed: start and stop store it with the profiled GIL held, which
        // orders it for every thread that holds that GIL. Any other thread
        // passes through whichever value it reads: null, or a GIL that is not
        // its own.
        let tracked_gil = self.tracked_gil.load(Ordering::Relaxed);
        #[cfg(Py_3_12)]
        {
            if tracked_gil.is_null() {
                return false;
            }
            // SAFETY: reads the calling thread's thread-local thread state
            // pointer: no lock, no allocation, NULL while the thread has no
            // attached thread state. (A plain call on the thread itself, not
            // from a signal handler.)
            let tstate = unsafe { pyo3::ffi::compat::PyThreadState_GetUnchecked() };
            // An attached thread state holds its interpreter's GIL: CPython
            // sets the thread-local after it takes the GIL and clears it
            // before it drops it. The exception is a new interpreter on
            // Python 3.12, whose first thread state is current before its
            // GIL is set up: its `ceval.gil` is null until then, and is set
            // to the shared GIL of a legacy subinterpreter right before
            // `_PyEval_InitGIL` takes it, with no allocation in between.
            //
            // SAFETY: an attached thread state and its interpreter are alive
            // while the thread runs.
            !tstate.is_null() && unsafe { gil_of(tstate) } == tracked_gil
        }
        #[cfg(not(Py_3_12))]
        !tracked_gil.is_null()
    }

    /// Track an allocation of `size` bytes at `ptr`, which the saved allocator
    /// just returned, in the heap tracker. Inlined into the hooks, with the
    /// heap tracker's check whether to sample.
    ///
    /// # Safety
    ///
    /// The calling thread holds the profiled GIL: [`Self::tracks_calling_thread`].
    #[inline(always)]
    unsafe fn track(&self, ptr: *mut c_void, size: usize) {
        // SAFETY: the GIL is held; the closure only copies the value.
        let max_nframe = unsafe { self.max_nframe.with(|max_nframe| *max_nframe) };
        // SAFETY: the GIL is held, and no GIL-protected state is borrowed.
        unsafe { heap::memalloc_heap_track_invokes_cpython(max_nframe, ptr, size, self.domain) };
    }

    /// The allocator that installs this context's hooks.
    fn hooks(&'static self) -> PyMemAllocatorEx {
        PyMemAllocatorEx {
            ctx: self.as_ctx(),
            malloc: Some(self.hooks.malloc),
            calloc: Some(self.hooks.calloc),
            realloc: Some(self.hooks.realloc),
            free: Some(self.hooks.free),
        }
    }

    /// Whether `alloc` is this context's hooks. The `ctx` is enough: no other
    /// allocator has this context as its `ctx`, while function addresses are
    /// not a reliable identity (codegen may duplicate or merge functions).
    fn is_hooks(&'static self, alloc: &PyMemAllocatorEx) -> bool {
        alloc.ctx == self.as_ctx()
    }

    /// Make sure that the hooks are in the domain's allocator chain, and
    /// forward to the allocator below them (dd's per-domain block in
    /// `memalloc_start`). The domain is not tracked yet: see
    /// [`Self::enable`].
    ///
    /// Pyroscope deviation: dd always saves the current allocator and
    /// installs the hooks over it. This never saves the hooks themselves, and
    /// reuses hooks that are still in the chain (see "Other allocator layers"
    /// in the module docs).
    fn install(&'static self, py: Python<'_>, gil: *mut c_void) {
        let current = current_allocator(py, self.domain);
        if self.is_hooks(&current) {
            // On top: put back by a layer that saved them (or still there).
            // They forward to the published saved allocator, which is the
            // allocator below them. Saving them instead made them forward to
            // themselves forever (the restart hang).
            debug_assert!(self.saved_alloc.load().is_some());
        } else if !self.chained.get(py) || !self.reaches_hooks(py, gil) {
            // Not in the chain: save the current allocator and install the
            // hooks over it, as dd does.
            //
            // SAFETY: the GIL is held (the token), and this is the only
            // writer. Hooks still running on threads of other GILs, or
            // reached through a layer that just took them out, read the
            // published slot, not the one save writes.
            unsafe { self.saved_alloc.save(py, current) };
            let mut alloc = self.hooks();
            // SAFETY: `alloc` is a complete allocator; CPython copies it. The
            // hooks forward to the allocator saved above.
            unsafe { PyMem_SetAllocator(self.domain, &mut alloc) };
        }
        // Else, below another layer that forwards to them: re-enabled where
        // they are.
        self.chained.set(py, true);
    }

    /// Track the domain: from now on the hooks of the threads that hold `gil`,
    /// the profiled GIL, report to the heap tracker.
    fn enable(&self, gil: *mut c_void) {
        self.tracked_gil.store(gil, Ordering::Relaxed);
    }

    /// Whether the hooks, left in the chain below another layer by an earlier
    /// stop, still see the domain's allocations: that layer may have been
    /// taken out since by one below it, together with the hooks (see the
    /// module docs). One block is allocated and freed through the domain
    /// while the hooks track the calling thread; the heap tracker counts the
    /// bytes they see, with sampling suspended. A failed allocation proves
    /// nothing, and counts as seen: re-enabling hooks that nothing calls only
    /// loses samples, while installing them again under a layer that still
    /// calls them would make them forward to themselves.
    fn reaches_hooks(&self, py: Python<'_>, gil: *mut c_void) -> bool {
        let mut allocated = true;
        self.enable(gil);
        let seen = heap::memalloc_heap_count_bytes_no_sampling(py, || {
            // SAFETY: the GIL is held, and the block is freed with the
            // domain's allocator that allocated it.
            unsafe {
                let block = domain_malloc(self.domain, PROBE_SIZE);
                allocated = !block.is_null();
                domain_free(self.domain, block);
            }
        });
        self.disable();
        !allocated || seen != 0
    }

    /// Stop tracking the domain, and put the saved allocator back if the
    /// hooks are on top (dd's per-domain block in `memalloc_stop`).
    ///
    /// Pyroscope deviation: dd puts it back whatever is installed. Below
    /// another layer, the hooks stay in the chain and pass every call through
    /// (see the module docs).
    fn uninstall(&'static self, py: Python<'_>) {
        self.disable();
        if !self.chained.get(py) {
            return;
        }
        let current = current_allocator(py, self.domain);
        if !self.is_hooks(&current) {
            // Another layer is above them (it saved them and forwards to
            // them), or took them out: leave the domain alone.
            return;
        }
        // Load atomically so we see the fully-written slot published by
        // start(). Never None: the hooks are only installed after a save.
        if let Some(mut restore) = self.saved_alloc.load() {
            // SAFETY: `restore` is the allocator below the hooks. The hooks
            // stay valid for calls still in flight on threads of other GILs:
            // the published slot is never cleared.
            unsafe { PyMem_SetAllocator(self.domain, &mut restore) };
            self.chained.set(py, false);
        }
    }

    /// Pass every call through (see [`Self::tracks_calling_thread`]).
    fn disable(&self) {
        self.tracked_gil.store(ptr::null_mut(), Ordering::Relaxed);
    }
}

/// The GIL of a thread state's interpreter (`tstate->interp->ceval.gil`):
/// the interpreter's own, or the main interpreter's, which subinterpreters
/// created without their own GIL share (PEP 684). Null before the
/// interpreter's GIL is set up and after it is finalized.
///
/// # Safety
///
/// `tstate` is a live thread state.
#[cfg(Py_3_12)]
#[inline(always)]
unsafe fn gil_of(tstate: *mut pyo3::ffi::PyThreadState) -> *mut c_void {
    use pyroscope_python_offsets as layout;
    // SAFETY: the offsets are checked against the target's headers at build
    // time; a live thread state points to its live interpreter. The fields
    // are only written while the interpreter is created and finalized.
    unsafe {
        let interp = tstate
            .cast::<u8>()
            .add(layout::THREAD_INTERP)
            .cast::<*const u8>()
            .read();
        interp
            .add(layout::INTERP_CEVAL_GIL)
            .cast::<*mut c_void>()
            .read()
    }
}

/// The GIL that the token's thread holds, which [`memalloc_start`] makes the
/// profiled GIL.
#[cfg(Py_3_12)]
fn calling_thread_gil(_py: Python<'_>) -> *mut c_void {
    // SAFETY: the token proves an attached thread state.
    unsafe { gil_of(pyo3::ffi::PyThreadState_Get()) }
}

/// Python 3.11 has one GIL, which every interpreter shares, and the hooks
/// only test the tracked GIL for null: any other value marks a tracked
/// domain.
#[cfg(not(Py_3_12))]
fn calling_thread_gil(_py: Python<'_>) -> *mut c_void {
    ptr::NonNull::dangling().as_ptr()
}

/// The current allocator of `domain`.
fn current_allocator(_py: Python<'_>, domain: PyMemAllocatorDomain) -> PyMemAllocatorEx {
    let mut alloc = NO_ALLOCATOR;
    // SAFETY: writes a complete allocator into `alloc`.
    unsafe { PyMem_GetAllocator(domain, &mut alloc) };
    alloc
}

/// `PyObject_Malloc` or `PyMem_Malloc`.
///
/// # Safety
///
/// The calling thread holds the GIL.
unsafe fn domain_malloc(domain: PyMemAllocatorDomain, size: usize) -> *mut c_void {
    // SAFETY: the GIL is held.
    unsafe {
        match domain {
            PyMemAllocatorDomain::PYMEM_DOMAIN_MEM => pyo3::ffi::PyMem_Malloc(size),
            _ => pyo3::ffi::PyObject_Malloc(size),
        }
    }
}

/// `PyObject_Free` or `PyMem_Free`.
///
/// # Safety
///
/// The calling thread holds the GIL, and `block` is null or was allocated by
/// [`domain_malloc`] with the same domain.
unsafe fn domain_free(domain: PyMemAllocatorDomain, block: *mut c_void) {
    // SAFETY: see above.
    unsafe {
        match domain {
            PyMemAllocatorDomain::PYMEM_DOMAIN_MEM => pyo3::ffi::PyMem_Free(block),
            _ => pyo3::ffi::PyObject_Free(block),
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
/// That still assumes that no hook copies a slot across two saves. On the
/// threads of the profiled GIL, which start holds, none does. Hooks on
/// threads of other GILs (from 3.12) run at any time, and one that stalls
/// between its load of `published` and its copy for two start/stop cycles
/// would read a slot while it is written; as in dd, that is not guarded.
/// (Saves only happen while the hooks are out of the chain: see
/// `MemallocContext::install`.)
///
/// The MEM domain has its own buffer and atomic pair, so that each domain's
/// lifecycle is fully isolated from the other's.
struct SavedAllocator {
    /// dd's `g_saved_alloc_buf`.
    buf: [UnsafeCell<PyMemAllocatorEx>; 2],
    /// dd's `g_saved_alloc_slot`: the slot the next start() writes.
    slot: GilCell<usize>,
    /// dd's `g_saved_alloc_pub`: the slot the hooks read; null until the
    /// first start(). Never cleared: hooks left in the chain, and calls still
    /// in flight after a stop, keep forwarding to it.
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

    /// Write the saved (original) allocator `alloc` into whichever slot is NOT
    /// currently being read by hooks from the previous cycle, then publish
    /// the pointer atomically. Because start() and the previous stop() hold
    /// the GIL sequentially, all in-flight hooks from the prior cycle are
    /// already using the *old* slot; writing to the new slot is therefore
    /// data-race-free.
    ///
    /// # Safety
    ///
    /// This is the only writer (the token's GIL serializes the callers), and
    /// no hook still copies the slot that is not published (see the type
    /// docs).
    unsafe fn save(&self, py: Python<'_>, alloc: PyMemAllocatorEx) {
        let slot = self.slot.get(py);
        self.slot.set(py, 1 - slot);
        let saved = self.buf[slot].get();
        // SAFETY: `saved` is valid for writes and not published, so no hook
        // reads it (see above).
        unsafe { saved.write(alloc) };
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

/// Defines the hook functions of one domain, which find their context
/// statically: dd's `memalloc_malloc`, `memalloc_calloc`, `memalloc_realloc`
/// and `memalloc_free` for the OBJ domain, and their `_mem` copies for the
/// MEM domain.
///
/// Pyroscope deviation: the hooks ignore their `ctx` argument, which dd's
/// read. A thread of another GIL that allocates while start or stop installs
/// an allocator can call a hook with the previous allocator's `ctx` (see the
/// module docs); with its context fixed, the hook still finds its saved
/// allocator. The installed `ctx` is the context all the same, which
/// identifies the hooks ([`MemallocContext::is_hooks`]).
macro_rules! domain_hooks {
    ($context:ident: $malloc:ident, $calloc:ident, $realloc:ident, $free:ident) => {
        extern "C" fn $malloc(_ctx: *mut c_void, size: usize) -> *mut c_void {
            memalloc_alloc(&$context, false, 1, size)
        }

        extern "C" fn $calloc(_ctx: *mut c_void, nelem: usize, elsize: usize) -> *mut c_void {
            memalloc_alloc(&$context, true, nelem, elsize)
        }

        extern "C" fn $realloc(
            _ctx: *mut c_void,
            ptr: *mut c_void,
            new_size: usize,
        ) -> *mut c_void {
            memalloc_realloc_in(&$context, ptr, new_size)
        }

        extern "C" fn $free(_ctx: *mut c_void, ptr: *mut c_void) {
            memalloc_free_in(&$context, ptr)
        }
    };
}

domain_hooks!(GLOBAL_MEMALLOC_CTX: memalloc_malloc, memalloc_calloc, memalloc_realloc, memalloc_free);
#[cfg(Py_3_12)]
domain_hooks!(
    GLOBAL_MEMALLOC_CTX_MEM: memalloc_malloc_mem,
    memalloc_calloc_mem,
    memalloc_realloc_mem,
    memalloc_free_mem
);

/// dd's `memalloc_free` (and `memalloc_free_mem`): the free hook of the
/// domain of `memalloc_ctx`.
#[inline(always)]
fn memalloc_free_in(memalloc_ctx: &'static MemallocContext, ptr: *mut c_void) {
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

    // Pyroscope deviation: the block is untracked before the saved allocator
    // is loaded, where dd untracks it between the load and the free, so that
    // fewer values are live across the calls of the tracking check and the
    // untrack. That changes nothing: while the domain is tracked, a complete
    // saved allocator is published (start publishes it before it tracks), so
    // the guards below never return early after an untrack.
    if memalloc_ctx.tracks_calling_thread() {
        // SAFETY: the calling thread holds the profiled GIL.
        unsafe { heap::memalloc_heap_untrack_no_cpython(ptr) };
    } else {
        note_untracked_free(memalloc_ctx);
    }

    // Load atomically so we see a consistent slot written by start() even if
    // a concurrent restart is in progress. A NULL guard matches alloc and
    // realloc: leaking is safer than crashing through a torn pointer.
    let Some(alloc) = memalloc_ctx.saved_alloc.load() else {
        return;
    };
    let Some(free) = alloc.free else {
        return;
    };
    free(alloc.ctx, ptr);
}

/// dd's `memalloc_alloc` (and `memalloc_alloc_mem`): the malloc and calloc
/// hooks of the domain of `memalloc_ctx`.
#[inline(always)]
fn memalloc_alloc(
    memalloc_ctx: &'static MemallocContext,
    use_calloc: bool,
    nelem: usize,
    elsize: usize,
) -> *mut c_void {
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

    if !ptr.is_null() && memalloc_ctx.tracks_calling_thread() {
        // SAFETY: the calling thread holds the profiled GIL.
        unsafe { memalloc_ctx.track(ptr, size) };
    }

    ptr
}

/// dd's `memalloc_realloc` (and `memalloc_realloc_mem`): the realloc hook of
/// the domain of `memalloc_ctx`.
#[inline(always)]
fn memalloc_realloc_in(
    memalloc_ctx: &'static MemallocContext,
    ptr: *mut c_void,
    new_size: usize,
) -> *mut c_void {
    // Load atomically — same two-slot scheme as memalloc_alloc.
    let Some(alloc) = memalloc_ctx.saved_alloc.load() else {
        return ptr::null_mut();
    };
    let Some(realloc) = alloc.realloc else {
        return ptr::null_mut();
    };
    let ptr2 = realloc(alloc.ctx, ptr, new_size);
    // The GIL is held here since we're using PYMEM_DOMAIN_OBJ (or
    // PYMEM_DOMAIN_MEM). (Pyroscope: the profiled GIL, which the check below
    // makes sure of; see the module docs.)
    // TODO(dsn): With Python free-threading, allocators must be thread-safe
    // even for non-RAW domains. We may need to add synchronization here in the
    // future to avoid races between realloc and untrack. (Free-threaded
    // CPython is unsupported here.)
    if !memalloc_ctx.tracks_calling_thread() {
        if !ptr.is_null() {
            note_untracked_free(memalloc_ctx);
        }
        return ptr2;
    }
    // SAFETY (both branches): the calling thread holds the profiled GIL.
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

/// A hook let a free (or the realloc) of a block through without untracking
/// it. Debug builds tell the heap tracker if that happened while the domain
/// was tracked: the block may be one that a profiled thread allocated (see
/// "Stale entries" in [`heap`]'s module docs).
#[inline(always)]
fn note_untracked_free(memalloc_ctx: &MemallocContext) {
    #[cfg(debug_assertions)]
    if !memalloc_ctx.tracked_gil.load(Ordering::Relaxed).is_null() {
        heap::note_untracked_free();
    }
    #[cfg(not(debug_assertions))]
    let _ = memalloc_ctx;
}

/// dd's `memalloc_start`: create the heap tracker and install the allocator
/// hooks.
///
/// dd's is a Python module function that parses its arguments and raises;
/// this one takes them typed and returns the exception. Fails if the profiler
/// is already started or an argument is out of range, and then changes
/// nothing.
pub(crate) fn memalloc_start(
    py: Python<'_>,
    max_nframe: u16,
    heap_sample_size: u64,
    enable_mem_domain: bool,
) -> PyResult<()> {
    if MEMALLOC_ENABLED.get(py) {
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

    GLOBAL_MEMALLOC_CTX.max_nframe.set(py, max_nframe);

    if heap_sample_size > u64::from(MAX_HEAP_SAMPLE_SIZE) {
        return Err(PyValueError::new_err(format!(
            "the heap sample size must be in range [0; {MAX_HEAP_SAMPLE_SIZE}]"
        )));
    }

    if !heap::memalloc_heap_tracker_init_no_cpython(py, heap_sample_size as u32) {
        return Err(PyRuntimeError::new_err("failed to initialize heap tracker"));
    }

    // Pyroscope: the profiled GIL (see the module docs). Both domains are
    // installed before either is tracked, so that a probe of one counts no
    // allocation of the other.
    let gil = calling_thread_gil(py);
    GLOBAL_MEMALLOC_CTX.install(py, gil);

    #[cfg(Py_3_12)]
    if enable_mem_domain {
        GLOBAL_MEMALLOC_CTX_MEM.max_nframe.set(py, max_nframe);
        GLOBAL_MEMALLOC_CTX_MEM.install(py, gil);
        GLOBAL_MEMALLOC_CTX_MEM.enable(gil);
    }
    // MEM-domain hooks are only installed on Python 3.12+ (see the module
    // docs).
    #[cfg(not(Py_3_12))]
    let _ = enable_mem_domain;

    GLOBAL_MEMALLOC_CTX.enable(gil);

    MEMALLOC_ENABLED.set(py, true);

    Ok(())
}

/// dd's `memalloc_stop`: uninstall the allocator hooks and delete the heap
/// tracker.
///
/// Pyroscope patch: idempotent (dd raises when it is not started). Pyroscope
/// deviation: hooks that are not on top stay in the chain, passing every call
/// through, and are taken out by a later stop once they are on top again,
/// also while not started (see the module docs).
pub(crate) fn memalloc_stop(py: Python<'_>) {
    // First, uninstall our wrappers. There may still be calls to our wrapper
    // in progress, if they happened to release the GIL.
    // NB: We're assuming here that this is not called concurrently with
    // iter_events or memalloc_heap. The higher-level collector deals with
    // this.
    GLOBAL_MEMALLOC_CTX.uninstall(py);
    // Pyroscope patch: deliberately leave each domain's published allocator
    // pointing at the valid saved allocator: hooks still in the chain, and
    // calls still in flight on threads of other GILs, keep forwarding to it.
    // Nulling it would make an in-flight memalloc_free load NULL and
    // fast-exit without delegating to the underlying free, leaking that
    // allocation.
    #[cfg(Py_3_12)]
    GLOBAL_MEMALLOC_CTX_MEM.uninstall(py);

    if !MEMALLOC_ENABLED.get(py) {
        return;
    }

    heap::memalloc_heap_tracker_deinit_no_cpython(py);

    MEMALLOC_ENABLED.set(py, false);
}

/// dd's `memalloc_heap_py`: export the live heap samples to the memory
/// profile.
///
/// Pyroscope patch: a no-op when not started (dd raises).
pub(crate) fn memalloc_heap_py(py: Python<'_>) {
    if !MEMALLOC_ENABLED.get(py) {
        return;
    }

    heap::memalloc_heap_no_cpython(py);
}

#[cfg(all(test, not(miri)))]
mod tests {
    use std::cell::Cell;
    use std::ffi::{CStr, c_void};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use pyo3::ffi;
    use pyo3::types::{PyBytes, PyModule, PyTuple};

    use super::super::cpython_tests::{
        Frame, Sample, in_child_process, lock, take_samples, truncated,
    };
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

    /// The allocators of the OBJ and MEM domains while the hooks are on top
    /// of both (from Python 3.12; before, MEM keeps `original`).
    fn hooked(original: (Allocator, Allocator)) -> (Allocator, Allocator) {
        let mem = if cfg!(Py_3_12) {
            mem_hooks()
        } else {
            original.1
        };
        (hooks(&GLOBAL_MEMALLOC_CTX), mem)
    }

    /// The MEM-domain hooks (only installed from Python 3.12).
    fn mem_hooks() -> Allocator {
        #[cfg(Py_3_12)]
        return hooks(&GLOBAL_MEMALLOC_CTX_MEM);
        #[cfg(not(Py_3_12))]
        unreachable!("no MEM-domain hooks before Python 3.12");
    }

    /// The allocators the hooks forward to (MEM's only from Python 3.12;
    /// `None` before the first start).
    fn saved_allocators() -> (Option<Allocator>, Option<Allocator>) {
        #[cfg(Py_3_12)]
        let mem = GLOBAL_MEMALLOC_CTX_MEM.saved_alloc.load().map(comparable);
        #[cfg(not(Py_3_12))]
        let mem = None;
        (GLOBAL_MEMALLOC_CTX.saved_alloc.load().map(comparable), mem)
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

    thread_local! {
        /// `fake_malloc` and `fake_free` use libc on this thread, which needs
        /// no thread state (CPython's allocator does from 3.12).
        static LIBC: Cell<bool> = const { Cell::new(false) };
    }

    fn real_obj() -> PyMemAllocatorEx {
        REAL_OBJ.load().unwrap()
    }

    extern "C" fn fake_malloc(_ctx: *mut c_void, size: usize) -> *mut c_void {
        if LIBC.get() {
            // SAFETY: plain libc malloc.
            return unsafe { libc::malloc(size) };
        }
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
        if LIBC.get() {
            // SAFETY: a block of fake_malloc in LIBC mode.
            unsafe { libc::free(ptr) };
            return;
        }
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
        fn with_fake_obj_allocator(py: Python<'_>) -> Self {
            let mut fake = PyMemAllocatorEx {
                ctx: ptr::null_mut(),
                malloc: Some(fake_malloc),
                calloc: Some(fake_calloc),
                realloc: Some(fake_realloc),
                free: Some(fake_free),
            };
            // SAFETY: the GIL is held, and nothing reads REAL_OBJ yet.
            // fake_* forward everything else to the allocator saved first.
            unsafe {
                REAL_OBJ.save(py, current_allocator(py, OBJ));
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

            // No tracker was left behind.
            assert!(heap::memalloc_heap_tracker_init_no_cpython(py, 0));
            // Heap samples are only exported while started, even if a tracker
            // exists (start never leaves one).
            call(&module, "track_site", &[100]);
            let track_site = vec![site("track_site", 16)];
            assert_eq!(site_samples(), [(track_site.clone(), vec![1, 100, 0, 0])]);
            memalloc_heap_py(py);
            assert_eq!(site_samples(), []);
            heap::memalloc_heap_no_cpython(py);
            assert_eq!(site_samples(), [(track_site, vec![0, 0, 1, 100])]);
            // And an existing tracker fails the start.
            assert_error::<PyRuntimeError>(
                py,
                memalloc_start(py, 128, 0, true),
                "failed to initialize heap tracker",
            );
            assert_eq!(allocators(), original);
            heap::memalloc_heap_tracker_deinit_no_cpython(py);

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
            assert!(!heap::memalloc_heap_tracker_init_no_cpython(py, 0));

            // Stop restores the allocators and deletes the tracker; it is
            // idempotent.
            memalloc_stop(py);
            assert_eq!(allocators(), original);
            assert!(heap::memalloc_heap_tracker_init_no_cpython(py, 0));
            heap::memalloc_heap_tracker_deinit_no_cpython(py);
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

    /// One allocation and free through each domain's call sites. Returns the
    /// samples they leave: [`tracked`] while the profiler tracks the domains.
    fn alloc_and_free(module: &Bound<'_, PyModule>) -> Vec<Sample> {
        call(module, "obj_malloc_site", &[1000]);
        call(module, "obj_free_site", &[]);
        call(module, "mem_malloc_site", &[2000]);
        call(module, "mem_free_site", &[]);
        site_samples()
    }

    /// The samples of [`alloc_and_free`] while the profiler tracks, with a
    /// sample size of 0 (the MEM domain is hooked from Python 3.12).
    fn tracked() -> Vec<Sample> {
        let mut samples = vec![(vec![site("obj_malloc_site", 2)], vec![1, 1000, 0, 0])];
        if cfg!(Py_3_12) {
            samples.push((vec![site("mem_malloc_site", 10)], vec![1, 2000, 0, 0]));
        }
        samples.sort();
        samples
    }

    /// The allocators that [`saved_allocators`] returns once the hooks are
    /// installed over `below`.
    fn saved_over(below: (Allocator, Allocator)) -> (Option<Allocator>, Option<Allocator>) {
        (Some(below.0), cfg!(Py_3_12).then_some(below.1))
    }

    /// Whether tracemalloc traces new allocations of the OBJ domain: its
    /// traced memory grows by small blocks that are kept meanwhile. (Small:
    /// pymalloc serves them without the RAW domain, which tracemalloc hooks
    /// too.)
    fn tracemalloc_traces(py: Python<'_>) -> bool {
        let traced = || -> usize {
            let memory = py.import("tracemalloc").unwrap();
            let memory = memory.call_method0("get_traced_memory").unwrap();
            memory.get_item(0).unwrap().extract().unwrap()
        };
        let before = traced();
        let blocks: Vec<_> = (0..1000).map(|_| PyBytes::new(py, &[0; 64])).collect();
        let traces = traced() >= before + 64 * blocks.len();
        drop(blocks);
        traces
    }

    /// Pyroscope deviation ("Other allocator layers" in the module docs):
    /// tracemalloc started after the profiler, and both stopped and started
    /// again in every order. dd's stop removed tracemalloc's hooks with its
    /// own; once tracemalloc stopped, which put the stopped hooks back, dd's
    /// next start saved the hooks themselves as the allocator to forward to,
    /// and the free hook looped forever (the restart hang). Runs in a child
    /// process: a regression hangs, and tracemalloc wraps the allocators that
    /// the other tests compare.
    #[test]
    fn tracemalloc_started_after_the_profiler_keeps_both_layers() {
        if !in_child_process(
            "memory::alloc::tests::tracemalloc_started_after_the_profiler_keeps_both_layers",
            &[],
        ) {
            return;
        }
        let _guard = lock();
        Python::attach(|py| {
            let module = hooks_module(py);
            let tracemalloc = |method: &str| {
                let module = py.import("tracemalloc").unwrap();
                module.call_method0(method).unwrap();
            };
            let _cleanup = Cleanup::new();
            let original = allocators();
            let hooked = hooked(original);

            memalloc_start(py, 128, 0, true).unwrap();
            take_samples();
            assert_eq!(allocators(), hooked);
            assert_eq!(alloc_and_free(&module), tracked());

            // tracemalloc above the hooks: both see every allocation.
            tracemalloc("start");
            let traced = allocators();
            assert_ne!(traced.0, hooked.0);
            assert_ne!(traced.1, hooked.1);
            assert_eq!(alloc_and_free(&module), tracked());
            assert!(tracemalloc_traces(py));

            // Stopped below tracemalloc, the hooks stay in its chain and pass
            // every call through, and tracemalloc keeps tracing. (dd put back
            // `original`, which also took tracemalloc out.) Another stop
            // changes nothing.
            memalloc_stop(py);
            assert_eq!(allocators(), traced);
            assert_eq!(alloc_and_free(&module), []);
            assert!(tracemalloc_traces(py));
            memalloc_stop(py);
            assert_eq!(allocators(), traced);

            // Started again, they track where they are.
            memalloc_start(py, 128, 0, true).unwrap();
            assert_eq!(allocators(), traced);
            assert_eq!(saved_allocators(), saved_over(original));
            assert_eq!(alloc_and_free(&module), tracked());

            // tracemalloc's stop puts back the hooks, which keep tracking,
            // and the profiler's stop then puts back the original.
            tracemalloc("stop");
            assert_eq!(allocators(), hooked);
            assert_eq!(alloc_and_free(&module), tracked());
            memalloc_stop(py);
            assert_eq!(allocators(), original);

            // The restart hang: tracemalloc stopped after the profiler puts
            // back the stopped hooks, which pass every call through...
            memalloc_start(py, 128, 0, true).unwrap();
            tracemalloc("start");
            memalloc_stop(py);
            tracemalloc("stop");
            assert_eq!(allocators(), hooked);
            assert_eq!(alloc_and_free(&module), []);
            // ...until a start reuses them, forwarding to the original.
            memalloc_start(py, 128, 0, true).unwrap();
            assert_eq!(allocators(), hooked);
            assert_eq!(saved_allocators(), saved_over(original));
            assert_eq!(alloc_and_free(&module), tracked());
            memalloc_stop(py);
            assert_eq!(allocators(), original);

            // Or until a stop, also while stopped, takes them out.
            memalloc_start(py, 128, 0, true).unwrap();
            tracemalloc("start");
            memalloc_stop(py);
            tracemalloc("stop");
            assert_eq!(allocators(), hooked);
            memalloc_stop(py);
            assert_eq!(allocators(), original);
        });
    }

    /// Pyroscope deviation ("Other allocator layers" in the module docs):
    /// tracemalloc started first, here by `PYTHONTRACEMALLOC=1`. The hooks
    /// save and put back its allocators as dd's do; but when tracemalloc
    /// stops while the profiler runs, it puts back the allocators it saved,
    /// which takes the hooks out of the chain. dd's stop (or its atexit stop,
    /// at a normal exit) then put back tracemalloc's stopped hooks, and the
    /// next allocation crashed on Python 3.11 and 3.12. Runs in a child
    /// process, with tracemalloc on from the start.
    #[test]
    fn tracemalloc_stopped_below_the_profiler_takes_the_hooks_out() {
        if !in_child_process(
            "memory::alloc::tests::tracemalloc_stopped_below_the_profiler_takes_the_hooks_out",
            &[("PYTHONTRACEMALLOC", "1")],
        ) {
            return;
        }
        let _guard = lock();
        Python::attach(|py| {
            let module = hooks_module(py);
            let tracemalloc = py.import("tracemalloc").unwrap();
            let is_tracing = tracemalloc.call_method0("is_tracing").unwrap();
            assert!(is_tracing.extract::<bool>().unwrap());
            let _cleanup = Cleanup::new();
            let traced = allocators();

            // Above tracemalloc, with a stop and a start.
            memalloc_start(py, 128, 0, true).unwrap();
            take_samples();
            assert_eq!(allocators(), hooked(traced));
            assert_eq!(saved_allocators(), saved_over(traced));
            assert_eq!(alloc_and_free(&module), tracked());
            memalloc_stop(py);
            assert_eq!(allocators(), traced);
            memalloc_start(py, 128, 0, true).unwrap();
            assert_eq!(allocators(), hooked(traced));
            assert_eq!(saved_allocators(), saved_over(traced));

            // tracemalloc's stop takes the hooks out, and the profiler's
            // stop leaves its allocators alone. Allocations still work.
            tracemalloc.call_method0("stop").unwrap();
            let untraced = allocators();
            assert_ne!(untraced.0, traced.0);
            assert_ne!(untraced.0, hooked(traced).0);
            assert_eq!(alloc_and_free(&module), []);
            memalloc_stop(py);
            assert_eq!(allocators(), untraced);
            py.run(
                c"blocks = [bytes(n) for n in range(2000)]\ndel blocks",
                None,
                None,
            )
            .unwrap();
            assert_eq!(alloc_and_free(&module), []);

            // Started again, the probe finds the hooks out of the chain:
            // they are installed over the allocators that are there now.
            memalloc_start(py, 128, 0, true).unwrap();
            assert_eq!(allocators(), hooked(untraced));
            assert_eq!(saved_allocators(), saved_over(untraced));
            assert_eq!(alloc_and_free(&module), tracked());
            memalloc_stop(py);
            assert_eq!(allocators(), untraced);
        });
    }

    /// The subinterpreter code of
    /// `hooks_track_only_the_threads_of_the_profiled_gil`.
    #[cfg(Py_3_12)]
    const LEGACY_FILE: &CStr = c"legacy_interpreter.py";
    #[cfg(Py_3_12)]
    const LEGACY_DEF: &CStr = c"def legacy_leaf():
    # The only allocation of the calls below.
    bytes(1000)
";
    /// The calls, at line 5 of the same file.
    #[cfg(Py_3_12)]
    const LEGACY_CALLS: &CStr = c"\n\n\n
legacy_leaf(); legacy_leaf(); legacy_leaf(); legacy_leaf(); legacy_leaf(); legacy_leaf(); legacy_leaf(); legacy_leaf(); legacy_leaf(); legacy_leaf()
";
    #[cfg(Py_3_12)]
    const OWN_GIL_FILE: &CStr = c"own_gil_interpreter.py";
    #[cfg(Py_3_12)]
    const OWN_GIL_SOURCE: &CStr = c"def own_gil_leaf():
    bytes(1000)
    [None] * 100
for _ in range(20000):
    own_gil_leaf()
";

    /// A new subinterpreter, on a thread without a thread state. Returns its
    /// thread state, which holds the GIL the interpreter uses.
    ///
    /// # Safety
    ///
    /// Python is initialized, and the calling thread has no thread state.
    #[cfg(Py_3_12)]
    unsafe fn new_interpreter(config: &ffi::PyInterpreterConfig) -> *mut ffi::PyThreadState {
        let mut tstate = ptr::null_mut();
        // SAFETY: see above; without a thread state, CPython copies the main
        // interpreter's configuration.
        let status = unsafe { ffi::Py_NewInterpreterFromConfig(&mut tstate, config) };
        assert_eq!(unsafe { ffi::PyStatus_Exception(status) }, 0);
        tstate
    }

    /// Runs `source` as the code of `file` with `globals`.
    ///
    /// # Safety
    ///
    /// The calling thread's thread state is attached, and `globals` is a dict
    /// of its interpreter.
    #[cfg(Py_3_12)]
    unsafe fn run_code(source: &CStr, file: &CStr, globals: *mut ffi::PyObject) {
        // SAFETY: see above.
        unsafe {
            let code = ffi::Py_CompileString(source.as_ptr(), file.as_ptr(), ffi::Py_file_input);
            let result = if code.is_null() {
                code
            } else {
                ffi::PyEval_EvalCode(code, globals, globals)
            };
            if result.is_null() {
                ffi::PyErr_Print();
                panic!("{file:?} failed");
            }
            ffi::Py_DecRef(result);
            ffi::Py_DecRef(code);
        }
    }

    /// Pyroscope deviation ("Threads and GILs" in the module docs): from
    /// Python 3.12, the hooks track the threads that hold the profiled GIL,
    /// and pass the others through. A legacy subinterpreter, which shares
    /// the main interpreter's GIL (as `mod_wsgi` creates), is profiled like
    /// the main interpreter; subinterpreters with their own GIL are not, and
    /// their allocations, in parallel with the main interpreter's, no longer
    /// corrupt the heap tracker (dd's hooks aborted with "double free or
    /// corruption"). Runs in a child process: a subinterpreter changes
    /// process-wide state (it disables `PyGILState_Check`), and a regression
    /// crashes.
    #[cfg(Py_3_12)]
    #[test]
    fn hooks_track_only_the_threads_of_the_profiled_gil() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;

        if !in_child_process(
            "memory::alloc::tests::hooks_track_only_the_threads_of_the_profiled_gil",
            &[],
        ) {
            return;
        }
        let _guard = lock();
        static OWN_GIL_DONE: AtomicUsize = AtomicUsize::new(0);
        const OWN_GIL_INTERPRETERS: usize = 3;
        Python::attach(|py| {
            let module = hooks_module(py);
            let _cleanup = Cleanup::new();
            let size: i64 = py
                .eval(c"__import__('sys').getsizeof(bytes(1000))", None, None)
                .unwrap()
                .extract()
                .unwrap();
            let file = |file: &CStr| file.to_str().unwrap().to_owned();
            let in_file = |file: &str, samples: &[Sample]| -> Vec<Sample> {
                samples
                    .iter()
                    .filter(|(stack, _)| stack.iter().any(|(_, f, _)| f == file))
                    .cloned()
                    .collect()
            };

            // A legacy subinterpreter defines its function before the start,
            // and calls it after.
            let (defined_tx, defined) = mpsc::channel();
            let (go, go_rx) = mpsc::channel();
            // SAFETY (the thread): a new thread has no thread state;
            // LEGACY_* run in the new interpreter, which the thread state
            // attaches, and the thread ends it (detaching it) when done.
            let legacy = std::thread::spawn(move || unsafe {
                let tstate = new_interpreter(&ffi::_PyInterpreterConfig_LEGACY_INIT);
                let globals = ffi::PyDict_New();
                run_code(LEGACY_DEF, LEGACY_FILE, globals);
                let detached = ffi::PyEval_SaveThread();
                defined_tx.send(()).unwrap();
                go_rx.recv().unwrap();
                ffi::PyEval_RestoreThread(detached);
                run_code(LEGACY_CALLS, LEGACY_FILE, globals);
                ffi::Py_DecRef(globals);
                ffi::Py_EndInterpreter(tstate);
            });
            py.detach(move || defined.recv().unwrap());
            memalloc_start(py, 128, 0, true).unwrap();
            take_samples();
            go.send(()).unwrap();
            py.detach(|| legacy.join().unwrap());
            let samples = take_samples();
            let legacy_file = file(LEGACY_FILE);
            let legacy_stack = vec![
                ("<module>".to_owned(), legacy_file.clone(), 5),
                ("legacy_leaf".to_owned(), legacy_file.clone(), 3),
            ];
            assert_eq!(
                in_file(&legacy_file, &samples),
                [(legacy_stack, vec![10, 10 * size, 0, 0])],
                "{samples:#?}"
            );

            // Subinterpreters with their own GIL allocate while the main
            // interpreter does.
            let (created_tx, created) = mpsc::channel();
            let own_gil: Vec<_> = (0..OWN_GIL_INTERPRETERS)
                .map(|_| {
                    let created_tx = created_tx.clone();
                    // SAFETY: as for the legacy subinterpreter.
                    std::thread::spawn(move || unsafe {
                        let tstate = new_interpreter(&ffi::_PyInterpreterConfig_INIT);
                        created_tx.send(()).unwrap();
                        let globals = ffi::PyDict_New();
                        run_code(OWN_GIL_SOURCE, OWN_GIL_FILE, globals);
                        ffi::Py_DecRef(globals);
                        ffi::Py_EndInterpreter(tstate);
                        OWN_GIL_DONE.fetch_add(1, Ordering::SeqCst);
                    })
                })
                .collect();
            py.detach(move || {
                for _ in 0..OWN_GIL_INTERPRETERS {
                    created.recv().unwrap();
                }
            });
            let mut calls = 0;
            while OWN_GIL_DONE.load(Ordering::SeqCst) < OWN_GIL_INTERPRETERS {
                call(&module, "obj_malloc_site", &[1000]);
                call(&module, "obj_free_site", &[]);
                calls += 1;
            }
            py.detach(|| own_gil.into_iter().for_each(|t| t.join().unwrap()));
            let samples = take_samples();
            // Nothing of theirs is sampled, and every allocation of the main
            // interpreter is.
            assert_eq!(in_file(&file(OWN_GIL_FILE), &samples), [], "{samples:#?}");
            assert_eq!(
                in_file(FILENAME, &samples),
                [(
                    vec![site("obj_malloc_site", 2)],
                    vec![calls, 1000 * calls, 0, 0]
                )],
                "{samples:#?}"
            );
        });
    }

    /// From Python 3.12, the hooks of a thread without a thread state pass
    /// the call through without touching the profiler's state (the hooks of
    /// 3.11 only skip the sample, see
    /// `heap::memalloc_heap_track_sampled_invokes_cpython`). Such a call
    /// breaks the contract of the OBJ domain; CPython's own allocator would
    /// crash without a thread state, so `fake_*` serve this one from libc.
    /// Runs in a child process: a regression crashes.
    #[cfg(Py_3_12)]
    #[test]
    fn hooks_pass_through_threads_without_a_thread_state() {
        if !in_child_process(
            "memory::alloc::tests::hooks_pass_through_threads_without_a_thread_state",
            &[],
        ) {
            return;
        }
        let _guard = lock();
        Python::attach(|py| {
            let _cleanup = Cleanup::with_fake_obj_allocator(py);
            memalloc_start(py, 128, 0, true).unwrap();
            // SAFETY (the blocks): the GIL is held, and each block is freed
            // once, with the allocator that allocated it.
            let tracked = unsafe { ffi::PyObject_Malloc(1000) };
            assert!(heap::memalloc_heap_is_tracked(py, tracked));
            unsafe { ffi::PyObject_Free(tracked) };
            assert!(!heap::memalloc_heap_is_tracked(py, tracked));

            // A thread without a thread state, while this one holds the GIL.
            let detached = |f: fn(usize) -> usize, block: usize| {
                std::thread::spawn(move || {
                    LIBC.set(true);
                    f(block)
                })
                .join()
                .unwrap()
            };
            let block = detached(|_| unsafe { ffi::PyObject_Malloc(1000) } as usize, 0);
            assert_ne!(block, 0);
            assert!(!heap::memalloc_heap_is_tracked(py, block as *mut c_void));
            detached(
                |block| {
                    unsafe { ffi::PyObject_Free(block as *mut c_void) };
                    0
                },
                block,
            );
            take_samples();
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
