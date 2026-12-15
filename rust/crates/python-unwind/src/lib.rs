#![no_std]

//! Walks the CPython frame chain of a thread from a signal handler into a caller-provided slice.
//! No allocation, no locks, no recursion.
//!
//! The handler records only code object addresses. Names are resolved later on a normal thread
//! using kindasafe under its recovery and source-borrow preconditions. An address alone does
//! not establish lifetime or object identity; deferred reads can observe reused or changing memory.
//!
//! Initialize kindasafe recovery and `pyroscope_python_thread_state`, invoke [`handler`] from a
//! `SIGPROF` callback, and drain with [`consumer`]. Everything the handler runs lives in this
//! crate; `pyroscope_python_thread_state` holds only the init-time search. The callback reads only
//! the sample count and the thread's [`TracingContext`] before calling the handler.
//! Each record contains the interrupted thread's frames, innermost first, its sampling-period count
//! and the [`TracingContext`] the signal callback read for it.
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

pub mod thread_state;

use pyroscope_python_offsets as layout;
use pyroscope_ringbuffer::{PopError, RingBuffer};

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

/// The tracing context of the sampled thread when the signal arrived: the span it was running
/// and that span's trace. The SDK keeps it in pthread specifics and the signal callback reads
/// it before calling [`handler`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TracingContext {
    /// W3C span ID. Zero is not a valid span ID and means that the thread had no context.
    pub span_id: u64,
    /// Index of the span name in the SDK's span name registry, zero if none.
    pub span_name: u64,
    /// W3C trace ID, zero if none.
    pub trace_id: u128,
}

impl TracingContext {
    pub const NONE: TracingContext = TracingContext {
        span_id: 0,
        span_name: 0,
        trace_id: 0,
    };

    pub fn is_set(&self) -> bool {
        self.span_id != 0
    }

    fn encode(&self) -> [Frame; CONTEXT_SLOTS] {
        [
            Frame {
                code: self.span_id as usize,
                instr: self.span_name as usize,
            },
            Frame {
                code: (self.trace_id >> 64) as usize,
                instr: self.trace_id as u64 as usize,
            },
        ]
    }

    fn decode(slots: &[Frame]) -> TracingContext {
        let [span, trace] = slots else {
            unreachable!("a tracing context takes {CONTEXT_SLOTS} slots");
        };
        TracingContext {
            span_id: span.code as u64,
            span_name: span.instr as u64,
            trace_id: (trace.code as u128) << 64 | trace.instr as u128,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleMetadata {
    /// Number of sampling periods represented by this delivery, including overruns.
    pub count: usize,
    /// The interrupted thread's tracing context, [`TracingContext::NONE`] if it had none.
    pub context: TracingContext,
}

/// The ring buffer keeps a record's header in its length slot, so the header stays one word to
/// keep slots small. A set tracing context travels as [`CONTEXT_SLOTS`] values ahead of the
/// frames and costs nothing to samples without one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    count: u32,
    traced: bool,
}

const _: () = assert!(size_of::<Header>() <= size_of::<usize>());
// The context is stored in frame words.
const _: () = assert!(size_of::<usize>() == size_of::<u64>());

/// Frame-sized slots that carry a tracing context.
const CONTEXT_SLOTS: usize = 2;

/// Maximum number of values in one record: a tracing context and [`MAX_FRAMES`] frames.
pub const MAX_RECORD: usize = CONTEXT_SLOTS + MAX_FRAMES;

/// Storage for one popped record.
pub type RecordBuffer = [Frame; MAX_RECORD];

const SLOTS: usize = 1 << 16;

static RECORDS: RingBuffer<Frame, SLOTS, Header> = RingBuffer::new();

/// Reads the records the handler wrote.
pub struct Consumer(pyroscope_ringbuffer::Consumer<'static, Frame, SLOTS, Header>);

/// One recorded stack.
#[derive(Debug, PartialEq, Eq)]
pub struct Sample<'a> {
    /// The interrupted thread's frames, innermost first.
    pub frames: &'a [Frame],
    pub metadata: SampleMetadata,
}

impl Consumer {
    /// Copies the next record into `buf`. `None` if there is none.
    pub fn pop<'a>(&mut self, buf: &'a mut RecordBuffer) -> Option<Sample<'a>> {
        let (len, header) = match self.0.pop_slice(buf) {
            Ok(record) => record,
            Err(PopError::Empty) => return None,
            Err(PopError::TooSmall { .. }) => unreachable!("records fit MAX_RECORD"),
        };
        let (context, frames) = if header.traced {
            let (context, frames) = buf[..len].split_at(CONTEXT_SLOTS);
            (TracingContext::decode(context), frames)
        } else {
            (TracingContext::NONE, &buf[..len])
        };
        Some(Sample {
            frames,
            metadata: SampleMetadata {
                count: header.count as usize,
                context,
            },
        })
    }
}

