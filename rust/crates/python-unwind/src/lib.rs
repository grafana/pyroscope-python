#![no_std]

//! Walks the CPython frame chain of a thread into a caller-provided slice. No allocation, no
//! locks, no recursion.
//!
//! The walk reads through a [`Memory`] reader, a type parameter. The Signal profiler walks with
//! [`Kindasafe`], which recovers reads that fault, from a `SIGPROF` handler. The memory profiler
//! walks its own thread's chain with the GIL held, with [`Direct`] plain loads, through
//! [`unwind_thread_state`]. `Direct` does not use kindasafe and does not depend on its fault
//! handlers: the recovery contract below is that of `Kindasafe` reads.
//!
//! The handler records only code object addresses. Names are resolved later on a normal thread
//! using kindasafe under its recovery and source-borrow preconditions. An address alone does
//! not establish lifetime or object identity; deferred reads can observe reused or changing memory.
//!
//! Initialize kindasafe recovery and `pyroscope_python_thread_state`, invoke [`handler`] from a
//! `SIGPROF` callback, and drain with [`consumer`]. Everything the handler runs lives in this
//! crate; `pyroscope_python_thread_state` holds only the init-time search.
//! Each record contains the interrupted thread's frames, innermost first, and its sampling-period count.
//!
//! Supports CPython 3.11 to 3.15, default (GIL) build, 64-bit targets. The offsets come from the
//! checked-in layouts verified against the target CPython headers by `pyroscope-python-offsets`.
//!
//! The interrupted thread's state comes from [`thread_state::current`], which on CPython 3.15
//! finds none until `pyroscope_python_thread_state::init` has succeeded. On glibc it reads
//! CPython's thread-local variable with direct loads through [`thread_state::glibc`],
//! never through the dynamic loader.
//!
//! Native reads rely on CPython's current-thread ownership of the active frame chain: the
//! interrupted thread is paused, active frames retain their code, and other threads must not
//! mutate that chain. Free-threaded builds and foreign mutation of interpreter internals are
//! unsupported. This is a runtime assumption, not a proof for every CPython interruption point.
//! SDK users must ensure no other code changes SIGSEGV/SIGBUS handlers during
//! initialization or after kindasafe has installed its recovery handlers, including across
//! profiler stops/restarts. Install other handlers before initialization; chained callbacks
//! must remain loaded and support direct chaining. Handler ownership is not checked at runtime:
//! replacing recovery handlers can turn a failed memory read into a process crash.
//! Callers must successfully initialize recovery before unwinding and ensure SIGSEGV/SIGBUS
//! are unblocked on the sampled thread throughout the walk, including when sampling interrupts
//! another signal handler. Initialization and signal masks are not checked while unwinding;
//! violating these preconditions can turn a failed memory read into a process crash.
//! Kindasafe reads use direct memory loads without syscalls on the successful memory-load path.
//! In ASAN builds kindasafe does not recover faults: ASAN reports any invalid read and, with its
//! default options, stops the process.

#[cfg(test)]
extern crate std;

pub mod memory;
pub mod thread_state;

pub use memory::{Direct, Kindasafe, Memory};

use pyroscope_python_offsets as layout;
use pyroscope_ringbuffer::{Consumer, RingBuffer};

pub use layout::{OB_TYPE, PY_VERSION};

use core::sync::atomic::{AtomicUsize, Ordering};

/// Maximum number of frames visited in one stack, including skipped frames.
pub const MAX_FRAMES: usize = 256;

const EXECUTABLE_MASK: usize = {
    #[cfg(Py_3_14)]
    let tag_bits = layout::EXECUTABLE_TAG_BITS;
    #[cfg(not(Py_3_14))]
    let tag_bits = 0;
    !tag_bits
};

#[cfg(all(Py_3_12, not(Py_3_14)))]
const SKIP_OWNERS: u8 = 1 << layout::FRAME_OWNED_BY_CSTACK;
#[cfg(all(Py_3_14, not(Py_3_15)))]
const SKIP_OWNERS: u8 =
    (1 << layout::FRAME_OWNED_BY_CSTACK) | (1 << layout::FRAME_OWNED_BY_INTERPRETER);
// CPython 3.15 removed C-stack-owned frames.
#[cfg(Py_3_15)]
const SKIP_OWNERS: u8 = 1 << layout::FRAME_OWNED_BY_INTERPRETER;

// CPython owner values are consecutive from zero through the final sentinel.
#[cfg(all(Py_3_12, not(Py_3_15)))]
const MAX_OWNER: u8 = layout::FRAME_OWNED_BY_CSTACK;
#[cfg(Py_3_15)]
const MAX_OWNER: u8 = layout::FRAME_OWNED_BY_INTERPRETER;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The calling thread has no Python thread state.
    NoThreadState,
    /// The chain has no Python frame: the thread runs no Python code. Before 3.15 such a
    /// thread state has no current frame; from 3.15 its chain is only the base frame, and a
    /// null current frame means it is not a live thread state.
    EmptyStack,
    /// Memory on the chain was unreadable.
    Read,
    /// A Python frame's executable was null or was not a code object.
    InvalidCodeType,
    /// A Python frame's owner was not defined by the target CPython version.
    InvalidFrameOwner,
    /// The output slice has no room, or the chain exceeds [`MAX_FRAMES`] (including loops).
    Truncated,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Frame {
    /// Address of the `PyCodeObject`.
    pub code: usize,
    /// `prev_instr` on 3.11 and 3.12, `instr_ptr` from 3.13.
    pub instr: usize,
}

/// The frames of a walk, innermost first.
#[derive(Debug, PartialEq, Eq)]
pub struct Stack<'a> {
    pub frames: &'a [Frame],
    /// Frames on the root side are missing: the output was full, or the walk reached its
    /// frame limit.
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleMetadata {
    /// Number of sampling periods represented by this delivery, including overruns.
    pub count: usize,
}

const SLOTS: usize = 1 << 16;

