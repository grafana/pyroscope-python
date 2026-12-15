use std::cell::UnsafeCell;

use pyo3::Python;

pub(crate) struct GilCell<T> {
    value: UnsafeCell<T>,
    #[cfg(debug_assertions)]
    acquired: std::cell::Cell<bool>,
}

unsafe impl<T: Send> Sync for GilCell<T> {}

impl<T> GilCell<T> {
    pub(crate) const fn new(value: T) -> Self {
        Self {
            value: UnsafeCell::new(value),
            #[cfg(debug_assertions)]
            acquired: std::cell::Cell::new(false),
        }
    }

    #[inline]
    pub(crate) unsafe fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        #[cfg(debug_assertions)]
        let _section = DebugSection::enter(self);
        f(unsafe { &mut *self.value.get() })
    }
}

impl<T: Copy> GilCell<T> {
    #[inline]
    pub(crate) fn get(&self, _py: Python<'_>) -> T {
        unsafe { self.with(|value| *value) }
    }

    #[inline]
    pub(crate) fn set(&self, _py: Python<'_>, value: T) {
        unsafe { self.with(|slot| *slot = value) }
    }
}

#[cfg(debug_assertions)]
struct DebugSection<'a> {
    acquired: &'a std::cell::Cell<bool>,
}

#[cfg(debug_assertions)]
impl<'a> DebugSection<'a> {
    fn enter<T>(cell: &'a GilCell<T>) -> Self {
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
            unsafe { CELL.with(|v| v.push(1)) };
            unsafe { CELL.with(|v| v.push(2)) };
            assert_eq!(unsafe { CELL.with(|v| v.clone()) }, [1, 2]);
        });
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
            assert_eq!(unsafe { CELL.with(|v| *v) }, 2);
        });
    }

    #[cfg(debug_assertions)]
    #[test]
    fn debug_builds_reject_nested_critical_sections() {
        static CELL: GilCell<u32> = GilCell::new(0);
        Python::attach(|_| {
            let nested = std::panic::catch_unwind(|| unsafe { CELL.with(|_| CELL.with(|_| ())) });
            assert!(nested.is_err());
            assert_eq!(unsafe { CELL.with(|v| *v) }, 0);
        });
    }

    #[cfg(debug_assertions)]
    #[test]
    fn debug_builds_reject_access_without_the_gil() {
        static CELL: GilCell<u32> = GilCell::new(0);
        Python::initialize();
        let detached =
            std::thread::spawn(|| std::panic::catch_unwind(|| unsafe { CELL.with(|_| ()) }))
                .join()
                .unwrap();
        assert!(detached.is_err());
    }
}
