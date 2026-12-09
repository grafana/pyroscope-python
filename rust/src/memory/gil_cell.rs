//! State that the allocator hooks share, protected by the GIL.
//!
//! The `PYMEM_DOMAIN_OBJ` and `PYMEM_DOMAIN_MEM` allocators are only called
//! with the GIL held, so the GIL alone protects the hooks' state, with no lock
//! on the hot path. From 3.12 a subinterpreter can have its own GIL (PEP 684)
//! and run the same hooks in parallel, so "the GIL" here is the *profiled
//! GIL*, the GIL of the interpreter that started the memory profiler: the
//! hooks only enter a critical section after checking that the calling thread
//! holds it, and everything else holds a [`Python`] token of that interpreter
//! (see [`super::alloc`]). That one lock serializes every access.
//!
//! The value of a [`GilCell`] is only reachable inside [`GilCell::with`],
//! which hands out a `&mut` for the duration of a closure. The caller promises
//! that it holds the GIL and that the closure does nothing that could enter
//! another critical section on the same cell: no allocation or free with the
//! Python allocator, no Python API call that can run Python code or the
//! garbage collector, no GIL release. That is the `_no_cpython` contract. Work
//! that may call into CPython (`_invokes_cpython`) runs between critical
//! sections, without a reference into the cell, and the next section looks the
//! state up again. Rust allocations go to libc `malloc` (the crate has no
//! `#[global_allocator]`), so they are fine inside a critical section.
//!
//! Debug builds assert in [`GilCell::with`] that the GIL is held and that no
//! other critical section on the cell is running; inside an allocator hook the
//! panic aborts. The GIL check is `PyGILState_Check`, which does not know
//! which GIL, and always passes once a subinterpreter has been created.
//!
//! [`GilCell::with`] stays `unsafe` for a caller with a [`Python`] token: the
//! token proves the GIL, not the rest of the contract. A function that takes
//! the token and runs a fixed `_no_cpython` closure can be safe, as the heap
//! tracker's init, deinit and export are, and as [`GilCell::get`] and
//! [`GilCell::set`] are for `Copy` values. The allocator hooks hold the GIL
//! without a token and use `with`.

use std::cell::UnsafeCell;

use pyo3::Python;

/// A value accessed only with the GIL held; see the module docs.
pub(crate) struct GilCell<T> {
    value: UnsafeCell<T>,
    /// A critical section is running.
    #[cfg(debug_assertions)]
    acquired: std::cell::Cell<bool>,
}

// SAFETY: the value is only accessed through `with`, whose callers hold the
// profiled GIL: one lock, which serializes the accesses and hands the value
// from thread to thread. `T: Send`: whichever thread holds that GIL uses it.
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
    /// - The calling thread holds the profiled GIL (see the module docs) until
    ///   `with` returns.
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

impl<T: Copy> GilCell<T> {
    /// The value. The token proves that the GIL is held.
    #[inline]
    pub(crate) fn get(&self, _py: Python<'_>) -> T {
        // SAFETY: the token proves that the GIL is held, and copying a `Copy`
        // value runs no other code.
        unsafe { self.with(|value| *value) }
    }

    /// Replaces the value. The token proves that the GIL is held.
    #[inline]
    pub(crate) fn set(&self, _py: Python<'_>, value: T) {
        // SAFETY: as in `get`; a `Copy` value has no destructor to run.
        unsafe { self.with(|slot| *slot = value) }
    }
}

/// Marks a critical section in debug builds.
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

    #[test]
    fn get_and_set_copy_the_value_in_and_out() {
        static CELL: GilCell<u32> = GilCell::new(1);
        Python::attach(|py| {
            assert_eq!(CELL.get(py), 1);
            CELL.set(py, 2);
            assert_eq!(CELL.get(py), 2);
            // SAFETY: the GIL is held; the closure only copies the value.
            assert_eq!(unsafe { CELL.with(|v| *v) }, 2);
        });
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
