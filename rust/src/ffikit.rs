use crate::backend::Tag;
use crate::error::{PyroscopeError, Result};
use crate::pyroscope::PyroscopeAgentBuilder;
use crate::{PyroscopeAgent, ThreadId, forksafety};
use pyo3::Python;
use pyroscope_python_memalloc as memalloc;

static STATE: forksafety::LeakableMutex<State> = forksafety::LeakableMutex::new();

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Busy,
    Running(Box<PyroscopeAgent>),
}

pub fn run(py: Python<'_>, agent: PyroscopeAgentBuilder) -> Result<()> {
    // Don't hold STATE while starting: future start code may run Python and yield the GIL to a thread that then blocks on STATE.
    {
        let mut guard = STATE.mutex().lock()?;
        match *guard {
            State::Idle => {}
            State::Busy => return Err(PyroscopeError::ConcurrentOperation),
            State::Running(_) => return Err(PyroscopeError::AgentAlreadyRunning),
        }
        *guard = State::Busy;
    }

    let started = (|| -> Result<PyroscopeAgent> {
        if let Some(config) = agent.config.mem_config {
            memalloc::start(py, config).map_err(|err| {
                PyroscopeError::new(&format!("failed to start memory profiler: {err}"))
            })?;
        }
        let http_client = crate::http::Client::new();
        agent.build(py, http_client)?.start()
    })();

    match started {
        Ok(agent) => {
            *STATE.mutex().lock()? = State::Running(Box::new(agent));
            Ok(())
        }
        Err(err) => {
            memalloc::stop(py);
            *STATE.mutex().lock()? = State::Idle;
            Err(err)
        }
    }
}

pub fn add_thread_tag(tid: ThreadId, tag: Tag) -> Result<()> {
    if let State::Running(agent) = &*STATE.mutex().lock()? {
        agent.add_thread_tag(tid, tag)
    } else {
        Err(PyroscopeError::AgentNotRunning)
    }
}

pub fn remove_thread_tag(tid: ThreadId, tag: Tag) -> Result<()> {
    if let State::Running(agent) = &*STATE.mutex().lock()? {
        agent.remove_thread_tag(tid, tag)
    } else {
        Err(PyroscopeError::AgentNotRunning)
    }
}

pub fn stop(py: Python<'_>) -> Result<()> {
    // Claim the agent and leave a Busy marker so concurrent run/stop calls
    // fail fast instead of racing with the teardown below.
    let agent = {
        let mut guard = STATE.mutex().lock()?;
        match std::mem::replace(&mut *guard, State::Busy) {
            State::Running(agent) => agent,
            State::Busy => return Err(PyroscopeError::ConcurrentOperation),
            State::Idle => {
                *guard = State::Idle;
                return Err(PyroscopeError::AgentNotRunning);
            }
        }
    };

    // The lock must not be held while joining the agent threads: the snapshot
    // thread attaches to Python for the memory flush, and a third thread
    // already attached to Python could block on the lock, which would
    // deadlock the three of them (stopper -> snapshot thread -> GIL holder ->
    // lock). The GIL is detached for the same reason.
    //
    // agent.stop() sends a Kill over the bounded session channel; a full
    // channel makes SyncSender::send park. On macOS that parker is a
    // dispatch_semaphore_t inherited across fork and aborts in the child:
    //   _dispatch_semaphore_wait_slow
    //   std::thread::Thread::park
    //   std::sync::mpmc::zero::Channel::send
    //   std::sync::mpmc::Sender::send
    //   _native::pyroscope::PyroscopeAgent::stop
    //   _native::ffikit::stop
    //   _native::__pyfunction_drop_agent
    // so run it on a fresh thread via no_dispatch_semaphore.
    let res = py.detach(|| forksafety::no_dispatch_semaphore(|| agent.stop()));
    memalloc::stop(py);
    *STATE.mutex().lock()? = State::Idle;
    res
}

pub fn at_fork_after_in_child(_py: Python<'_>) {
    // Here we intentionally leak the whole running agent.
    // This runs post-fork in the child, the old agent must never be dropped there (its
    // stop() joins threads that don't survive fork)
    #[cfg(not(miri))]
    STATE.leak_and_reset();
    // The miri variant returns the abandoned allocation so tests can reclaim
    // it. This hook is never exercised under Miri, and leaking is the whole
    // point here, so discard it.
    #[cfg(miri)]
    let _ = STATE.leak_and_reset();
}
