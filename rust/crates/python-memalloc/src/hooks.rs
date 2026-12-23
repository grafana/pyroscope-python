//! Allocator hooks for CPython's object and memory domains.
//!
//! The hooks are process-wide. CPython calls them only from attached threads, but interpreters
//! with their own GIL call them at the same time, also while they are installed or uninstalled.
//! The allocator that they forward to is therefore replaced as a whole, never modified in place.

use crate::with_profiler;
use pyo3::Python;
use pyo3::ffi::{PyMem_GetAllocator, PyMem_SetAllocator, PyMemAllocatorDomain, PyMemAllocatorEx};
use std::ffi::c_void;
use std::ptr::{fn_addr_eq, null_mut};
use std::sync::atomic::{
    AtomicPtr,
    Ordering::{Acquire, Release},
    fence,
};

/// Wraps the allocators of `PyObject_Malloc` and, with `mem_domain`, `PyMem_Malloc`.
pub fn install(py: Python<'_>, mem_domain: bool) {
    for domain in domains(mem_domain) {
        domain.install(py);
    }
}

/// Undoes [`install`]. `mem_domain` must be what `install` was given.
pub fn uninstall(py: Python<'_>, mem_domain: bool) {
    for domain in domains(mem_domain) {
        domain.uninstall(py);
    }
}

/// The domains by index, which is also the generic argument of their hooks.
static DOMAINS: [Domain; 2] = [
    Domain::new::<0>(PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ),
    Domain::new::<1>(PyMemAllocatorDomain::PYMEM_DOMAIN_MEM),
];

fn domains(mem_domain: bool) -> &'static [Domain] {
    &DOMAINS[..if mem_domain { 2 } else { 1 }]
}

static NO_ALLOCATOR: Allocator = Allocator(PyMemAllocatorEx {
    ctx: null_mut(),
    malloc: None,
    calloc: None,
    realloc: None,
    free: None,
});

struct Allocator(PyMemAllocatorEx);

// SAFETY: the struct is not modified, and the context is only passed on to the allocator.
unsafe impl Sync for Allocator {}

struct Domain {
    domain: PyMemAllocatorDomain,
    /// Without a context.
    hooks: Allocator,
    /// The allocator that the hooks forward to. It is never freed, because another interpreter
    /// can still be in a hook when it is replaced.
    original: AtomicPtr<Allocator>,
}

impl Domain {
    const fn new<const INDEX: usize>(domain: PyMemAllocatorDomain) -> Self {
        Self {
            domain,
            hooks: Allocator(PyMemAllocatorEx {
                ctx: null_mut(),
                malloc: Some(malloc::<INDEX>),
                calloc: Some(calloc::<INDEX>),
                realloc: Some(realloc::<INDEX>),
                free: Some(free::<INDEX>),
            }),
            original: AtomicPtr::new((&raw const NO_ALLOCATOR).cast_mut()),
        }
    }

    fn install(&self, _attached: Python<'_>) {
        let mut current = NO_ALLOCATOR.0;
        // SAFETY: the thread is attached.
        unsafe { PyMem_GetAllocator(self.domain, &mut current) };
        // Another tool, such as tracemalloc, may have wrapped the hooks while they were
        // installed and put them back after `uninstall`. They must not forward to themselves.
        if !self.is_hooked(&current) {
            let original = Box::leak(Box::new(Allocator(current)));
            self.original.store(original, Release);
            // Other interpreters must see it before they see the hooks, which CPython stores
            // without any ordering.
            fence(Release);
        }
        // CPython replaces the context and the functions one after the other. An interpreter
        // with its own GIL can call the old function with the new context or the other way
        // round, so the context stays the same.
        let mut hooks = PyMemAllocatorEx {
            ctx: current.ctx,
            ..self.hooks.0
        };
        // SAFETY: the thread is attached, and the hooks forward to the current allocator.
        unsafe { PyMem_SetAllocator(self.domain, &mut hooks) };
    }

    fn is_hooked(&self, current: &PyMemAllocatorEx) -> bool {
        matches!((current.malloc, self.hooks.0.malloc), (Some(a), Some(b)) if fn_addr_eq(a, b))
    }

    fn uninstall(&self, _attached: Python<'_>) {
        // `original` stays set: another tool may still hold the hooks and put them back.
        let mut original = *self.original();
        // SAFETY: the thread is attached.
        unsafe { PyMem_SetAllocator(self.domain, &mut original) }
    }

    #[inline]
    fn original(&self) -> &'static PyMemAllocatorEx {
        // SAFETY: the pointer is always to an allocator that is never freed.
        unsafe { &(*self.original.load(Acquire)).0 }
    }
}

extern "C" fn malloc<const DOMAIN: usize>(_: *mut c_void, size: usize) -> *mut c_void {
    let original = DOMAINS[DOMAIN].original();
    let Some(malloc) = original.malloc else {
        return null_mut();
    };
    let new = malloc(original.ctx, size);
    allocated(new, size);
    new
}

extern "C" fn calloc<const DOMAIN: usize>(
    _: *mut c_void,
    count: usize,
    size: usize,
) -> *mut c_void {
    let original = DOMAINS[DOMAIN].original();
    let Some(calloc) = original.calloc else {
        return null_mut();
    };
    let new = calloc(original.ctx, count, size);
    // CPython has checked that the product does not overflow.
    allocated(new, count * size);
    new
}

extern "C" fn realloc<const DOMAIN: usize>(
    _: *mut c_void,
    old: *mut c_void,
    size: usize,
) -> *mut c_void {
    let original = DOMAINS[DOMAIN].original();
    let Some(realloc) = original.realloc else {
        return null_mut();
    };
    let new = realloc(original.ctx, old, size);
    // A failed `realloc` keeps the old block. A successful one can return the same address.
    if !new.is_null() {
        freed(old);
    }
    allocated(new, size);
    new
}

extern "C" fn free<const DOMAIN: usize>(_: *mut c_void, old: *mut c_void) {
    // Before the block is freed, because the address can be reused right after.
    freed(old);
    let original = DOMAINS[DOMAIN].original();
    if let Some(free) = original.free {
        free(original.ctx, old);
    }
}

#[inline]
fn allocated(new: *mut c_void, size: usize) {
    if !new.is_null() {
        with_profiler(|py, profiler| profiler.allocated(py, new.addr(), size));
    }
}

#[inline]
fn freed(old: *mut c_void) {
    if !old.is_null() {
        with_profiler(|_, profiler| profiler.freed(old.addr()));
    }
}
