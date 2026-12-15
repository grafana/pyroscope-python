//! Samples the current process by unwinding python stacks inside a `SIGPROF` handler.
//!
//! The C signal callback delegates to `unwind::handler`, which records code object addresses into a
//! ring buffer. A normal thread drains it and resolves names, tolerating code objects that were
//! freed in the meantime. A tick interrupts one running thread, so only threads on the CPU are
//! sampled.
//!
//! The first session allocates the buffer at its configured size; later sessions reuse it.
//! Frames keep their instruction only for [`Lines::LastInstruction`], which needs it: one word
//! per frame instead of two otherwise.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::encode::pprof::{StringTable, ffi::FFIFrame};
use timer::Timer;
use timer::{Mode, SignalHandler};
use unwind::{Frame, FrameFormat, InstallError, MAX_FRAMES, PopError, SampleMetadata};

use pyo3::Python;
use pyroscope_python_thread_state as thread_state;
use pyroscope_python_unwind as unwind;
use pyroscope_signal_timer as timer;

use pyroscope_python_resolve as resolve;
pub use resolve::Lines;

extern "C" fn signal_handler(_: libc::c_int, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
    // SAFETY: SignalHandler installs this callback with SA_SIGINFO, so the kernel
    // supplies a valid siginfo_t for the duration of the callback.
    let count = sample_count(unsafe { &*info });
    unwind::handler(SampleMetadata { count });
}

fn sample_count(info: &libc::siginfo_t) -> usize {
    #[cfg(target_os = "linux")]
    if info.si_code == libc::SI_TIMER {
        // SAFETY: SI_TIMER selects the timer fields of the siginfo union.
        return 1 + unsafe { info.si_overrun() }.max(0) as usize;
    }
    let _ = info;
    // ITimer and externally generated SIGPROF have no POSIX timer overrun count.
    1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalTimer {
    /// One `setitimer(ITIMER_PROF)` timer for the process: each tick interrupts an arbitrary
    /// running thread.
    ITimer,
    /// Linux only. One timer per thread on its CPU clock: every thread gets ticks in proportion to
    /// the CPU time it uses. A thread is sampled only after [`thread_created`] was called
    /// for its OS thread id.
    CTimer,
}

#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub python_version: (u8, u8),
    pub sampling_rate: u32,
    pub signal_timer: SignalTimer,
    pub lines: Lines,
    /// Bytes for recorded stacks, rounded down to a power of two. `None` picks
    /// [`default_buffer_size`]. Only the first session's size applies: its buffer is kept for
    /// the life of the process.
    pub buffer_size: Option<usize>,
}

pub type Error = String;

const MAX_DRAIN_STACKS: usize = 64;

const LOG_TAG: &str = "Pyroscope::Signal";

const WORD: usize = size_of::<u64>();

/// The default buffer has this many words for each word a recorded frame takes.
const DEFAULT_BUFFER_FRAMES: usize = 1 << 16;

fn frame_format(lines: Lines) -> FrameFormat {
    match lines {
        Lines::LastInstruction => FrameFormat::CodeAndInstruction,
        Lines::First | Lines::NoLine => FrameFormat::Code,
    }
}

/// 1 MiB for [`Lines::LastInstruction`], 512 KiB otherwise. Either holds about 2100 stacks of
/// 30 frames.
pub fn default_buffer_size(lines: Lines) -> usize {
    DEFAULT_BUFFER_FRAMES * frame_format(lines).words() * WORD
}

/// The capacity in words of a buffer of `bytes`, rounded down to a power of two.
fn buffer_capacity(bytes: usize) -> Result<usize, Error> {
    let words = bytes / WORD;
    if words < unwind::MIN_CAPACITY {
        return Err(format!(
            "the signal buffer size must be at least {} bytes, found {bytes}",
            unwind::MIN_CAPACITY * WORD
        ));
    }
    Ok(1 << words.ilog2())
}

#[cfg(test)]
pub(super) static METRICS_LOCK: Mutex<()> = Mutex::new(());

