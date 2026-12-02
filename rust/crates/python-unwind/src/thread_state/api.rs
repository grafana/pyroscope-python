//! Reads the thread state through the API, where `PyGILState_GetThisThreadState` is
//! async-signal-safe:
//! - up to 3.14, on every platform: the thread state is a pthread key, and
//!   `pthread_getspecific` neither allocates nor locks;
//! - 3.15 on musl: the thread state is a thread-local variable, but musl allocates the TLS of a
//!   `dlopen`ed module for all threads up front, so its TLS accesses are plain loads.

/// The calling thread's `PyThreadState`, or 0 if it has none. Async-signal-safe.
#[inline(always)]
pub fn current() -> usize {
    // SAFETY: this queries the calling thread's state without requiring the GIL.
    unsafe { pyo3_ffi::PyGILState_GetThisThreadState() as usize }
}
