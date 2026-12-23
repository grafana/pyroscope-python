//! Allocator hooks for CPython's object and memory domains.
//!
//! CPython calls the allocators of both domains only from an attached thread. The hooks rely on
//! that instead of taking a lock.

use crate::with_profiler;
use pyo3::Python;
use pyo3::ffi::{PyMem_GetAllocator, PyMem_SetAllocator, PyMemAllocatorDomain, PyMemAllocatorEx};
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::ptr::null_mut;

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

fn domains(mem_domain: bool) -> &'static [Domain] {
    static DOMAINS: [Domain; 2] = [
        Domain::new(PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ),
        Domain::new(PyMemAllocatorDomain::PYMEM_DOMAIN_MEM),
    ];
    &DOMAINS[..if mem_domain { 2 } else { 1 }]
}

const NO_ALLOCATOR: PyMemAllocatorEx = PyMemAllocatorEx {
    ctx: null_mut(),
    malloc: None,
    calloc: None,
    realloc: None,
    free: None,
};

/// The hooks' context: a domain and the allocator that its hooks forward to.
struct Domain {
    domain: PyMemAllocatorDomain,
    original: UnsafeCell<PyMemAllocatorEx>,
}

// SAFETY: `original` is only accessed by attached threads.
unsafe impl Sync for Domain {}

impl Domain {
    const fn new(domain: PyMemAllocatorDomain) -> Self {
        Self {
            domain,
            original: UnsafeCell::new(NO_ALLOCATOR),
        }
    }

    fn install(&'static self, _attached: Python<'_>) {
        let mut hooks = PyMemAllocatorEx {
            ctx: (&raw const *self).cast_mut().cast(),
            malloc: Some(malloc),
            calloc: Some(calloc),
            realloc: Some(realloc),
            free: Some(free),
        };
        let mut current = NO_ALLOCATOR;
        // SAFETY: the thread is attached, and no hook runs until `PyMem_SetAllocator`.
        unsafe {
            PyMem_GetAllocator(self.domain, &mut current);
            // Another tool, such as tracemalloc, may have wrapped the hooks while they were
            // installed and put them back after `uninstall`. They must not forward to themselves.
            if current.ctx != hooks.ctx {
                *self.original.get() = current;
            }
            PyMem_SetAllocator(self.domain, &mut hooks);
        }
    }

    fn uninstall(&self, _attached: Python<'_>) {
        // `original` stays set: a call may be in progress on a thread that detached inside of the
        // original allocator, and another tool may still hold the hooks.
        // SAFETY: the thread is attached.
        unsafe { PyMem_SetAllocator(self.domain, self.original.get()) }
    }
}

/// # Safety
/// `ctx` must be the context of the hooks, and the calling thread attached.
unsafe fn original(ctx: *mut c_void) -> PyMemAllocatorEx {
    unsafe { *(*ctx.cast::<Domain>()).original.get() }
}

extern "C" fn malloc(ctx: *mut c_void, size: usize) -> *mut c_void {
    // SAFETY: CPython passes the context of these hooks and calls them attached.
    let original = unsafe { original(ctx) };
    let Some(malloc) = original.malloc else {
        return null_mut();
    };
    let new = malloc(original.ctx, size);
    allocated(new, size);
    new
}

extern "C" fn calloc(ctx: *mut c_void, count: usize, size: usize) -> *mut c_void {
    // SAFETY: CPython passes the context of these hooks and calls them attached.
    let original = unsafe { original(ctx) };
    let Some(calloc) = original.calloc else {
        return null_mut();
    };
    let new = calloc(original.ctx, count, size);
    // CPython has checked that the product does not overflow.
    allocated(new, count * size);
    new
}

extern "C" fn realloc(ctx: *mut c_void, old: *mut c_void, size: usize) -> *mut c_void {
    // SAFETY: CPython passes the context of these hooks and calls them attached.
    let original = unsafe { original(ctx) };
    let Some(realloc) = original.realloc else {
        return null_mut();
    };
    let new = realloc(original.ctx, old, size);
    // A failed `realloc` keeps the old block, but `realloc(old, 0)` may free it and return null.
    if !new.is_null() || size == 0 {
        freed(old);
    }
    allocated(new, size);
    new
}

extern "C" fn free(ctx: *mut c_void, old: *mut c_void) {
    // SAFETY: CPython passes the context of these hooks and calls them attached.
    let original = unsafe { original(ctx) };
    let Some(free) = original.free else {
        return;
    };
    // The address can be reused as soon as it is free.
    freed(old);
    free(original.ctx, old);
}

#[inline]
fn allocated(new: *mut c_void, size: usize) {
    if !new.is_null() {
        // SAFETY: CPython calls the hooks attached.
        let py = unsafe { Python::assume_attached() };
        with_profiler(py, |profiler| profiler.allocated(py, new.addr(), size));
    }
}

#[inline]
fn freed(old: *mut c_void) {
    if !old.is_null() {
        // SAFETY: CPython calls the hooks attached.
        let py = unsafe { Python::assume_attached() };
        with_profiler(py, |profiler| profiler.freed(old.addr()));
    }
}
