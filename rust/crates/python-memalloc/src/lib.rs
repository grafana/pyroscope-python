//! Samples Python allocations and records which stacks made them.
//!
//! Hooks around CPython's allocators count allocated bytes and sample an allocation every
//! [`Config::interval`] bytes on average. A sample records the Python stack and is kept until
//! the allocation is freed. [`snapshot`] returns what was allocated since the previous snapshot
//! and what is in use now.
//!
//! The stacks come from the Signal profiler's unwinder and resolver. CPython may be halfway
//! through creating or resizing an object when it allocates, so a hook must not call an API
//! that can allocate, free, change a reference count or run Python code. The unwinder and the
//! resolver only read memory.
//!
//! Derived from the memalloc profiler in <https://github.com/DataDog/dd-trace-py>, Copyright
//! 2016-Present Datadog, Inc., Apache License 2.0.
//!
//! # Locking
//!
//! There is none: the GIL protects all state. That is sound because no code that runs while the
//! state is borrowed detaches the thread or allocates through CPython, which would run the hooks
//! again. It also makes the state consistent after `os.fork`, which the forking thread calls
//! attached.
//!
//! Interpreters with their own GIL (PEP 684) are not supported. The hooks are process-wide, so
//! two such interpreters would run them at the same time.
//!
//! # Other allocator hooks
//!
//! Tools that hook the allocators, such as tracemalloc, must be stopped in the reverse order of
//! their start. Each one puts back the hooks it found when it started. After any other order
//! those can belong to a tool that has already stopped, and calling them can crash.

mod hooks;
mod profiler;
mod sampler;

pub use profiler::Snapshot;

use profiler::Profiler;
use pyo3::Python;
use std::cell::RefCell;

/// The most frames a sample can record.
pub const MAX_FRAMES: u16 = 600;

#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// Average number of allocated bytes between two samples, up to [`u32::MAX`].
    pub interval: u64,
    /// Number of innermost frames to record, from 1 to [`MAX_FRAMES`].
    pub max_frames: u16,
    /// Also profile `PyMem_Malloc`, which allocates the storage of lists among others. Has no
    /// effect before CPython 3.12.
    pub mem_domain: bool,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum StartError {
    #[error("the memory profiler is already running")]
    AlreadyRunning,
    #[error("the number of frames must be in range [1; {MAX_FRAMES}]")]
    MaxFrames,
    #[error("the heap sample size must be in range [0; {}]", u32::MAX)]
    Interval,
}

/// Installs the hooks and starts sampling.
pub fn start(py: Python<'_>, mut config: Config) -> Result<(), StartError> {
    if !(1..=MAX_FRAMES).contains(&config.max_frames) {
        return Err(StartError::MaxFrames);
    }
    if config.interval > u32::MAX.into() {
        return Err(StartError::Interval);
    }
    config.mem_domain &= py.version_info() >= (3, 12);
    let mut state = STATE.get(py).borrow_mut();
    if state.is_some() {
        return Err(StartError::AlreadyRunning);
    }
    *state = Some(Profiler::new(config));
    drop(state);
    hooks::install(py, config.mem_domain);
    Ok(())
}

/// Uninstalls the hooks and drops all samples. Does nothing if the profiler is not running.
pub fn stop(py: Python<'_>) {
    let profiler = STATE.get(py).take();
    if let Some(profiler) = profiler {
        hooks::uninstall(py, profiler.config().mem_domain);
    }
}

/// Takes what was allocated since the last snapshot and what is in use now. Returns `None` if
/// the profiler is not running.
pub fn snapshot(py: Python<'_>) -> Option<Snapshot> {
    let mut state = STATE.get(py).borrow_mut();
    state.as_mut().map(Profiler::snapshot)
}

static STATE: Attached<RefCell<Option<Profiler>>> = Attached(RefCell::new(None));

/// A value that only attached threads can access.
struct Attached<T>(T);

// SAFETY: `get` needs an attached thread, and only one thread is attached at a time.
unsafe impl<T: Send> Sync for Attached<T> {}

impl<T> Attached<T> {
    fn get<'py>(&'py self, _attached: Python<'py>) -> &'py T {
        &self.0
    }
}

/// Runs `f` on the profiler, unless it is not running or already in use by this thread.
#[inline]
fn with_profiler(py: Python<'_>, f: impl FnOnce(&mut Profiler)) {
    if let Ok(mut state) = STATE.get(py).try_borrow_mut()
        && let Some(profiler) = &mut *state
    {
        f(profiler);
    }
}
