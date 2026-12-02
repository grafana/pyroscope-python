//! Where the handler calls `PyGILState_GetThisThreadState`, there is nothing to locate:
//! - up to 3.14, on every platform: the thread state is a pthread key, and the API is
//!   async-signal-safe;
//! - 3.15 on musl: the thread state is a thread-local variable, but musl's TLS accesses are
//!   plain loads, so the API is async-signal-safe there too.

use crate::ThreadStateError;
use pyo3::Python;

/// Nothing to prepare: the handler calls `PyGILState_GetThisThreadState`.
///
/// # Safety
/// None. Unsafe only to match the glibc and macOS variants, which need kindasafe recovery.
pub unsafe fn init(_py: Python<'_>) -> Result<(), ThreadStateError> {
    Ok(())
}
