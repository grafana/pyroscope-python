//! Per-thread reentrancy protection for the allocator hook. Port of `_memalloc_reentrant.h`.

use core::cell::Cell;

thread_local! {
    /// True while the malloc hook is tracking an allocation on this thread. Prevents reentrant
    /// heap tracking, which would corrupt the heap tracker's data structures, and detects
    /// reentrant calls with the `assert-on-reentry` feature.
    ///
    /// `const` initialization without a destructor: accessing it never allocates or registers
    /// a TLS destructor.
    static ON_THREAD: Cell<bool> = const { Cell::new(false) };
}

/// Whether the malloc hook is tracking an allocation on this thread.
#[cfg(feature = "assert-on-reentry")]
pub(crate) fn on_thread() -> bool {
    ON_THREAD.with(Cell::get)
}

/// Sets [`ON_THREAD`] while held. Acquisition fails when the flag is already set (a reentrant
/// call): callers then skip heap tracking. With `assert-on-reentry` it aborts instead.
pub(crate) struct ReentrantGuard(());

impl ReentrantGuard {
    pub(crate) fn acquire() -> Option<Self> {
        if ON_THREAD.with(|on| on.replace(true)) {
            #[cfg(feature = "assert-on-reentry")]
            abort_reentry("malloc -> malloc");
            #[cfg(not(feature = "assert-on-reentry"))]
            return None;
        }
        Some(Self(()))
    }
}

impl Drop for ReentrantGuard {
    fn drop(&mut self) {
        // Only an acquired guard exists, so it owns the flag.
        ON_THREAD.with(|on| on.set(false));
    }
}

/// Writes `[memalloc] FATAL: reentrant allocator hook detected: <what>` with `write(2)` and
/// aborts, without allocating.
#[cfg(feature = "assert-on-reentry")]
pub(crate) fn abort_reentry(what: &str) -> ! {
    use std::io::Write;
    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_all(b"[memalloc] FATAL: reentrant allocator hook detected: ");
    let _ = stderr.write_all(what.as_bytes());
    let _ = stderr.write_all(b"\n");
    std::process::abort()
}

// With the feature, a nested acquisition aborts.
#[cfg(all(test, not(feature = "assert-on-reentry")))]
mod tests {
    use super::*;

    #[test]
    fn nested_acquisition_fails_and_release_restores() {
        let outer = ReentrantGuard::acquire().expect("first acquisition");
        assert!(ReentrantGuard::acquire().is_none());
        drop(outer);
        let again = ReentrantGuard::acquire().expect("released by the outer guard");
        drop(again);
        // Each thread has its own flag.
        let _held = ReentrantGuard::acquire().unwrap();
        std::thread::spawn(|| assert!(ReentrantGuard::acquire().is_some()))
            .join()
            .unwrap();
    }
}
