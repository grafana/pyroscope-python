//! Finds the calling thread's `PyThreadState` from a signal handler, like
//! `PyGILState_GetThisThreadState` but without the dynamic loader's TLS access path.
//!
//! [`current`] has one implementation per platform:
//! - `api`: up to 3.14 on every platform, and 3.15 on musl, the API;
//! - [`glibc`]: 3.15 on glibc (x86-64 and aarch64), direct reads at the location that
//!   `pyroscope_python_thread_state::init` found, verified and stored with `set_location`;
//! - [`macos`]: 3.15 on macOS (x86-64 and arm64), a load at the location in the block of
//!   CPython's pthread key that `pyroscope_python_thread_state::init` found, verified and
//!   stored with `set_location`.
//!
//! 3.15 does not build for any other platform: reading the thread state through the API is
//! not known to be async-signal-safe there.

// The cfgs do not name an architecture: kindasafe builds only for x86-64 and aarch64, so the
// crate does too.

// Compiled for every CPython version, so that its tests and the search in
// `pyroscope_python_thread_state` run on all of them.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub mod glibc;
#[cfg(all(Py_3_15, target_os = "linux", target_env = "gnu"))]
pub use glibc::{current, location, set_location};

// Where `PyGILState_GetThisThreadState` is async-signal-safe: up to 3.14 everywhere, and 3.15
// on musl.
#[cfg(any(not(Py_3_15), all(target_os = "linux", target_env = "musl")))]
mod api;
#[cfg(any(not(Py_3_15), all(target_os = "linux", target_env = "musl")))]
pub use api::current;

// Compiled for every CPython version, so that its tests and the search in
// `pyroscope_python_thread_state` run on all of them.
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(all(Py_3_15, target_os = "macos"))]
pub use macos::{current, location, set_location};

#[cfg(all(
    Py_3_15,
    not(target_os = "macos"),
    not(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))
))]
compile_error!("CPython 3.15 requires Linux with glibc or musl, or macOS");