fn check_version(version: (u8, u8)) -> Result<(), Error> {
    let (major, minor) = version;
    if !matches!(version, (3, 11..=15)) {
        return Err(format!(
            "unwinding in the signal handler supports only Python 3.11 to 3.15, found {major}.{minor}"
        ));
    }
    if version != unwind::PY_VERSION {
        let (built_major, built_minor) = unwind::PY_VERSION;
        return Err(format!(
            "running on Python {major}.{minor}, but built against Python {built_major}.{built_minor}"
        ));
    }
    Ok(())
}

/// The timer of a running [`SignalHandlerSession`], shared with the callers of
/// [`thread_created`] and [`thread_removed`]. `None` once the session ended.
pub type SharedTimer = Arc<Mutex<Option<Timer>>>;

/// Running signal sampling. Only one can exist at a time.
pub struct SignalHandlerSession {
    timer: SharedTimer,
    // Dropped after the timer, see the `Drop` impl.
    _handler: SignalHandler,
    buf: Vec<Frame>,
    resolver: resolve::Resolver<resolve::PYO3Types>,
}

impl SignalHandlerSession {
    pub fn start(py: Python<'_>, config: &Config) -> Result<SignalHandlerSession, Error> {
        check_version(config.python_version)?;
        if config.sampling_rate == 0 {
            return Err("the sampling rate must be greater than zero".to_string());
        }
        let format = frame_format(config.lines);
        let capacity = buffer_capacity(
            config
                .buffer_size
                .unwrap_or_else(|| default_buffer_size(config.lines)),
        )?;
        // SAFETY: kindasafe serializes and caches initialization, including failures.
        // SDK users must coordinate other SIGSEGV/SIGBUS users during installation,
        // preserve the installed handlers across profiler restarts, and keep chained
        // callbacks compatible and loaded, as documented in README.md and the unwinder.
        unsafe { kindasafe_init::init() }
            .map_err(|error| format!("failed to install memory fault handlers: {error:?}"))?;
        // SAFETY: recovery was installed above.
        unsafe { thread_state::init(py) }
            .map_err(|error| format!("failed to locate the Python thread state: {error:?}"))?;
        let resolver = resolve::Resolver::new(config.lines);
        let installed = unwind::install(capacity, format).map_err(|error| match error {
            InstallError::Capacity => format!("invalid signal buffer capacity of {capacity} words"),
            InstallError::Alloc => format!(
                "failed to allocate {} bytes for the signal buffer",
                capacity * WORD
            ),
        })?;
        if installed != capacity {
            log::warn!(
                target: LOG_TAG,
                "keeping the signal buffer of {} bytes allocated by the first session, {} bytes requested",
                installed * WORD,
                capacity * WORD
            );
        }

        // Discard what a previous session left behind.
        let mut buf = vec![Frame::default(); MAX_FRAMES];
        if let Some(mut consumer) = unwind::consumer() {
            while consumer.pop(&mut buf).is_ok() {}
        }

        let signal_handler = SignalHandler::install(Timer::SIGNAL, signal_handler)
            .map_err(|e| format!("failed to install the signal handler: {e}"))?;
        // Discard drop counts left by the previous session before arming the timer.
        unwind::METRICS.take_drop_counts();
        let interval = Duration::from_secs_f64(1.0 / config.sampling_rate as f64);
        let mode = match config.signal_timer {
            SignalTimer::ITimer => Mode::ITimer,
            #[cfg(target_os = "linux")]
            SignalTimer::CTimer => Mode::CTimer,
            #[cfg(not(target_os = "linux"))]
            SignalTimer::CTimer => return Err("CTimer works only on Linux".to_string()),
        };
        let timer =
            Timer::start(mode, interval).map_err(|e| format!("failed to start the timer: {e}"))?;
        Ok(SignalHandlerSession {
            timer: Arc::new(Mutex::new(Some(timer))),
            _handler: signal_handler,
            buf,
            resolver,
        })
    }

