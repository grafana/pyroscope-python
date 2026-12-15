use std::cell::Cell;
use std::marker::PhantomData;

thread_local! {
    static MEMALLOC_ON_THREAD: Cell<bool> = const { Cell::new(false) };
}

#[must_use = "dropping the guard clears the flag again"]
pub(crate) struct ReentrantGuard {
    _not_send: PhantomData<*const ()>,
}

impl ReentrantGuard {
    #[inline]
    pub(crate) fn acquire() -> Option<Self> {
        if MEMALLOC_ON_THREAD.replace(true) {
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

#[cfg(test)]
fn memalloc_on_thread() -> bool {
    MEMALLOC_ON_THREAD.get()
}

#[cfg(test)]
mod tests {
    use super::*;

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
