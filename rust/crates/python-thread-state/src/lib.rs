//! Prepares `pyroscope_python_unwind::thread_state::current` to find the calling thread's
//! `PyThreadState` from a signal handler, like `PyGILState_GetThisThreadState` but without the
//! dynamic loader's TLS access path.
//!
//! Call [`init`] once on a normal thread attached to the interpreter. Nothing in this crate is
//! async-signal-safe: the signal-time reads live in `pyroscope_python_unwind`.
//!
//! CPython 3.15 keeps the thread state in a thread-local variable, and reaching it through
//! `PyGILState_GetThisThreadState` can allocate and lock inside glibc's dynamic loader. On
//! glibc (x86-64 and aarch64) the handler reads the variable directly: at a fixed offset from
//! the thread pointer, or through the thread's DTV when libpython was `dlopen`ed into dynamic
//! TLS. [`init`] picks one and verifies it against the loader on two threads, because both
//! rely on glibc's private TCB and DTV layouts. musl needs none of this: its TLS accesses are
//! plain loads.
//!
//! On macOS (x86-64 and arm64) the accessor `malloc`s the image's block of thread-local
//! variables on a thread's first access. The handler reads the variable at its offset in the
//! value of the pthread key that dyld gave CPython's image, which is null while the thread
//! has no block. [`init`] takes the key from the variable's descriptor, whose layout is
//! private to dyld, and verifies the location against dyld and `malloc` on two threads.
//!
//! 3.15 does not build for any other platform.
//!
//! The search uses kindasafe: recovery must be installed and its signals unblocked on the
//! calling thread.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadStateError {
    /// The module defining `PyGILState_GetThisThreadState` has no TLS segment, or no
    /// thread-local variables sharing one valid pthread key.
    NoTlsSegment,
    /// The TLS block of CPython does not hold the thread state in exactly one slot or variable.
    VariableNotFound,
    /// The variable's location did not hold on two threads.
    UnknownTlsLayout,
}

// `init` has one implementation per platform, matching
// `pyroscope_python_unwind::thread_state::current`.

// The cfgs do not name an architecture: kindasafe builds only for x86-64 and aarch64, so the
// workspace does too.

// Compiled for every CPython version, so that the search is tested on all of them.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[cfg_attr(not(Py_3_15), allow(dead_code))]
mod glibc;
#[cfg(all(Py_3_15, target_os = "linux", target_env = "gnu"))]
pub use glibc::init;

// Where the handler calls `PyGILState_GetThisThreadState`: up to 3.14 everywhere, and 3.15 on
// musl.
#[cfg(any(not(Py_3_15), all(target_os = "linux", target_env = "musl")))]
mod api;
#[cfg(any(not(Py_3_15), all(target_os = "linux", target_env = "musl")))]
pub use api::init;

// Compiled for every CPython version, so that the search is tested on all of them.
#[cfg(target_os = "macos")]
#[cfg_attr(not(Py_3_15), allow(dead_code))]
mod macos;
#[cfg(all(Py_3_15, target_os = "macos"))]
pub use macos::init;

#[cfg(all(
    Py_3_15,
    not(target_os = "macos"),
    not(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))
))]
compile_error!("CPython 3.15 requires Linux with glibc or musl, or macOS");
