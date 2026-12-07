//! Per-thread reentrancy guard for the allocator hooks.
//!
//! Port of dd's `_memalloc_reentrant.{h,cpp}`: the thread-local
//! `_MEMALLOC_ON_THREAD` flag and the RAII `memalloc_reentrant_guard_t`. The
//! flag is true while the allocator hook is running on this thread. It is
//! used to prevent reentrant heap tracking (which would corrupt the heap
//! tracker's data structures) and to detect reentrant calls in assert builds.
//!
//! The C++ that is not ported yet reaches it through the `extern "C"`
//! functions at the end of this file (declared in
//! `rust/include/pyroscope_ffi.h`; `dd-trace-py/pyroscope/ReentrantGuard.h`
//! wraps them in dd's `memalloc_reentrant_guard_t`).
//!
//! # Thread-local storage
//!
//! dd pins the C++ flag to the global-dynamic TLS model: the most general
//! model, always correct (if not always the fastest) for a library that an
//! executable `dlopen`s, as the interpreter does with `pyroscope._native`.
//! The toolchain picks it for a shared library anyway, but dd was bitten by
//! TLS model issues before and declares it explicitly. Stable Rust has no
//! per-variable TLS model: rustc requests the target's default, which is
//! global-dynamic on Linux, and nothing in this build overrides it
//! (`-Z tls-model` is unstable). In the built cdylib, LLVM emits its
//! local-dynamic form for this non-exported static (`__tls_get_addr` for
//! the library's TLS block, then a fixed offset), which is just as general.
//! macOS has a single model (TLV descriptors).
//!
//! The `thread_local!` is const-initialised and holds a `Cell<bool>`, which
//! has no destructor, so std makes it a plain `#[thread_local]` static: no
//! lazy initialisation, no TLS destructor registration, and no destroyed
//! state in which an access panics. The hooks can run on any thread at any
//! time, including during thread teardown after TLS destructors have run.
//!
//! Since the flag is thread-local, no CAS or atomic is needed: only the
//! owning thread ever reads or writes it.
//!
//! On glibc the first access on a thread can allocate (with libc `malloc`,
//! not through the Python allocator hooks) the dynamic TLS block of this
//! library, so, like any TLS access from a `dlopen`ed library, the flag must
//! not be touched from a signal handler. It is only used by the allocator
//! hooks.

use std::cell::Cell;
use std::marker::PhantomData;
use std::mem;

thread_local! {
    /// dd's `_MEMALLOC_ON_THREAD`.
    static MEMALLOC_ON_THREAD: Cell<bool> = const { Cell::new(false) };
}

/// RAII guard for reentrancy protection (dd's `memalloc_reentrant_guard_t`).
///
/// [`ReentrantGuard::acquire`] sets this thread's flag and returns a guard
/// that clears it again when dropped. If the flag is already set (a
/// reentrant call), it does not acquire:
///  - in assert builds (`PYROSCOPE_MEMALLOC_ASSERT_ON_REENTRY=1`, see
///    `rust/build.rs`), it aborts immediately for early detection;
///  - in production builds it returns `None`, and the caller skips heap
///    tracking to avoid data structure corruption.
///
/// dd records the outcome in `acquired_` and its destructor only releases
/// the flag if this guard acquired it: when acquisition failed (we're already
/// in a reentrant call), the guard does not own the flag and must not
/// release it. Here a guard only exists if it acquired, so dropping one
/// always releases, and a failed acquisition has nothing to drop.
///
/// Bind the guard to a named variable (`let Some(_guard) = ... else`):
/// binding it to `_` drops it, and clears the flag, immediately.
///
/// Like dd's guard it is neither `Clone` nor `Copy`. dd's is also
/// non-movable; this one can be moved, but not to another thread (it is
/// `!Send`), where dropping it would clear that thread's flag instead.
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

/// dd's `_memalloc_abort_malloc_reentry`. It runs inside an allocator hook,
/// so only `write(2)` and `abort`: no formatting, no panic.
#[cold]
fn abort_malloc_reentry() -> ! {
    const MSG: &[u8] = b"[memalloc] FATAL: reentrant allocator hook detected: malloc -> malloc\n";
    // SAFETY: writes a static buffer to stderr. The result is ignored, as in dd.
    let _ = unsafe { libc::write(libc::STDERR_FILENO, MSG.as_ptr().cast(), MSG.len()) };
    std::process::abort()
}

