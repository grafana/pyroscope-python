//! Port of dd's `_memalloc_gc_guard.hpp`.

use std::ffi::c_int;
use std::marker::PhantomData;

/// RAII guard for temporarily disabling Python's garbage collector (dd's
/// `pygc_temp_disable_guard_t`). Disables the GC when created and re-enables it
/// when dropped, if it was enabled before.
///
/// This is useful for preventing GC from running during critical sections
/// where we're manipulating memory allocations, as GC can trigger arbitrary
/// Python code which could cause reentrancy issues or use-after-free bugs.
///
/// `PyGC_Disable` / `PyGC_Enable` exist from Python 3.10. The calling code
/// decides when to use the guard based on the Python version: the heap tracker
/// only needs it before 3.12.
///
/// Like dd's guard it is neither `Clone` nor `Copy`, and it is `!Send`: it
/// must be dropped with the GIL held, on the thread that created it.
#[must_use = "dropping the guard re-enables the GC at once"]
pub(crate) struct PyGcTempDisableGuard {
    was_enabled: c_int,
    _not_send: PhantomData<*const ()>,
}

impl PyGcTempDisableGuard {
    /// # Safety
    ///
    /// The calling thread holds the GIL, here and where the guard is dropped.
    pub(crate) unsafe fn new() -> Self {
        // PyGC_Disable() returns the previous state (1 if enabled, 0 if
        // disabled).
        // SAFETY: the caller holds the GIL. It only sets the interpreter's
        // GC state flag.
        let was_enabled = unsafe { pyo3::ffi::PyGC_Disable() };
        Self {
            was_enabled,
            _not_send: PhantomData,
        }
    }
}

impl Drop for PyGcTempDisableGuard {
    fn drop(&mut self) {
        // Only re-enable if it was previously enabled.
        if self.was_enabled != 0 {
            // SAFETY: the creator holds the GIL where the guard is dropped (see
            // `new`). It only sets the flag; it does not start a collection.
            unsafe { pyo3::ffi::PyGC_Enable() };
        }
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use pyo3::prelude::*;

    fn gc_enabled(py: Python<'_>) -> bool {
        py.import("gc")
            .unwrap()
            .call_method0("isenabled")
            .unwrap()
            .extract()
            .unwrap()
    }

    #[test]
    fn disables_the_gc_and_restores_its_state() {
        // The heap tracker tests check the GC state too.
        let _guard = super::super::cpython_tests::lock();
        Python::attach(|py| {
            let gc = py.import("gc").unwrap();
            let initially = gc_enabled(py);
            for enabled in [true, false] {
                gc.call_method0(if enabled { "enable" } else { "disable" })
                    .unwrap();
                {
                    // SAFETY: the GIL is held until the guard is dropped.
                    let _outer = unsafe { PyGcTempDisableGuard::new() };
                    assert!(!gc_enabled(py));
                    {
                        // Nested: the inner guard saw it disabled and keeps it
                        // so.
                        let _inner = unsafe { PyGcTempDisableGuard::new() };
                        assert!(!gc_enabled(py));
                    }
                    assert!(!gc_enabled(py));
                }
                assert_eq!(gc_enabled(py), enabled);
            }
            gc.call_method0(if initially { "enable" } else { "disable" })
                .unwrap();
        });
    }
}