    pub fn timer(&self) -> SharedTimer {
        self.timer.clone()
    }

    /// Resolves a bounded batch of recorded stacks, each innermost frame first.
    /// Returning even while producers are busy lets the sampling thread upload and stop.
    pub fn drain(&mut self, strings: &mut StringTable, mut sample: impl FnMut(&[FFIFrame], usize)) {
        let Some(mut consumer) = unwind::consumer() else {
            return;
        };
        for _ in 0..MAX_DRAIN_STACKS {
            let (n, metadata) = match consumer.pop(&mut self.buf) {
                Ok(record) => record,
                Err(PopError::Empty) => break,
                Err(PopError::TooSmall { .. }) => unreachable!("buffer fits MAX_FRAMES"),
            };
            if let Ok(frames) = self
                .resolver
                .resolve_stack(&self.buf[..n], metadata.count, strings)
            {
                sample(frames, metadata.count);
            }
        }
    }
}

impl Drop for SignalHandlerSession {
    /// Stops the timers before the handler is removed. Holding the lock keeps a concurrent hook
    /// from using a dead timer.
    fn drop(&mut self) {
        *self.timer.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Starts sampling `tid` if the session runs in [`timer::Mode::CTimer`]. Does nothing otherwise.
pub fn thread_created(timer: &SharedTimer, tid: timer::pid_t) -> Result<(), Error> {
    match timer.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some(timer) => timer
            .thread_created(tid)
            .map_err(|e| format!("failed to start the timer of thread {tid}: {e}")),
        None => Ok(()),
    }
}

/// Stops sampling `tid`. Does nothing if the session ended or runs in [`timer::Mode::ITimer`].
pub fn thread_removed(timer: &SharedTimer, tid: timer::pid_t) {
    if let Some(timer) = timer.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        timer.thread_removed(tid);
    }
}

#[cfg(all(test, not(miri)))]
#[path = "signal_sampler/tests/cpython.rs"]
mod cpython_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_a_supported_version_matching_the_build() {
        for version in [(3, 10), (3, 16), (4, 0)] {
            let (major, minor) = version;
            assert_eq!(
                check_version(version),
                Err(format!(
                    "unwinding in the signal handler supports only Python 3.11 to 3.15, found {major}.{minor}"
                ))
            );
        }
        for minor in 11..=15 {
            let version = (3, minor);
            let expected = if version == unwind::PY_VERSION {
                Ok(())
            } else {
                let (built_major, built_minor) = unwind::PY_VERSION;
                Err(format!(
                    "running on Python 3.{minor}, but built against Python {built_major}.{built_minor}"
                ))
            };
            assert_eq!(check_version(version), expected);
        }
    }

    #[test]
    fn only_the_last_instruction_line_records_instructions() {
        for (lines, format, size) in [
            (
                Lines::LastInstruction,
                FrameFormat::CodeAndInstruction,
                1 << 20,
            ),
            (Lines::First, FrameFormat::Code, 1 << 19),
            (Lines::NoLine, FrameFormat::Code, 1 << 19),
        ] {
            assert_eq!(frame_format(lines), format);
            assert_eq!(default_buffer_size(lines), size);
            assert_eq!(buffer_capacity(size), Ok(size / 8));
        }
    }

    #[test]
    fn buffer_size_rounds_down_to_a_power_of_two_of_words() {
        let min = unwind::MIN_CAPACITY * 8;
        for (bytes, words) in [
            (min, min / 8),
            (min + 7, min / 8),
            (2 * min - 1, min / 8),
            (2 * min, min / 4),
            (1_000_000, 1 << 16),
            (usize::MAX, 1 << (usize::BITS - 4)),
        ] {
            assert_eq!(buffer_capacity(bytes), Ok(words), "{bytes}");
        }
        for bytes in [0, 8, min - 1] {
            assert_eq!(
                buffer_capacity(bytes),
                Err(format!(
                    "the signal buffer size must be at least {min} bytes, found {bytes}"
                ))
            );
        }
    }
}