/// Whether the allocator hook flag is set on the calling thread (dd reads
/// `_MEMALLOC_ON_THREAD` directly).
#[unsafe(no_mangle)]
pub extern "C" fn pyroscope_memalloc_on_thread() -> bool {
    MEMALLOC_ON_THREAD.get()
}

/// Acquire the calling thread's reentrancy guard. Returns false, and does
/// not acquire, on a reentrant call (assert builds abort instead). After
/// true, the caller owns the guard and must release it exactly once, on the
/// same thread, with `pyroscope_memalloc_reentrant_release`.
#[unsafe(no_mangle)]
pub extern "C" fn pyroscope_memalloc_reentrant_acquire() -> bool {
    // Ownership passes to the caller; the release below takes it back.
    ReentrantGuard::acquire().map(mem::forget).is_some()
}

/// Release a guard acquired by `pyroscope_memalloc_reentrant_acquire`. Call
/// it only if that returned true.
#[unsafe(no_mangle)]
pub extern "C" fn pyroscope_memalloc_reentrant_release() {
    drop(ReentrantGuard {
        _not_send: PhantomData,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    // libtest runs every test on a fresh thread, so each starts with the flag
    // clear; the tests assert that rather than rely on it.

    fn on_thread() -> bool {
        MEMALLOC_ON_THREAD.get()
    }

    #[test]
    fn acquire_sets_the_flag_and_drop_clears_it() {
        assert!(!on_thread());
        let guard = ReentrantGuard::acquire().expect("the flag is clear, so the guard acquires");
        assert!(on_thread());
        drop(guard);
        assert!(!on_thread());

        let again = ReentrantGuard::acquire().expect("released, so it acquires again");
        assert!(on_thread());
        drop(again);
        assert!(!on_thread());
    }

    #[test]
    #[cfg_attr(
        memalloc_assert_on_reentry,
        ignore = "a nested acquire aborts in assert builds, see nested_acquire_aborts_in_assert_builds"
    )]
    fn nested_acquire_does_not_acquire_or_release() {
        assert!(!on_thread());
        let outer = ReentrantGuard::acquire().expect("the flag is clear, so the guard acquires");

        assert!(ReentrantGuard::acquire().is_none());
        assert!(
            on_thread(),
            "a failed acquire must not release the outer guard's flag"
        );
        assert!(!pyroscope_memalloc_reentrant_acquire());
        assert!(
            on_thread(),
            "a failed FFI acquire must not release the outer guard's flag"
        );

        drop(outer);
        assert!(!on_thread(), "the owner releases the flag");
    }

    #[test]
    fn ffi_acquire_and_release() {
        assert!(!pyroscope_memalloc_on_thread());
        assert!(pyroscope_memalloc_reentrant_acquire());
        assert!(pyroscope_memalloc_on_thread());
        assert!(on_thread());
        pyroscope_memalloc_reentrant_release();
        assert!(!pyroscope_memalloc_on_thread());

        let guard = ReentrantGuard::acquire().expect("released, so it acquires again");
        assert!(pyroscope_memalloc_on_thread());
        drop(guard);
        assert!(!pyroscope_memalloc_on_thread());
    }

    #[test]
    fn flag_is_per_thread() {
        assert!(!on_thread());
        let guard = ReentrantGuard::acquire().expect("the flag is clear, so the guard acquires");

        std::thread::spawn(|| {
            assert!(!on_thread(), "a new thread starts with the flag clear");
            let guard = ReentrantGuard::acquire()
                .expect("another thread's guard does not block this thread");
            assert!(on_thread());
            drop(guard);
            assert!(!on_thread());
        })
        .join()
        .unwrap();

        assert!(
            on_thread(),
            "another thread's release does not clear this thread's flag"
        );
        drop(guard);
        assert!(!on_thread());
    }

    /// Assert builds abort on a nested acquire, with dd's message. The nested
    /// acquire runs in a child process running only this test.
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