static RECORDS: RingBuffer<Frame, SLOTS, SampleMetadata> = RingBuffer::new();

/// Reads the records the handler wrote. `None` if another consumer is active.
pub fn consumer() -> Option<Consumer<'static, Frame, SLOTS, SampleMetadata>> {
    RECORDS.consumer()
}

/// Unwinds the interrupted thread into the ring buffer. Requires successful recovery initialization
/// and both recovery signals to remain unblocked, as documented by [`unwind`].
/// `metadata.count` is the number of sampling periods represented by this delivery (including overruns).
/// Errors and buffer drops retain the same count as a successfully published stack.
pub fn handler(metadata: SampleMetadata) {
    // TODO: consider MaybeUninit for frame storage after measuring the initialization cost.
    let mut frames = [Frame::default(); MAX_FRAMES];
    // Unwind errors are counted by the unwinder. Never publish a partial stack.
    let Ok(frames) = unwind_thread(thread_state::current(), &mut frames, metadata.count) else {
        return;
    };
    record_stack(frames, metadata);
}

fn record_stack(frames: &[Frame], metadata: SampleMetadata) {
    let Some(mut producer) = RECORDS.producer() else {
        METRICS
            .contentions
            .fetch_add(metadata.count, Ordering::Relaxed);
        return;
    };
    if producer.push_slice(frames, metadata).is_err() {
        METRICS
            .buffer_dropped
            .fetch_add(metadata.count, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub struct Metrics {
    contentions: AtomicUsize,
    buffer_dropped: AtomicUsize,
    truncated: AtomicUsize,
    no_thread_state: AtomicUsize,
    empty_stack: AtomicUsize,
    invalid_code_type: AtomicUsize,
    invalid_frame_owner: AtomicUsize,
    read_errors: AtomicUsize,
    /// Stacks dropped because deferred frame resolution failed.
    pub resolve_error: AtomicUsize,
}

pub static METRICS: Metrics = Metrics {
    contentions: AtomicUsize::new(0),
    buffer_dropped: AtomicUsize::new(0),
    truncated: AtomicUsize::new(0),
    no_thread_state: AtomicUsize::new(0),
    empty_stack: AtomicUsize::new(0),
    invalid_code_type: AtomicUsize::new(0),
    invalid_frame_owner: AtomicUsize::new(0),
    read_errors: AtomicUsize::new(0),
    resolve_error: AtomicUsize::new(0),
};

impl Metrics {
    /// Takes lost sampling-period counts since the previous drain, one reason per lost stack.
    /// Concurrent increments remain in this batch or the next one.
    pub fn take_drop_counts(&self) -> [(&'static str, usize); 9] {
        [
            ("contentions", &self.contentions),
            ("buffer_dropped", &self.buffer_dropped),
            ("no_thread_state", &self.no_thread_state),
            ("empty_stack", &self.empty_stack),
            ("invalid_code_type", &self.invalid_code_type),
            ("invalid_frame_owner", &self.invalid_frame_owner),
            ("read_errors", &self.read_errors),
            ("truncated", &self.truncated),
            ("resolve_error", &self.resolve_error),
        ]
        .map(|(reason, count)| (reason, count.swap(0, Ordering::Relaxed)))
    }
}

/// Recovery initialization must have succeeded and both fault signals must be deliverable on this thread
/// throughout the walk. These caller preconditions are not checked at runtime; a failed
/// memory read can crash the process if they are violated.
/// Finds no thread state on CPython 3.15 until `pyroscope_python_thread_state::init` has succeeded.
///
/// An invalid frame owner or an executable whose type is not `PyCode_Type` fails the entire stack.
/// A chain without a Python frame fails with [`Error::EmptyStack`].
/// [`MAX_FRAMES`] bounds the walk, skipped frames included.
/// Writes the calling thread's frames into `frames`, innermost first, and returns that subslice.
/// On error, the caller must discard the partial stack.
/// Unwind errors are counted here; publishing the stack is the caller's responsibility.
pub fn unwind(frames: &mut [Frame]) -> Result<&[Frame], Error> {
    unwind_thread(thread_state::current(), frames, 1)
}

/// Walks the chain of `tstate` into `frames`, innermost first, visiting at most `MAX_VISITED`
/// frames, skipped ones included. A full output or the limit truncates the stack on the root
/// side. Frames that CPython does not report yet, 3.11's incomplete frames, are skipped.
///
/// # Safety
///
/// `M`'s preconditions hold for the chain of `tstate` and the code objects it references. With
/// [`Direct`], `tstate` is the calling thread's attached thread state and the thread holds
/// the GIL.
pub unsafe fn unwind_thread_state<M: Memory, const MAX_VISITED: usize>(
    tstate: usize,
    frames: &mut [Frame],
) -> Result<Stack<'_>, Error> {
    if tstate == 0 {
        return Err(Error::NoThreadState);
    }
    // SAFETY: the caller's contract.
    unsafe { walk::<M, MAX_VISITED, true, true>(tstate, frames) }
}

fn unwind_thread(tstate: usize, frames: &mut [Frame], count: usize) -> Result<&[Frame], Error> {
    let result = if tstate == 0 {
        Err(Error::NoThreadState)
    } else {
        // SAFETY: the interrupted thread's chain, under the recovery preconditions documented
        // at crate level.
        unsafe { walk::<Kindasafe, MAX_FRAMES, false, false>(tstate, frames) }
            .map(|stack| stack.frames)
    };
    result.inspect_err(|error| {
        let counter = match error {
            Error::NoThreadState => &METRICS.no_thread_state,
            Error::EmptyStack => &METRICS.empty_stack,
            Error::InvalidCodeType => &METRICS.invalid_code_type,
            Error::InvalidFrameOwner => &METRICS.invalid_frame_owner,
            Error::Read => &METRICS.read_errors,
            Error::Truncated => &METRICS.truncated,
        };
        counter.fetch_add(count, Ordering::Relaxed);
    })
}

/// # Safety
///
/// `M`'s preconditions hold for the thread state.
#[inline(always)]
unsafe fn current_frame<M: Memory>(tstate: usize) -> Result<usize, Error> {
    // SAFETY: the caller's contract.
    let frame = unsafe { read_word::<M>(tstate, layout::THREAD_FRAME) }?;
    // The cframe is null while the thread state is initialized.
    #[cfg(not(Py_3_13))]
    if frame == 0 {
        return Ok(0);
    }
    #[cfg(not(Py_3_13))]
    // SAFETY: the caller's contract, for the thread state's cframe.
    let frame = unsafe { read_word::<M>(frame, layout::CFRAME_FRAME) }?;
    Ok(frame)
}

/// Walks the chain of `tstate`. With `PARTIAL` a truncated stack keeps its innermost frames,
/// without it the walk fails with [`Error::Truncated`].
///
/// # Safety
///
/// `M`'s preconditions hold for the chain of `tstate` and the code objects it references.
#[inline(always)]
unsafe fn walk<
    M: Memory,
    const MAX_VISITED: usize,
    const PARTIAL: bool,
    const SKIP_INCOMPLETE: bool,
>(
    tstate: usize,
    frames: &mut [Frame],
) -> Result<Stack<'_>, Error> {
    let code_type = (&raw mut pyo3_ffi::PyCode_Type) as usize;
    // SAFETY (every read below): the caller's contract.
    let mut frame = unsafe { current_frame::<M>(tstate) }?;
    let mut visited = 0;
    let mut pushed = 0;
    let mut truncated = false;
    while frame != 0 {
        if visited == MAX_VISITED {
            if !PARTIAL {
                return Err(Error::Truncated);
            }
            truncated = true;
            break;
        }
        visited += 1;
        let previous = unsafe { read_word::<M>(frame, layout::PREVIOUS) }?;
        #[cfg(Py_3_12)]
        {
            let owner = unsafe { read_u8::<M>(frame, layout::OWNER) }?;
            if M::CHECKED && owner > MAX_OWNER {
                return Err(Error::InvalidFrameOwner);
            }
            if SKIP_OWNERS & 1u8.wrapping_shl(owner.into()) != 0 {
                frame = previous;
                continue;
            }
        }
        let executable = unsafe { read_word::<M>(frame, layout::EXECUTABLE) }? & EXECUTABLE_MASK;
        let instr = unsafe { read_word::<M>(frame, layout::INSTR) }?;

        if executable == 0 || unsafe { read_word::<M>(executable, OB_TYPE) }? != code_type {
            return Err(Error::InvalidCodeType);
        }
        #[cfg(not(Py_3_12))]
        if SKIP_INCOMPLETE && unsafe { incomplete::<M>(frame, executable, instr) }? {
            frame = previous;
            continue;
        }
        let Some(slot) = frames.get_mut(pushed) else {
            if !PARTIAL {
                return Err(Error::Truncated);
            }
            truncated = true;
            break;
        };
        *slot = Frame {
            code: executable,
            instr,
        };
        pushed += 1;
        frame = previous;
    }
    if pushed == 0 && !truncated {
        // Before 3.15 a null current frame; from 3.15 only the skipped base frame, or a null
        // frame of a stale thread state.
        return Err(Error::EmptyStack);
    }
    Ok(Stack {
        frames: &frames[..pushed],
        truncated,
    })
}

/// CPython 3.11's `_PyFrame_IsIncomplete`: the frame has not reached its first traceable
/// instruction.
///
/// # Safety
///
/// `M`'s preconditions hold for the frame and its code object.
#[cfg(not(Py_3_12))]
#[inline(always)]
unsafe fn incomplete<M: Memory>(frame: usize, code: usize, instr: usize) -> Result<bool, Error> {
    // SAFETY: the caller's contract.
    let owner = unsafe { read_u8::<M>(frame, layout::OWNER) }?;
    // SAFETY: the caller's contract.
    let first = unsafe { M::u32(code.wrapping_add(layout::CO_FIRSTTRACEABLE)) }
        .map_err(|_| Error::Read)? as i32;
    let first = code
        .wrapping_add(layout::CO_CODE_ADAPTIVE)
        .wrapping_add_signed(first as isize * layout::CODEUNIT_SIZE as isize);
    Ok(owner != layout::FRAME_OWNED_BY_GENERATOR && instr < first)
}

/// # Safety
///
/// `M`'s preconditions hold for the byte at `base + offset`.
#[inline(always)]
unsafe fn read_u8<M: Memory>(base: usize, offset: usize) -> Result<u8, Error> {
    // SAFETY: the caller's contract.
    unsafe { M::u8(base.wrapping_add(offset)) }.map_err(|_| Error::Read)
}

/// # Safety
///
/// `M`'s preconditions hold for the word at `base + offset`.
#[inline(always)]
unsafe fn read_word<M: Memory>(base: usize, offset: usize) -> Result<usize, Error> {
    // SAFETY: the caller's contract.
    unsafe { M::u64(base.wrapping_add(offset)) }
        .map(|word| word as usize)
        .map_err(|_| Error::Read)
}

#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[inline(always)]
fn read_usize(base: usize, offset: usize) -> Result<usize, Error> {
    // SAFETY: words of the interrupted thread's TCB, DTV and TLS blocks, and of its thread
    // state. Recovery initialization, preserved handlers, and unblocked recovery signals are
    // caller preconditions documented at crate level.
    unsafe { read_word::<Kindasafe>(base, offset) }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use std::vec;

    // Serialize tests that inspect the process-wide counters.
    static METRICS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn init() {
        // SAFETY: tests preserve kindasafe's handlers and do not install other handlers.
        unsafe { kindasafe_init::init() }.unwrap();
    }

    use super::chain::{Chain, Kind, set};

    /// The memory profiler's walks count nothing in the signal sampler's metrics.
    #[test]
    fn thread_state_walks_count_no_metrics() {
        let _guard = METRICS_LOCK.lock().unwrap();
        let counts = || {
            [
                &METRICS.contentions,
                &METRICS.buffer_dropped,
                &METRICS.truncated,
                &METRICS.no_thread_state,
                &METRICS.empty_stack,
                &METRICS.invalid_code_type,
                &METRICS.invalid_frame_owner,
                &METRICS.read_errors,
                &METRICS.resolve_error,
            ]
            .map(|counter| counter.load(Ordering::Relaxed))
        };
        let before = counts();
        let mut output = [Frame::default(); 1];
        let mut chain = Chain::new(&[Kind::Code; 2]);
        // SAFETY (every walk): no thread state, or the chain's live memory.
        let truncated = unsafe { unwind_thread_state::<Direct, 8>(chain.tstate(), &mut output) };
        assert!(truncated.is_ok_and(|stack| stack.truncated));
        let none = unsafe { unwind_thread_state::<Direct, 8>(0, &mut output) };
        assert_eq!(none, Err(Error::NoThreadState));
        set(chain.frame_mut(0), layout::EXECUTABLE, 0);
        let invalid = unsafe { unwind_thread_state::<Direct, 8>(chain.tstate(), &mut output) };
        assert_eq!(invalid, Err(Error::InvalidCodeType));
        chain.clear_current();
        let empty = unsafe { unwind_thread_state::<Direct, 8>(chain.tstate(), &mut output) };
        assert_eq!(empty, Err(Error::EmptyStack));
        assert_eq!(counts(), before);
    }

    #[test]
    fn drop_counts_are_consumed_once_per_profile() {
        let metrics = Metrics::default();
        for (counter, count) in [
            (&metrics.contentions, 1),
            (&metrics.buffer_dropped, 2),
            (&metrics.no_thread_state, 3),
            (&metrics.empty_stack, 6),
            (&metrics.invalid_code_type, 4),
            (&metrics.invalid_frame_owner, 17),
            (&metrics.read_errors, 5),
            (&metrics.truncated, 13),
            (&metrics.resolve_error, 9),
        ] {
            counter.fetch_add(count, Ordering::Relaxed);
        }
        let expected = [
            ("contentions", 1),
            ("buffer_dropped", 2),
            ("no_thread_state", 3),
            ("empty_stack", 6),
            ("invalid_code_type", 4),
            ("invalid_frame_owner", 17),
            ("read_errors", 5),
            ("truncated", 13),
            ("resolve_error", 9),
        ];
        assert_eq!(metrics.take_drop_counts(), expected);
        assert_eq!(
            metrics.take_drop_counts(),
            expected.map(|(name, _)| (name, 0))
        );
        metrics.resolve_error.fetch_add(2, Ordering::Relaxed);
        assert_eq!(
            metrics.take_drop_counts(),
            expected.map(|(name, _)| { (name, if name == "resolve_error" { 2 } else { 0 }) })
        );
    }

    #[test]
    fn missing_thread_and_invalid_address_have_separate_counts() {
        init();
        let _guard = METRICS_LOCK.lock().unwrap();
        let no_thread_before = METRICS.no_thread_state.load(Ordering::Relaxed);
        let read_before = METRICS.read_errors.load(Ordering::Relaxed);
        let mut output = [Frame::default(); 1];
        assert_eq!(unwind_thread(0, &mut output, 7), Err(Error::NoThreadState));
        assert_eq!(unwind_thread(usize::MAX, &mut output, 11), Err(Error::Read));
        assert_eq!(
            METRICS.no_thread_state.load(Ordering::Relaxed),
            no_thread_before + 7
        );
        assert_eq!(
            METRICS.read_errors.load(Ordering::Relaxed),
            read_before + 11
        );
    }

    #[test]
    fn chain_without_python_frames_fails_and_counts_empty_stack() {
        init();
        let _guard = METRICS_LOCK.lock().unwrap();
        let before = METRICS.empty_stack.load(Ordering::Relaxed);
        let read_before = METRICS.read_errors.load(Ordering::Relaxed);
        // One skipped frame, like the 3.15 base frame of a thread that runs no Python code.
        #[cfg(Py_3_12)]
        let skipped = {
            let mut frame = [0usize; 16];
            // SAFETY: OWNER is a byte offset within the synthetic frame array.
            unsafe {
                frame
                    .as_mut_ptr()
                    .cast::<u8>()
                    .add(layout::OWNER)
                    .write(SKIP_OWNERS.trailing_zeros() as u8)
            };
            frame
        };
        #[cfg(Py_3_12)]
        let chains = [0, skipped.as_ptr() as usize];
        #[cfg(not(Py_3_12))]
        let chains = [0];
        let mut output = [Frame { code: 1, instr: 2 }; 1];
        for frame in chains {
            #[cfg(not(Py_3_13))]
            let mut cframe = [0usize; 4];
            #[cfg(not(Py_3_13))]
            let frame = {
                set(&mut cframe, layout::CFRAME_FRAME, frame);
                cframe.as_ptr() as usize
            };
            let mut tstate = [0usize; 32];
            set(&mut tstate, layout::THREAD_FRAME, frame);
            assert_eq!(
                unwind_thread(tstate.as_ptr() as usize, &mut output, 13),
                Err(Error::EmptyStack),
                "frame={frame:#x}"
            );
        }
        assert_eq!(output, [Frame { code: 1, instr: 2 }]);
        assert_eq!(
            METRICS.empty_stack.load(Ordering::Relaxed),
            before + 13 * chains.len()
        );
        assert_eq!(METRICS.read_errors.load(Ordering::Relaxed), read_before);
    }

    #[test]
    fn address_overflows_are_recovered_as_read_errors() {
        init();
        // SAFETY: recovery is initialized; the values are live locals.
        unsafe {
            for offset in [0, 1] {
                assert_eq!(read_word::<Kindasafe>(usize::MAX, offset), Err(Error::Read));
                #[cfg(Py_3_12)]
                assert_eq!(read_u8::<Kindasafe>(usize::MAX, offset), Err(Error::Read));
            }
            let value = 0x8123_4567_89ab_cdefusize;
            assert_eq!(
                read_word::<Kindasafe>(&raw const value as usize, 0),
                Ok(value)
            );
            #[cfg(Py_3_12)]
            {
                let value = 0xffu8;
                assert_eq!(
                    read_u8::<Kindasafe>(&raw const value as usize, 0),
                    Ok(value)
                );
            }
        }
    }

    #[test]
    fn recorded_stacks_and_buffer_drops_preserve_period_counts() {
        let _guard = METRICS_LOCK.lock().unwrap();
        let frames = [Frame {
            code: 123,
            instr: 456,
        }; MAX_FRAMES];
        let mut output = [Frame::default(); MAX_FRAMES];
        let mut consumer = consumer().unwrap();

        record_stack(&frames, SampleMetadata { count: 17 });
        assert_eq!(
            consumer.pop_slice(&mut output),
            Ok((MAX_FRAMES, SampleMetadata { count: 17 }))
        );
        assert_eq!(output, frames);

        let before = METRICS.contentions.load(Ordering::Relaxed);
        let mut producer = RECORDS.producer().unwrap();
        record_stack(&frames, SampleMetadata { count: 19 });
        assert_eq!(METRICS.contentions.load(Ordering::Relaxed), before + 19);

        while producer
            .push_slice(&frames, SampleMetadata { count: 1 })
            .is_ok()
        {}
        drop(producer);
        let before = METRICS.buffer_dropped.load(Ordering::Relaxed);
        record_stack(&frames, SampleMetadata { count: 23 });
        assert_eq!(METRICS.buffer_dropped.load(Ordering::Relaxed), before + 23);
        while consumer.pop_slice(&mut output).is_ok() {}
    }

    #[test]
    fn invalid_code_and_read_errors_fail_stack_and_count_failures() {
        let _guard = METRICS_LOCK.lock().unwrap();
        init();
        let code_type = (&raw mut pyo3_ffi::PyCode_Type) as usize;
        let mut code = [0usize; 4];
        set(&mut code, OB_TYPE, code_type);
        let invalid_code_type_before = METRICS.invalid_code_type.load(Ordering::Relaxed);
        let read_errors_before = METRICS.read_errors.load(Ordering::Relaxed);
        let wrong_code = [0usize; 4];
        let code_addr = code.as_ptr() as usize;

        let mut outer = [0usize; 16];
        let mut inner = [0usize; 16];
        set(&mut inner, layout::EXECUTABLE, code_addr);
        set(&mut inner, layout::PREVIOUS, outer.as_ptr() as usize);
        let frame = inner.as_ptr() as usize;
        #[cfg(not(Py_3_13))]
        let mut cframe = [0usize; 4];
        #[cfg(not(Py_3_13))]
        let frame = {
            set(&mut cframe, layout::CFRAME_FRAME, frame);
            cframe.as_ptr() as usize
        };
        let mut tstate = [0usize; 16];
        set(&mut tstate, layout::THREAD_FRAME, frame);
        let tstate = tstate.as_ptr() as usize;

        let mut output = [Frame::default(); 8];
        for (executable, error) in [
            (wrong_code.as_ptr() as usize, Error::InvalidCodeType),
            (0, Error::InvalidCodeType),
            // Reading ob_type in the unmapped null page fails through kindasafe.
            (8, Error::Read),
        ] {
            set(&mut outer, layout::EXECUTABLE, executable);
            assert_eq!(unwind_thread(tstate, &mut output, 1), Err(error));
        }
        assert_eq!(
            METRICS.invalid_code_type.load(Ordering::Relaxed),
            invalid_code_type_before + 2
        );
        assert_eq!(
            METRICS.read_errors.load(Ordering::Relaxed),
            read_errors_before + 1
        );

        // The output slice can be reused after a failed walk.
        set(&mut outer, layout::EXECUTABLE, code_addr);
        let stack = unwind_thread(tstate, &mut output, 1).unwrap();
        assert_eq!(stack.len(), 2);
        assert!(stack.iter().all(|frame| frame.code == code_addr));
        assert_eq!(
            METRICS.invalid_code_type.load(Ordering::Relaxed),
            invalid_code_type_before + 2
        );
        assert_eq!(
            METRICS.read_errors.load(Ordering::Relaxed),
            read_errors_before + 1
        );
    }

    #[cfg(Py_3_12)]
    #[test]
    fn frame_owner_bytes_only_accept_known_owners() {
        init();
        let _guard = METRICS_LOCK.lock().unwrap();
        let invalid_owner_before = METRICS.invalid_frame_owner.load(Ordering::Relaxed);
        let mut code = [0usize; 4];
        set(
            &mut code,
            OB_TYPE,
            (&raw mut pyo3_ffi::PyCode_Type) as usize,
        );
        let code_addr = code.as_ptr() as usize;
        let wrong_code = [0usize; 4];

        let mut outer = [0usize; 16];
        set(&mut outer, layout::EXECUTABLE, code_addr);
        set(&mut outer, layout::INSTR, 22);
        let mut inner = [0usize; 16];
        set(&mut inner, layout::PREVIOUS, outer.as_ptr() as usize);
        set(&mut inner, layout::INSTR, 11);
        // Validate the owner after a valid frame so rejection must fail a partial stack.
        let mut leaf = [0usize; 16];
        set(&mut leaf, layout::EXECUTABLE, code_addr);
        set(&mut leaf, layout::PREVIOUS, inner.as_ptr() as usize);
        set(&mut leaf, layout::INSTR, 7);
        let frame = leaf.as_ptr() as usize;
        #[cfg(not(Py_3_13))]
        let mut cframe = [0usize; 4];
        #[cfg(not(Py_3_13))]
        let frame = {
            set(&mut cframe, layout::CFRAME_FRAME, frame);
            cframe.as_ptr() as usize
        };
        let mut tstate = [0usize; 16];
        set(&mut tstate, layout::THREAD_FRAME, frame);
        let tstate = tstate.as_ptr() as usize;
        let stack = [
            Frame {
                code: code_addr,
                instr: 7,
            },
            Frame {
                code: code_addr,
                instr: 11,
            },
            Frame {
                code: code_addr,
                instr: 22,
            },
        ];
        let skipped_stack = [stack[0], stack[2]];
        let mut output = [Frame::default(); 3];
        let mut invalid_owner_count = 0;
        const PERIODS: usize = 17;

        // Cover every byte, including out-of-range owners that would wrap to a
        // sentinel bit in release builds and unknown owners below 8. Thread,
        // generator, and frame-object owners are 0, 1, and 2 respectively.
        for owner in 0..=u8::MAX {
            let skip = match owner {
                #[cfg(not(Py_3_15))]
                layout::FRAME_OWNED_BY_CSTACK => true,
                #[cfg(Py_3_14)]
                layout::FRAME_OWNED_BY_INTERPRETER => true,
                _ => false,
            };
            // SAFETY: OWNER is a byte offset within the synthetic frame array,
            // and no frame reads are in progress while it is being updated.
            unsafe {
                inner
                    .as_mut_ptr()
                    .cast::<u8>()
                    .add(layout::OWNER)
                    .write(owner)
            };
            for executable in [code_addr, 0, wrong_code.as_ptr() as usize, 8] {
                set(&mut inner, layout::EXECUTABLE, executable);
                let expected = if skip {
                    Ok(&skipped_stack[..])
                } else if owner > 2 {
                    invalid_owner_count += PERIODS;
                    Err(Error::InvalidFrameOwner)
                } else if executable == code_addr {
                    Ok(&stack[..])
                } else if executable == 8 {
                    // Only valid code-frame owners may read the unmapped null page.
                    Err(Error::Read)
                } else {
                    Err(Error::InvalidCodeType)
                };
                assert_eq!(
                    unwind_thread(tstate, &mut output, PERIODS),
                    expected,
                    "owner={owner}, executable={executable:#x}, Python={PY_VERSION:?}"
                );
            }
        }
        assert_eq!(
            METRICS.invalid_frame_owner.load(Ordering::Relaxed),
            invalid_owner_before + invalid_owner_count
        );
    }

    #[test]
    fn frame_limit_accepts_256_and_rejects_257() {
        let _guard = METRICS_LOCK.lock().unwrap();
        let truncated_before = METRICS.truncated.load(Ordering::Relaxed);
        init();
        let code_type = (&raw mut pyo3_ffi::PyCode_Type) as usize;
        let mut code = [0usize; 4];
        set(&mut code, OB_TYPE, code_type);
        let mut frames = vec![[0usize; 16]; MAX_FRAMES + 1];
        for index in 0..frames.len() {
            let previous = frames
                .get(index + 1)
                .map_or(0, |frame| frame.as_ptr() as usize);
            set(&mut frames[index], layout::PREVIOUS, previous);
            set(
                &mut frames[index],
                layout::EXECUTABLE,
                code.as_ptr() as usize,
            );
        }
        let extra_frame = frames[MAX_FRAMES].as_ptr() as usize;
        set(&mut frames[MAX_FRAMES - 1], layout::PREVIOUS, 0);
        let frame = frames[0].as_ptr() as usize;
        #[cfg(not(Py_3_13))]
        let mut cframe = [0usize; 4];
        #[cfg(not(Py_3_13))]
        let frame = {
            set(&mut cframe, layout::CFRAME_FRAME, frame);
            cframe.as_ptr() as usize
        };
        let mut tstate = [0usize; 16];
        set(&mut tstate, layout::THREAD_FRAME, frame);
        let tstate = tstate.as_ptr() as usize;

        let mut output = [Frame::default(); 256];
        assert_eq!(unwind_thread(tstate, &mut [], 1), Err(Error::Truncated));
        assert_eq!(
            unwind_thread(tstate, &mut output[..255], 1),
            Err(Error::Truncated)
        );
        assert_eq!(
            METRICS.truncated.load(Ordering::Relaxed),
            truncated_before + 2
        );
        let stack = unwind_thread(tstate, &mut output, 1).unwrap();
        assert_eq!(stack.len(), MAX_FRAMES);
        assert!(stack.iter().all(|frame| {
            *frame
                == Frame {
                    code: code.as_ptr() as usize,
                    instr: 0,
                }
        }));

        set(&mut frames[MAX_FRAMES - 1], layout::PREVIOUS, extra_frame);
        assert_eq!(unwind_thread(tstate, &mut output, 1), Err(Error::Truncated));
        assert_eq!(
            METRICS.truncated.load(Ordering::Relaxed),
            truncated_before + 3
        );
    }
}

/// Synthetic frame chains, read through either reader.
#[cfg(test)]
mod chain {
    use super::*;
    use std::{vec, vec::Vec};

    // Unit tests do not link libpython. Only this symbol's address is used, never its contents.
    const TYPE_WORDS: usize = size_of::<pyo3_ffi::PyTypeObject>() / size_of::<usize>();
    #[unsafe(export_name = "PyCode_Type")]
    static mut CODE_TYPE: [usize; TYPE_WORDS] = [0; TYPE_WORDS];

    pub(super) fn set(memory: &mut [usize], offset: usize, value: usize) {
        assert_eq!(offset % size_of::<usize>(), 0);
        memory[offset / size_of::<usize>()] = value;
    }

    fn set_byte(memory: &mut [usize], offset: usize, value: u8) {
        let word = &mut memory[offset / size_of::<usize>()];
        let mut bytes = word.to_ne_bytes();
        bytes[offset % size_of::<usize>()] = value;
        *word = usize::from_ne_bytes(bytes);
    }

    /// A frame of a [`Chain`]: a code frame, or one the walker skips.
    #[derive(Clone, Copy)]
    pub(super) enum Kind {
        Code,
        /// A frame owned by the C stack or the interpreter, from 3.12.
        #[cfg(Py_3_12)]
        Shim,
        /// 3.11: a thread's frame before its first traceable instruction.
        #[cfg(not(Py_3_12))]
        Incomplete,
    }

    /// A thread state and its chain, innermost frame first, all frames running one code.
    pub(super) struct Chain {
        tstate: Vec<usize>,
        _cframe: Vec<usize>,
        frames: Vec<Vec<usize>>,
        instrs: Vec<usize>,
        code: Vec<usize>,
    }

    impl Chain {
        pub(super) fn new(kinds: &[Kind]) -> Self {
            let mut code = vec![0usize; 64];
            set(&mut code, OB_TYPE, (&raw const CODE_TYPE) as usize);
            // 3.11: the first traceable instruction is the second.
            #[cfg(not(Py_3_12))]
            set_byte(&mut code, layout::CO_FIRSTTRACEABLE, 1);
            let code_addr = code.as_ptr() as usize;
            let mut frames: Vec<Vec<usize>> = kinds.iter().map(|_| vec![0usize; 16]).collect();
            let mut instrs = vec![0; frames.len()];
            for index in (0..frames.len()).rev() {
                let previous = frames
                    .get(index + 1)
                    .map_or(0, |frame| frame.as_ptr() as usize);
                let frame = &mut frames[index];
                set(frame, layout::PREVIOUS, previous);
                set(frame, layout::EXECUTABLE, code_addr);
                instrs[index] = code_addr + layout::CO_CODE_ADAPTIVE + 2 * index + 2;
                match kinds[index] {
                    Kind::Code => {}
                    #[cfg(Py_3_12)]
                    Kind::Shim => {
                        set_byte(frame, layout::OWNER, SKIP_OWNERS.trailing_zeros() as u8)
                    }
                    #[cfg(not(Py_3_12))]
                    Kind::Incomplete => instrs[index] = code_addr + layout::CO_CODE_ADAPTIVE,
                }
                set(frame, layout::INSTR, instrs[index]);
            }
            let first = frames.first().map_or(0, |frame| frame.as_ptr() as usize);
            let mut tstate = vec![0usize; 32];
            #[cfg(Py_3_13)]
            let cframe = {
                set(&mut tstate, layout::THREAD_FRAME, first);
                vec![]
            };
            #[cfg(not(Py_3_13))]
            let cframe = {
                let mut cframe = vec![0usize; 4];
                set(&mut cframe, layout::CFRAME_FRAME, first);
                set(&mut tstate, layout::THREAD_FRAME, cframe.as_ptr() as usize);
                cframe
            };
            Self {
                tstate,
                _cframe: cframe,
                frames,
                instrs,
                code,
            }
        }

        pub(super) fn tstate(&self) -> usize {
            self.tstate.as_ptr() as usize
        }

        /// The frames the walker reports for the frames at `indices`.
        pub(super) fn frames(&self, indices: impl IntoIterator<Item = usize>) -> Vec<Frame> {
            let code = self.code.as_ptr() as usize;
            indices
                .into_iter()
                .map(|index| Frame {
                    code,
                    instr: self.instrs[index],
                })
                .collect()
        }

        /// Clears the thread state's current frame (or, before 3.13, its cframe pointer).
        pub(super) fn clear_current(&mut self) {
            set(&mut self.tstate, layout::THREAD_FRAME, 0);
        }

        pub(super) fn frame_mut(&mut self, index: usize) -> &mut [usize] {
            &mut self.frames[index]
        }
    }

    /// Walks the chain with `M`, visiting at most `MAX` frames.
    pub(super) fn walk<M: Memory, const MAX: usize>(
        chain: &Chain,
        output: &mut [Frame],
    ) -> Result<(Vec<Frame>, bool), Error> {
        // SAFETY: the chain's memory is live and unchanged during the walk; kindasafe recovery
        // is initialized for a checked reader.
        let stack = unsafe { unwind_thread_state::<M, MAX>(chain.tstate(), output) }?;
        Ok((stack.frames.to_vec(), stack.truncated))
    }

    fn walks_partial_stacks<M: Memory>() {
        let chain = Chain::new(&[Kind::Code; 5]);
        let mut output = [Frame::default(); 8];
        assert_eq!(
            walk::<M, 8>(&chain, &mut output),
            Ok((chain.frames(0..5), false))
        );
        assert_eq!(
            walk::<M, 5>(&chain, &mut output),
            Ok((chain.frames(0..5), false))
        );
        // The visit limit and a full output keep the innermost frames.
        assert_eq!(
            walk::<M, 3>(&chain, &mut output),
            Ok((chain.frames(0..3), true))
        );
        assert_eq!(
            walk::<M, 8>(&chain, &mut output[..2]),
            Ok((chain.frames(0..2), true))
        );
        assert_eq!(walk::<M, 0>(&chain, &mut output), Ok((vec![], true)));
        assert_eq!(walk::<M, 8>(&chain, &mut []), Ok((vec![], true)));
        assert_eq!(
            walk::<M, 8>(&Chain::new(&[]), &mut output),
            Err(Error::EmptyStack)
        );
        // SAFETY: no thread state is read.
        let none = unsafe { unwind_thread_state::<M, 8>(0, &mut output) };
        assert_eq!(none, Err(Error::NoThreadState));
        let mut chain = Chain::new(&[Kind::Code]);
        chain.clear_current();
        assert_eq!(walk::<M, 8>(&chain, &mut output), Err(Error::EmptyStack));
    }

    #[cfg(Py_3_12)]
    fn skipped_frames_count_toward_the_visit_limit<M: Memory>() {
        use Kind::{Code, Shim};
        let chain = Chain::new(&[Shim, Code, Shim, Shim, Code, Shim]);
        let mut output = [Frame::default(); 8];
        assert_eq!(
            walk::<M, 6>(&chain, &mut output),
            Ok((chain.frames([1, 4]), false))
        );
        assert_eq!(
            walk::<M, 4>(&chain, &mut output),
            Ok((chain.frames([1]), true))
        );
        // A full output truncates only before another code frame.
        assert_eq!(
            walk::<M, 6>(&chain, &mut output[..2]),
            Ok((chain.frames([1, 4]), false))
        );
        assert_eq!(
            walk::<M, 6>(&chain, &mut output[..1]),
            Ok((chain.frames([1]), true))
        );
        assert_eq!(
            walk::<M, 6>(&Chain::new(&[Shim]), &mut output),
            Err(Error::EmptyStack)
        );
    }

    #[cfg(not(Py_3_12))]
    fn skipped_frames_count_toward_the_visit_limit<M: Memory>() {
        use Kind::{Code, Incomplete};
        let mut chain = Chain::new(&[Incomplete, Code, Incomplete, Code]);
        let mut output = [Frame::default(); 8];
        assert_eq!(
            walk::<M, 4>(&chain, &mut output),
            Ok((chain.frames([1, 3]), false))
        );
        assert_eq!(
            walk::<M, 3>(&chain, &mut output),
            Ok((chain.frames([1]), true))
        );
        // A generator's frame is never incomplete.
        set_byte(
            chain.frame_mut(0),
            layout::OWNER,
            layout::FRAME_OWNED_BY_GENERATOR,
        );
        assert_eq!(
            walk::<M, 4>(&chain, &mut output),
            Ok((chain.frames([0, 1, 3]), false))
        );
    }

    /// The owners whose frames the walker skips, the tag bits it masks off, and frames without
    /// code.
    fn reads_owners_and_executables<M: Memory>() {
        let mut output = [Frame::default(); 2];
        #[cfg(Py_3_12)]
        {
            #[cfg(not(Py_3_14))]
            let skipped = [layout::FRAME_OWNED_BY_CSTACK];
            #[cfg(all(Py_3_14, not(Py_3_15)))]
            let skipped = [
                layout::FRAME_OWNED_BY_CSTACK,
                layout::FRAME_OWNED_BY_INTERPRETER,
            ];
            #[cfg(Py_3_15)]
            let skipped = [layout::FRAME_OWNED_BY_INTERPRETER];
            // Thread, generator and frame object come first.
            assert!(skipped.iter().all(|&owner| owner > 2));
            for owner in 0..=MAX_OWNER {
                let mut chain = Chain::new(&[Kind::Code]);
                set_byte(chain.frame_mut(0), layout::OWNER, owner);
                let expected = if skipped.contains(&owner) {
                    Err(Error::EmptyStack)
                } else {
                    Ok((chain.frames([0]), false))
                };
                assert_eq!(walk::<M, 2>(&chain, &mut output), expected, "owner {owner}");
            }
        }
        let mut chain = Chain::new(&[Kind::Code]);
        let code = chain.code.as_ptr() as usize;
        #[cfg(Py_3_14)]
        for tag in 1..=layout::EXECUTABLE_TAG_BITS {
            set(chain.frame_mut(0), layout::EXECUTABLE, code | tag);
            assert_eq!(
                walk::<M, 2>(&chain, &mut output),
                Ok((chain.frames([0]), false)),
                "tag {tag}"
            );
        }
        // A null executable, and one that is not a code object (here, the frame itself).
        let not_code = chain.frames[0].as_ptr() as usize;
        for executable in [0, not_code] {
            set(chain.frame_mut(0), layout::EXECUTABLE, executable);
            assert_eq!(
                walk::<M, 2>(&chain, &mut output),
                Err(Error::InvalidCodeType)
            );
        }
        set(chain.frame_mut(0), layout::EXECUTABLE, code);
        assert_eq!(
            walk::<M, 2>(&chain, &mut output),
            Ok((chain.frames([0]), false))
        );
    }

    #[test]
    fn direct_walks_partial_stacks() {
        walks_partial_stacks::<Direct>();
    }

    #[test]
    fn direct_reads_owners_and_executables() {
        reads_owners_and_executables::<Direct>();
    }

    #[test]
    fn direct_skipped_frames_count_toward_the_visit_limit() {
        skipped_frames_count_toward_the_visit_limit::<Direct>();
    }

    #[cfg(not(miri))]
    #[test]
    fn kindasafe_walks_partial_stacks() {
        // SAFETY: tests preserve kindasafe's handlers and do not install other handlers.
        unsafe { kindasafe_init::init() }.unwrap();
        walks_partial_stacks::<Kindasafe>();
        skipped_frames_count_toward_the_visit_limit::<Kindasafe>();
        reads_owners_and_executables::<Kindasafe>();
    }

    /// The signal handler keeps 3.11's incomplete frames, and fails a stack it truncates.
    #[cfg(not(miri))]
    #[test]
    fn the_signal_handler_keeps_incomplete_frames_and_fails_truncated_stacks() {
        // SAFETY: tests preserve kindasafe's handlers and do not install other handlers.
        unsafe { kindasafe_init::init() }.unwrap();
        #[cfg(Py_3_12)]
        let (kinds, kept) = ([Kind::Code; 3], 0..3);
        #[cfg(not(Py_3_12))]
        let (kinds, kept) = ([Kind::Incomplete, Kind::Code, Kind::Incomplete], 0..3);
        let chain = Chain::new(&kinds);
        let mut output = [Frame::default(); 3];
        let expected = chain.frames(kept);
        assert_eq!(
            unwind_thread(chain.tstate(), &mut output, 1),
            Ok(&expected[..])
        );
        assert_eq!(
            unwind_thread(chain.tstate(), &mut output[..2], 1),
            Err(Error::Truncated)
        );
    }
}
