//! Per-thread reentrancy guard for the allocator hooks.
//!
//! The flag is set while an allocator hook runs on this thread. A nested hook
//! call then skips heap tracking, which would corrupt the tracker; assert
//! builds abort instead, and their free hook also aborts on a free from inside
//! the malloc hook.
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
/// reentrant call), and the caller skips heap tracking. Assert builds
/// (`PYROSCOPE_MEMALLOC_ASSERT_ON_REENTRY=1`, see `rust/build.rs`) abort
/// instead. Only a guard that set the flag exists, so dropping one always
/// clears it.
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
            if cfg!(memalloc_assert_on_reentry) {
                abort_malloc_reentry();
            }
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

/// Runs inside an allocator hook, so only `write(2)` and `abort`: no
/// formatting, no panic.
#[cold]
fn abort_malloc_reentry() -> ! {
    abort_reentry(b"[memalloc] FATAL: reentrant allocator hook detected: malloc -> malloc\n")
}

/// The free hook ran while the malloc hook was running on this thread. Assert
/// builds only.
#[cold]
pub(super) fn abort_free_reentry() -> ! {
    abort_reentry(b"[memalloc] FATAL: reentrant allocator hook detected: malloc -> free\n")
}

fn abort_reentry(msg: &[u8]) -> ! {
    // SAFETY: `msg` is valid for `msg.len()` bytes.
    let _ = unsafe { libc::write(libc::STDERR_FILENO, msg.as_ptr().cast(), msg.len()) };
    std::process::abort()
}

/// Whether an allocator hook is running on the calling thread.
#[inline]
pub(super) fn memalloc_on_thread() -> bool {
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
    #[cfg_attr(
        memalloc_assert_on_reentry,
        ignore = "a nested acquire aborts in assert builds, see nested_acquire_aborts_in_assert_builds"
    )]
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

    /// Assert builds abort on a nested acquire. The nested acquire runs in a
    /// child process running only this test.
    #[cfg(memalloc_assert_on_reentry)]
    #[test]
    fn nested_acquire_aborts_in_assert_builds() {
        use std::os::unix::process::ExitStatusExt;

        const CHILD: &str = "PYROSCOPE_TEST_REENTRANT_ABORT_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let _outer = ReentrantGuard::acquire();
            let _inner = ReentrantGuard::acquire();
            unreachable!("the nested acquire returned");
        }

        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "memory::reentrant::tests::nested_acquire_aborts_in_assert_builds",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert_eq!(out.status.signal(), Some(libc::SIGABRT), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            "[memalloc] FATAL: reentrant allocator hook detected: malloc -> malloc\n",
            "{out:?}"
        );
    }
}
