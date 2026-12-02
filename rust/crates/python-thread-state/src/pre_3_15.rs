//! Up to 3.14 the thread state is a pthread key, and the handler calls
//! `PyGILState_GetThisThreadState`, which is async-signal-safe there.

use crate::ThreadStateError;
use pyo3::Python;

/// Nothing to prepare: the handler calls `PyGILState_GetThisThreadState`.
///
/// # Safety
/// None. Unsafe only to match the glibc and macOS variants, which need kindasafe recovery.
pub unsafe fn init(_py: Python<'_>) -> Result<(), ThreadStateError> {
    Ok(())
}