/// `None` if another consumer is active.
pub fn consumer() -> Option<Consumer> {
    RECORDS.consumer().map(Consumer)
}

/// Unwinds the interrupted thread into the ring buffer. Requires successful recovery initialization
/// and both recovery signals to remain unblocked, as documented by [`unwind`].
/// `metadata.count` is the number of sampling periods represented by this delivery (including overruns).
/// Errors and buffer drops retain the same count as a successfully published stack.
/// A set `metadata.context` is published with the stack.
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
    let traced = metadata.context.is_set();
    let context = metadata.context.encode();
    let context: &[Frame] = if traced { &context } else { &[] };
    let header = Header {
        count: u32::try_from(metadata.count).unwrap_or(u32::MAX),
        traced,
    };
    if producer.push_parts(&[context, frames], header).is_err() {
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

fn unwind_thread(tstate: usize, frames: &mut [Frame], count: usize) -> Result<&[Frame], Error> {
    let result = if tstate == 0 {
        Err(Error::NoThreadState)
    } else {
        walk(tstate, frames)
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

#[inline(always)]
fn current_frame(tstate: usize) -> Result<usize, Error> {
    let frame = read_usize(tstate, layout::THREAD_FRAME)?;
    #[cfg(not(Py_3_13))]
    let frame = read_usize(frame, layout::CFRAME_FRAME)?;
    Ok(frame)
}

fn walk(tstate: usize, frames: &mut [Frame]) -> Result<&[Frame], Error> {
    let code_type = (&raw mut pyo3_ffi::PyCode_Type) as usize;
    let mut frame = current_frame(tstate)?;
    let mut visited = 0;
    let mut pushed = 0;
    while frame != 0 {
        if visited == MAX_FRAMES {
            return Err(Error::Truncated);
        }
        visited += 1;
        let previous = read_usize(frame, layout::PREVIOUS)?;
        #[cfg(Py_3_12)]
        {
            let owner = read_u8(frame, layout::OWNER)?;
            if owner > MAX_OWNER {
                return Err(Error::InvalidFrameOwner);
            }
            if SKIP_OWNERS & (1 << owner) != 0 {
                frame = previous;
                continue;
            }
        }
        let executable = read_usize(frame, layout::EXECUTABLE)? & EXECUTABLE_MASK;
        let instr = read_usize(frame, layout::INSTR)?;

        if executable == 0 || read_usize(executable, OB_TYPE)? != code_type {
            return Err(Error::InvalidCodeType);
        }
        *frames.get_mut(pushed).ok_or(Error::Truncated)? = Frame {
            code: executable,
            instr,
        };
        pushed += 1;
        frame = previous;
    }
    if pushed == 0 {
        // pre 3.15 - current frame null (no python code)
        // 3.15 only the skipped base frame (no python code), or a null frame from a stale tstate
        return Err(Error::EmptyStack); // render as dropped in pprof instead of emtpy stack
    }
    Ok(&frames[..pushed])
}

#[cfg(Py_3_12)]
#[inline(always)]
fn read_u8(base: usize, offset: usize) -> Result<u8, Error> {
    let addr = base.wrapping_add(offset);
    // SAFETY: current-thread frame fields are read under the ownership and recovery
    // preconditions documented at crate level, without forming a source reference.
    unsafe { kindasafe::u8(addr as u64) }.map_err(|_| Error::Read)
}

#[inline(always)]
fn read_usize(base: usize, offset: usize) -> Result<usize, Error> {
    let addr = base.wrapping_add(offset);
    // SAFETY: these are pointer-sized fields of the interrupted thread's retained frame
    // chain/code objects, under the runtime ownership assumptions documented at crate level,
    // or words of its TCB, DTV and TLS blocks, which belong to the interrupted thread.
    // No Rust reference to source memory is created. Recovery initialization, preserved
    // handlers, and unblocked recovery signals are caller preconditions documented at
    // crate level.
    unsafe { kindasafe::u64(addr as u64) }
        .map(|word| word as usize)
        .map_err(|_| Error::Read)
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

    // Unit tests do not link libpython. Only this symbol's address is used, never its contents.
    #[unsafe(export_name = "PyCode_Type")]
    static CODE_TYPE: usize = 0;

    fn set(memory: &mut [usize], offset: usize, value: usize) {
        assert_eq!(offset % size_of::<usize>(), 0);
        memory[offset / size_of::<usize>()] = value;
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
        for offset in [0, 1] {
            assert_eq!(read_usize(usize::MAX, offset), Err(Error::Read));
            #[cfg(Py_3_12)]
            assert_eq!(read_u8(usize::MAX, offset), Err(Error::Read));
        }
        let value = 0x8123_4567_89ab_cdefusize;
        assert_eq!(read_usize(&raw const value as usize, 0), Ok(value));
        #[cfg(Py_3_12)]
        {
            let value = 0xffu8;
            assert_eq!(read_u8(&raw const value as usize, 0), Ok(value));
        }
    }

    fn untraced(count: usize) -> SampleMetadata {
        SampleMetadata {
            count,
            context: TracingContext::NONE,
        }
    }

    #[test]
    fn recorded_stacks_and_buffer_drops_preserve_period_counts() {
        let _guard = METRICS_LOCK.lock().unwrap();
        let frames = [Frame {
            code: 123,
            instr: 456,
        }; MAX_FRAMES];
        let mut output = [Frame::default(); MAX_RECORD];
        let mut consumer = consumer().unwrap();

        record_stack(&frames, untraced(17));
        assert_eq!(
            consumer.pop(&mut output),
            Some(Sample {
                frames: &frames,
                metadata: untraced(17)
            })
        );

        let before = METRICS.contentions.load(Ordering::Relaxed);
        let mut producer = RECORDS.producer().unwrap();
        record_stack(&frames, untraced(19));
        assert_eq!(METRICS.contentions.load(Ordering::Relaxed), before + 19);

        let header = Header {
            count: 1,
            traced: false,
        };
        while producer.push_slice(&frames, header).is_ok() {}
        drop(producer);
        let before = METRICS.buffer_dropped.load(Ordering::Relaxed);
        record_stack(&frames, untraced(23));
        assert_eq!(METRICS.buffer_dropped.load(Ordering::Relaxed), before + 23);
        while consumer.pop(&mut output).is_some() {}
    }

    #[test]
    fn tracing_contexts_stay_with_their_stacks_and_cost_slots_only_when_set() {
        let _guard = METRICS_LOCK.lock().unwrap();
        let mut output = [Frame::default(); MAX_RECORD];
        let mut consumer = consumer().unwrap();
        while consumer.pop(&mut output).is_some() {}
        let deep = [Frame { code: 1, instr: 2 }; MAX_FRAMES];
        let shallow = [Frame { code: 3, instr: 4 }, Frame { code: 5, instr: 6 }];
        let all_bits = TracingContext {
            span_id: u64::MAX,
            span_name: u64::MAX - 1,
            trace_id: u128::MAX - 2,
        };
        let halves = TracingContext {
            span_id: 0x0102_0304_0506_0708,
            span_name: 7,
            trace_id: 0x1112_1314_1516_1718_2122_2324_2526_2728,
        };
        // A span name or trace ID without a span ID is no context.
        let no_span = TracingContext {
            span_id: 0,
            span_name: 9,
            trace_id: 10,
        };
        let records = [
            (&deep[..], all_bits, all_bits),
            (&shallow[..], halves, halves),
            (&shallow[..], no_span, TracingContext::NONE),
            (&deep[..], TracingContext::NONE, TracingContext::NONE),
        ];
        for (count, &(frames, context, _)) in records.iter().enumerate() {
            record_stack(frames, SampleMetadata { count, context });
        }
        for (count, &(frames, _, context)) in records.iter().enumerate() {
            assert_eq!(
                consumer.pop(&mut output),
                Some(Sample {
                    frames,
                    metadata: SampleMetadata { count, context }
                }),
                "record {count}"
            );
        }
        assert_eq!(consumer.pop(&mut output), None);

        // Each record takes a length slot, its frames, and the context slots only if traced.
        let mut fill = |context: TracingContext| {
            let dropped = METRICS.buffer_dropped.load(Ordering::Relaxed);
            let mut records = 0;
            while METRICS.buffer_dropped.load(Ordering::Relaxed) == dropped {
                record_stack(&deep, SampleMetadata { count: 1, context });
                records += 1;
            }
            while consumer.pop(&mut output).is_some() {}
            records - 1
        };
        assert_eq!(fill(TracingContext::NONE), (SLOTS - 1) / (1 + MAX_FRAMES));
        assert_eq!(fill(halves), (SLOTS - 1) / (1 + CONTEXT_SLOTS + MAX_FRAMES));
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
