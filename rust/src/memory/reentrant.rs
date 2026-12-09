//! Per-thread reentrancy guard for the allocator hooks.
//!
//! The flag is set while an allocator hook runs on this thread. A nested hook
//! call then skips heap tracking, which would corrupt the tracker.
//!
//! The `thread_local!` is const-initialised and holds a `Cell<bool>`, which
//! has no destructor, so std makes it a plain `#[thread_local]` static: no lazy
//! initialisation, no TLS destructor, and no destroyed state in which an access
//! panics. The hooks can run on any thread, also during thread teardown.
//!
//! The cdylib gets the general-dynamic TLS model (rustc's default; LLVM emits
//! its local-dynamic form), which is correct for a `dlopen`ed library. On glibc
//! the first access on a thread can allocate the library's TLS block with libc
//! `malloc`, so the flag must not be touched from a signal handler.

use std::cell::Cell;
use std::marker::PhantomData;

thread_local! {
    static MEMALLOC_ON_THREAD: Cell<bool> = const { Cell::new(false) };
}

/// Holds this thread's flag; dropping the guard clears it.
///
/// [`ReentrantGuard::acquire`] returns `None` if the flag is already set (a
/// reentrant call), and the caller skips heap tracking. Only a guard that set
/// the flag exists, so dropping one always clears it.
///
/// Bind the guard to a named variable (`let Some(_guard) = ... else`):
/// binding it to `_` drops it, and clears the flag, immediately. It is
/// `!Send`: dropped on another thread, it would clear that thread's flag.
#[must_use = "dropping the guard clears the flag again"]
pub(crate) struct ReentrantGuard {
    _not_send: PhantomData<*const ()>,
}

impl ReentrantGuard {
    #[inline]
    pub(crate) fn acquire() -> Option<Self> {
        if MEMALLOC_ON_THREAD.replace(true) {
            // Already set: the flag belongs to the outer guard on this thread.
            return None;
        }
        Some(Self {
            _not_send: PhantomData,
        })
    }
}

impl Drop for ReentrantGuard {
    #[inline]
    fn drop(&mut self) {
        MEMALLOC_ON_THREAD.set(false);
    }
}

/// Whether an allocator hook is running on the calling thread.
#[cfg(test)]
fn memalloc_on_thread() -> bool {
    MEMALLOC_ON_THREAD.get()
}

#[cfg(test)]
mod tests {
    use super::*;

    // libtest runs every test on a fresh thread, so each starts with the flag
    // clear; the tests assert that rather than rely on it.

    #[test]
    fn acquire_sets_the_flag_and_drop_clears_it() {
        assert!(!memalloc_on_thread());
        let guard = ReentrantGuard::acquire().expect("the flag is clear, so the guard acquires");
        assert!(memalloc_on_thread());
        drop(guard);
        assert!(!memalloc_on_thread());

        let again = ReentrantGuard::acquire().expect("released, so it acquires again");
        assert!(memalloc_on_thread());
        drop(again);
        assert!(!memalloc_on_thread());
    }

    #[test]
    fn nested_acquire_does_not_acquire_or_release() {
        assert!(!memalloc_on_thread());
        let outer = ReentrantGuard::acquire().expect("the flag is clear, so the guard acquires");

        assert!(ReentrantGuard::acquire().is_none());
        assert!(
            memalloc_on_thread(),
            "a failed acquire must not release the outer guard's flag"
        );

        drop(outer);
        assert!(!memalloc_on_thread(), "the owner releases the flag");
    }

    #[test]
    fn flag_is_per_thread() {
        assert!(!memalloc_on_thread());
        let guard = ReentrantGuard::acquire().expect("the flag is clear, so the guard acquires");

        std::thread::spawn(|| {
            assert!(
                !memalloc_on_thread(),
                "a new thread starts with the flag clear"
            );
            let guard = ReentrantGuard::acquire()
                .expect("another thread's guard does not block this thread");
            assert!(memalloc_on_thread());
            drop(guard);
            assert!(!memalloc_on_thread());
        })
        .join()
        .unwrap();

        assert!(
            memalloc_on_thread(),
            "another thread's release does not clear this thread's flag"
        );
        drop(guard);
        assert!(!memalloc_on_thread());
    }
}
