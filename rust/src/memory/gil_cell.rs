//! State that the allocator hooks share, protected by the GIL.
//!
//! dd keeps such state in plain globals (`heap_tracker_t::instance` and the
//! tracker it points to) and relies on the GIL alone: the `PYMEM_DOMAIN_OBJ`
//! and `PYMEM_DOMAIN_MEM` allocators are only called with the GIL held, so the
//! hooks never run concurrently, and there is no lock on the hot path. Debug
//! builds check the critical sections with `memalloc_gil_debug_check_t` /
//! `memalloc_gil_debug_guard_t` (`_memalloc_debug.h`): the GIL is held, and
//! no critical section starts while another one is running.
//!
//! [`GilCell`] is that, for Rust: the value is only reachable inside
//! [`GilCell::with`], which hands out a `&mut` for the duration of a closure.
//! The caller promises that it holds the GIL and that the closure does nothing
//! that could enter another critical section on the same cell, i.e. nothing
//! that can call back into the allocator hooks (an allocation or free with the
//! Python allocator, a Python API call that can run Python code or the garbage
//! collector) or release the GIL. That is dd's `_no_cpython` contract. Work
//! that may call into CPython (`_invokes_cpython`) runs between critical
//! sections, without any reference into the cell, and the next critical
//! section looks the state up again, as dd re-checks `instance`.
//!
//! Allocations by Rust code go to libc `malloc` (the crate has no
//! `#[global_allocator]`), not to the Python allocator, so they do not call
//! the hooks and are fine inside a critical section.
//!
//! Debug builds keep dd's checks: [`GilCell::with`] asserts that the GIL is
//! held and that no other critical section on the cell is running. A failed
//! check panics, which aborts when it happens inside an allocator hook, as
//! dd's `assert` does.

use std::cell::UnsafeCell;

/// A value accessed only with the GIL held; see the module docs.
pub(crate) struct GilCell<T> {
    value: UnsafeCell<T>,
    /// dd's `memalloc_gil_debug_check_t::acquired`: a critical section is
    /// running.
    #[cfg(debug_assertions)]
    acquired: std::cell::Cell<bool>,
}

// SAFETY: the value is only accessed through `with`, whose callers hold the
// GIL. The GIL serializes those accesses, and hands the value from thread to
// thread with the synchronization of its release and acquisition. `T: Send`
// because the value is used from whichever thread holds the GIL.
unsafe impl<T: Send> Sync for GilCell<T> {}

impl<T> GilCell<T> {
    pub(crate) const fn new(value: T) -> Self {
        Self {
            value: UnsafeCell::new(value),
            #[cfg(debug_assertions)]
            acquired: std::cell::Cell::new(false),
        }
    }

    /// Runs `f` with exclusive access to the value: one critical section.
    ///
    /// # Safety
    ///
    /// - The calling thread holds the GIL until `with` returns.
    /// - `f` neither releases the GIL nor does anything that could enter a
    ///   critical section of this cell before it returns (see the module docs):
    ///   no allocation or free with the Python allocator and no Python API that
    ///   can run Python code or the garbage collector.
    ///
    /// Debug builds check both and panic when either does not hold.
    #[inline]
    pub(crate) unsafe fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        #[cfg(debug_assertions)]
        let _section = DebugSection::enter(self);
        // SAFETY: the caller holds the GIL and `f` does not enter another
        // critical section, so this is the only reference to the value until
        // `f` returns. `f` cannot keep it: `R` does not borrow from it.
        f(unsafe { &mut *self.value.get() })
    }
}

/// dd's `memalloc_gil_debug_guard_t`: marks a critical section in debug
/// builds.
#[cfg(debug_assertions)]
struct DebugSection<'a> {
    acquired: &'a std::cell::Cell<bool>,
}

#[cfg(debug_assertions)]
impl<'a> DebugSection<'a> {
    fn enter<T>(cell: &'a GilCell<T>) -> Self {
        // SAFETY: PyGILState_Check only reads this thread's state. A failed
        // check means the caller broke `with`'s contract.
        assert!(
            unsafe { pyo3::ffi::PyGILState_Check() } != 0,
            "GIL-protected state accessed without the GIL"
        );
        assert!(
            !cell.acquired.replace(true),
            "GIL-protected state accessed from inside one of its critical sections"
        );
        Self {
            acquired: &cell.acquired,
        }
    }
}

#[cfg(debug_assertions)]
impl Drop for DebugSection<'_> {
    fn drop(&mut self) {
        debug_assert!(self.acquired.get());
        self.acquired.set(false);
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use pyo3::prelude::*;

    #[test]
    fn with_gives_exclusive_access_in_turn() {
        static CELL: GilCell<Vec<u32>> = GilCell::new(Vec::new());
        Python::attach(|_| {
            // SAFETY (here and below): the GIL is held, and the closures only
            // use Rust allocations.
            unsafe { CELL.with(|v| v.push(1)) };
            unsafe { CELL.with(|v| v.push(2)) };
            assert_eq!(unsafe { CELL.with(|v| v.clone()) }, [1, 2]);
        });
        // Another thread, once it holds the GIL, sees the same value.
        std::thread::spawn(|| {
            Python::attach(|_| {
                assert_eq!(unsafe { CELL.with(|v| v.len()) }, 2);
            })
        })
        .join()
        .unwrap();
    }

    #[cfg(debug_assertions)]
    #[test]
    fn debug_builds_reject_nested_critical_sections() {
        static CELL: GilCell<u32> = GilCell::new(0);
        Python::attach(|_| {
            let nested = std::panic::catch_unwind(|| {
                // SAFETY: this breaks the contract on purpose; the debug check
                // panics before the second `&mut` is created.
                unsafe { CELL.with(|_| CELL.with(|_| ())) }
            });
            assert!(nested.is_err());
            // The section was left on unwinding: the cell is usable again.
            assert_eq!(unsafe { CELL.with(|v| *v) }, 0);
        });
    }

    #[cfg(debug_assertions)]
    #[test]
    fn debug_builds_reject_access_without_the_gil() {
        static CELL: GilCell<u32> = GilCell::new(0);
        Python::initialize();
        let detached = std::thread::spawn(|| {
            std::panic::catch_unwind(|| {
                // SAFETY: this breaks the contract on purpose; the debug check
                // panics before the `&mut` is created.
                unsafe { CELL.with(|_| ()) }
            })
        })
        .join()
        .unwrap();
        assert!(detached.is_err());
    }
}
