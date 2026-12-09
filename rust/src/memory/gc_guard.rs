//! Temporarily disabling the garbage collector.

use std::ffi::c_int;
use std::marker::PhantomData;

/// Disables the GC while it lives, and re-enables it on drop if it was enabled
/// before. A collection runs arbitrary Python code, which can re-enter the
/// allocator hooks or free what they are working on.
///
/// `!Send`: it must be dropped with the GIL held, on the thread that created
/// it.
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
        // SAFETY: the caller holds the GIL. It only sets the interpreter's
        // GC state flag, and returns the previous one.
        let was_enabled = unsafe { pyo3::ffi::PyGC_Disable() };
        Self {
            was_enabled,
            _not_send: PhantomData,
        }
    }
}

impl Drop for PyGcTempDisableGuard {
    fn drop(&mut self) {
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
