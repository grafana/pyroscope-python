#![no_std]

//! Walks the CPython frame chain of a thread from a signal handler into a caller-provided slice.
//! No allocation, no locks, no recursion.
//!
//! The handler records only code object addresses. Names are resolved later on a normal thread
//! using kindasafe under its recovery and source-borrow preconditions. An address alone does
//! not establish lifetime or object identity; deferred reads can observe reused or changing memory.
//!
//! Initialize kindasafe recovery and `pyroscope_python_thread_state`, install a [`Recorder`],
//! invoke [`handler`] from a `SIGPROF` callback, and drain with [`Recorder::consumer`].
//! Everything the handler runs lives in this crate; `pyroscope_python_thread_state` holds only
//! the init-time search.
//! Each record contains the interrupted thread's frames, innermost first, and its sampling-period
//! count. The recorder's [`FrameFormat`] says whether a frame keeps its instruction, which only
//! the line of the last instruction needs, or its code object alone.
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

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod thread_state;

use alloc::boxed::Box;
use core::ptr::{self, NonNull};
use pyroscope_python_offsets as layout;
use pyroscope_ringbuffer::{self as ringbuffer, CapacityError, Full, RingBuffer};

pub use layout::{OB_TYPE, PY_VERSION};
pub use ringbuffer::PopError;

use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};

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
    /// `prev_instr` on 3.11 and 3.12, `instr_ptr` from 3.13. Recorded only in
    /// [`FrameFormat::CodeAndInstruction`]; zero when read back in [`FrameFormat::Code`].
    pub instr: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleMetadata {
    /// Number of sampling periods represented by this delivery, including overruns.
    /// A recorded count saturates at `u32::MAX`; one plus a POSIX timer overrun, an `int`, fits.
    pub count: usize,
}

/// What a [`Recorder`] keeps of each frame. A recorded stack takes one word for its depth and
/// count plus [`FrameFormat::words`] per frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameFormat {
    /// The code object alone: enough for names, file names and first lines.
    Code,
    /// The code object and the instruction, for the line of the last instruction.
    CodeAndInstruction,
}

impl FrameFormat {
    /// Words recorded per frame.
    pub const fn words(self) -> usize {
        match self {
            FrameFormat::Code => 1,
            FrameFormat::CodeAndInstruction => 2,
        }
    }
}

/// Smallest [`Recorder`] capacity in words: one stack of [`MAX_FRAMES`] fits in either format.
pub const MIN_CAPACITY: usize = (1 + MAX_FRAMES * 2).next_power_of_two();

struct Records {
    ring: RingBuffer,
    format: FrameFormat,
}

/// The records of the installed [`Recorder`]. A handler takes them while it pushes and puts them
/// back, so a nested or concurrent handler finds null and drops its stack.
static RECORDS: AtomicPtr<Records> = AtomicPtr::new(ptr::null_mut());
/// Set while a [`Recorder`] exists, and for good once one leaked its records.
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// Dropping a [`Recorder`] waits about this long for a handler to put the records back.
const RECLAIM_ATTEMPTS: u32 = 1000;
const RECLAIM_INTERVAL: libc::timespec = libc::timespec {
    tv_sec: 0,
    tv_nsec: 1_000_000,
};

/// Owns the buffer [`handler`] records into. At most one exists at a time.
///
/// Dropping it waits until no handler holds the buffer, then frees it. Remove the signal handler
/// first, so that only handlers already running can still take the buffer; each holds it for one
/// push. If one still holds it after about a second, the drop leaks the buffer instead, and no
/// recorder can be installed afterwards.
pub struct Recorder {
    records: NonNull<Records>,
    /// Scratch space for decoding one record.
    words: Box<[u64]>,
}

// SAFETY: the recorder owns its records like a `Box`, and `Records` is `Send + Sync`.
unsafe impl Send for Recorder {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecorderError {
    /// Another recorder exists, or an earlier one leaked its buffer.
    AlreadyInstalled,
    /// The capacity is not a power of two of at least [`MIN_CAPACITY`] words.
    Capacity,
    /// The buffer could not be allocated.
    Alloc,
}

impl Recorder {
    /// Allocates `capacity` words and makes [`handler`] record into them in `format`.
    pub fn install(capacity: usize, format: FrameFormat) -> Result<Recorder, RecorderError> {
        if capacity < MIN_CAPACITY {
            return Err(RecorderError::Capacity);
        }
        let ring = RingBuffer::new(capacity).map_err(|error| match error {
            CapacityError::NotPowerOfTwo => RecorderError::Capacity,
            CapacityError::Alloc => RecorderError::Alloc,
        })?;
        // Acquire: the previous recorder freed its records before it cleared the flag.
        if INSTALLED
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(RecorderError::AlreadyInstalled);
        }
        let records = NonNull::from(Box::leak(Box::new(Records { ring, format })));
        // Release: a handler that takes the records sees them initialized.
        RECORDS.store(records.as_ptr(), Ordering::Release);
        Ok(Recorder {
            records,
            words: alloc::vec![0; MAX_FRAMES * 2].into_boxed_slice(),
        })
    }

    pub fn format(&self) -> FrameFormat {
        self.records().format
    }

    /// The number of words, headers included.
    pub fn capacity(&self) -> usize {
        self.records().ring.capacity()
    }

    /// Reads the recorded stacks.
    pub fn consumer(&mut self) -> Consumer<'_> {
        // SAFETY: the records live until the recorder is dropped.
        let records = unsafe { self.records.as_ref() };
        Consumer {
            ring: records
                .ring
                .consumer()
                .expect("the recorder is the only consumer"),
            format: records.format,
            words: &mut self.words,
        }
    }

    fn records(&self) -> &Records {
        // SAFETY: the records live until the recorder is dropped.
        unsafe { self.records.as_ref() }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let records = self.records.as_ptr();
        for _ in 0..RECLAIM_ATTEMPTS {
            // Acquire: the pushes of the handler that put the records back happen before the free.
            if RECORDS
                .compare_exchange(
                    records,
                    ptr::null_mut(),
                    Ordering::Acquire,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                // SAFETY: the records came from `Box::leak`; no handler holds them or can take
                // them any more.
                drop(unsafe { Box::from_raw(records) });
                // Release: see `install`.
                INSTALLED.store(false, Ordering::Release);
                return;
            }
            // SAFETY: plain sleep; an interrupted one only shortens an attempt.
            unsafe { libc::nanosleep(&RECLAIM_INTERVAL, ptr::null_mut()) };
        }
        // A handler still holds the records. Leak them, and keep INSTALLED set so that no other
        // recorder is published before that handler puts these back.
    }
}

/// Reads the stacks recorded by [`handler`].
pub struct Consumer<'a> {
    ring: ringbuffer::Consumer<'a>,
    format: FrameFormat,
    words: &'a mut [u64],
}

impl Consumer<'_> {
    /// Copies the next stack into `frames`, innermost first, and returns its depth and metadata.
    /// A stack deeper than `frames` stays in the buffer.
    pub fn pop(&mut self, frames: &mut [Frame]) -> Result<(usize, SampleMetadata), PopError> {
        let per_frame = self.format.words();
        let room = frames.len().saturating_mul(per_frame).min(self.words.len());
        let (len, count) =
            self.ring
                .pop_slice(&mut self.words[..room])
                .map_err(|error| match error {
                    PopError::TooSmall { needed } => PopError::TooSmall {
                        needed: needed / per_frame,
                    },
                    error => error,
                })?;
        let words = &self.words[..len];
        match self.format {
            FrameFormat::Code => {
                for (frame, &code) in frames.iter_mut().zip(words) {
                    *frame = Frame {
                        code: code as usize,
                        instr: 0,
                    };
                }
            }
            FrameFormat::CodeAndInstruction => {
                for (frame, &[code, instr]) in frames.iter_mut().zip(words.as_chunks::<2>().0) {
                    *frame = Frame {
                        code: code as usize,
                        instr: instr as usize,
                    };
                }
            }
        }
        let count = count as usize;
        Ok((len / per_frame, SampleMetadata { count }))
    }
}

/// Unwinds the interrupted thread into the installed [`Recorder`]. Requires successful recovery
/// initialization and both recovery signals to remain unblocked, as documented by [`unwind`].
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
    // Taking the records makes this the only producer until they are put back.
    let records = RECORDS.swap(ptr::null_mut(), Ordering::Acquire);
    if records.is_null() {
        // A nested or concurrent handler holds them, or no recorder is installed.
        METRICS
            .contentions
            .fetch_add(metadata.count, Ordering::Relaxed);
        return;
    }
    // SAFETY: a recorder frees its records only after taking them back from RECORDS.
    let pushed = push(unsafe { &*records }, frames, metadata.count);
    // Release: a dropping recorder frees the records only after this push.
    RECORDS.store(records, Ordering::Release);
    if let Err(reason) = pushed {
        reason.fetch_add(metadata.count, Ordering::Relaxed);
    }
}

/// Returns the counter of the drop reason if the stack was not published.
fn push(records: &Records, frames: &[Frame], count: usize) -> Result<(), &'static AtomicUsize> {
    // Holding the records already excludes other producers.
    let Some(mut producer) = records.ring.producer() else {
        return Err(&METRICS.contentions);
    };
    let count = u32::try_from(count).unwrap_or(u32::MAX);
    let pushed = match records.format {
        FrameFormat::Code => producer.push_with(frames.len(), count, |i| [frames[i].code as u64]),
        FrameFormat::CodeAndInstruction => producer.push_with(frames.len(), count, |i| {
            let frame = &frames[i];
            [frame.code as u64, frame.instr as u64]
        }),
    };
    pushed.map_err(|Full| &METRICS.buffer_dropped)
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

// Serialize tests that inspect the process-wide counters or install a recorder.
#[cfg(test)]
static METRICS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

// Runs under Miri too: no kindasafe and no CPython symbols.
#[cfg(test)]
mod recorder_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn handlers_racing_the_drop_never_touch_freed_records() {
        let _guard = METRICS_LOCK.lock().unwrap();
        const PUSHES: usize = if cfg!(miri) { 40 } else { 20_000 };
        for format in [FrameFormat::Code, FrameFormat::CodeAndInstruction] {
            let mut recorder = Recorder::install(MIN_CAPACITY, format).unwrap();
            let started = Arc::new(AtomicBool::new(false));
            let handlers: std::vec::Vec<_> = (0..2)
                .map(|seed| {
                    let started = started.clone();
                    std::thread::spawn(move || {
                        let frames = [Frame {
                            code: 64 * (seed + 1),
                            instr: seed,
                        }; 8];
                        for i in 0..PUSHES {
                            record_stack(&frames, SampleMetadata { count: 1 });
                            if i == 0 {
                                started.store(true, Ordering::Release);
                            }
                        }
                    })
                })
                .collect();
            while !started.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            let mut frames = [Frame::default(); 8];
            let mut consumer = recorder.consumer();
            for _ in 0..PUSHES / 4 {
                if let Ok((depth, metadata)) = consumer.pop(&mut frames) {
                    assert_eq!((depth, metadata.count), (8, 1));
                    assert!(frames.iter().all(|frame| *frame == frames[0]));
                    let seed = frames[0].code / 64 - 1;
                    let instr = if format == FrameFormat::Code { 0 } else { seed };
                    assert_eq!(frames[0].instr, instr);
                }
            }
            drop(consumer);
            // Handlers are still pushing: the drop must wait for whichever holds the records.
            drop(recorder);
            for handler in handlers {
                handler.join().unwrap();
            }
            assert!(RECORDS.load(Ordering::Relaxed).is_null());
        }
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use std::vec;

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

    fn stack(depth: usize, seed: usize) -> vec::Vec<Frame> {
        (0..depth)
            .map(|i| Frame {
                code: 0x1000 * (seed + 1) + 16 * i,
                instr: usize::MAX - seed - i,
            })
            .collect()
    }

    fn stored(frames: &[Frame], format: FrameFormat) -> vec::Vec<Frame> {
        frames
            .iter()
            .map(|frame| Frame {
                code: frame.code,
                instr: if format == FrameFormat::Code {
                    0
                } else {
                    frame.instr
                },
            })
            .collect()
    }

    const FORMATS: [FrameFormat; 2] = [FrameFormat::Code, FrameFormat::CodeAndInstruction];

    #[test]
    fn recorded_stacks_keep_frames_and_counts_in_each_format() {
        let _guard = METRICS_LOCK.lock().unwrap();
        let mut output = [Frame::default(); MAX_FRAMES];
        for format in FORMATS {
            let mut recorder = Recorder::install(MIN_CAPACITY, format).unwrap();
            assert_eq!(
                (recorder.format(), recorder.capacity()),
                (format, MIN_CAPACITY)
            );
            let mut consumer = recorder.consumer();
            for (depth, count) in [
                (1, 1),
                (MAX_FRAMES, 17),
                (3, u32::MAX as usize),
                (2, 1 << 31),
            ] {
                let frames = stack(depth, count);
                record_stack(&frames, SampleMetadata { count });
                assert_eq!(
                    consumer.pop(&mut output),
                    Ok((depth, SampleMetadata { count })),
                    "{format:?}"
                );
                assert_eq!(output[..depth], stored(&frames, format), "{format:?}");
            }
            assert_eq!(consumer.pop(&mut output), Err(PopError::Empty));

            record_stack(&stack(3, 5), SampleMetadata { count: 5 });
            assert_eq!(
                consumer.pop(&mut output[..2]),
                Err(PopError::TooSmall { needed: 3 })
            );
            assert_eq!(
                consumer.pop(&mut output),
                Ok((3, SampleMetadata { count: 5 }))
            );
        }
    }

    #[test]
    fn a_stack_takes_a_header_word_and_its_format_words_per_frame() {
        let _guard = METRICS_LOCK.lock().unwrap();
        let mut output = [Frame::default(); MAX_FRAMES];
        for format in FORMATS {
            for (capacity, depth) in [(MIN_CAPACITY, MAX_FRAMES), (MIN_CAPACITY * 4, 30)] {
                let mut recorder = Recorder::install(capacity, format).unwrap();
                let frames = stack(depth, 1);
                let fits = capacity / (1 + depth * format.words());
                let dropped = METRICS.buffer_dropped.load(Ordering::Relaxed);
                for _ in 0..fits {
                    record_stack(&frames, SampleMetadata { count: 1 });
                }
                assert_eq!(METRICS.buffer_dropped.load(Ordering::Relaxed), dropped);
                record_stack(&frames, SampleMetadata { count: 23 });
                assert_eq!(
                    METRICS.buffer_dropped.load(Ordering::Relaxed),
                    dropped + 23,
                    "{format:?} {capacity} {depth}"
                );
                let mut consumer = recorder.consumer();
                for _ in 0..fits {
                    assert_eq!(
                        consumer.pop(&mut output),
                        Ok((depth, SampleMetadata { count: 1 }))
                    );
                }
                assert_eq!(consumer.pop(&mut output), Err(PopError::Empty));
            }
        }
    }

    #[test]
    fn a_handler_without_the_records_counts_a_contention() {
        let _guard = METRICS_LOCK.lock().unwrap();
        let frames = stack(4, 0);
        let before = METRICS.contentions.load(Ordering::Relaxed);
        // No recorder is installed.
        record_stack(&frames, SampleMetadata { count: 3 });
        assert_eq!(METRICS.contentions.load(Ordering::Relaxed), before + 3);

        let mut recorder = Recorder::install(MIN_CAPACITY, FrameFormat::Code).unwrap();
        // A nested or concurrent handler holds the records.
        let held = RECORDS.swap(ptr::null_mut(), Ordering::Acquire);
        record_stack(&frames, SampleMetadata { count: 19 });
        RECORDS.store(held, Ordering::Release);
        assert_eq!(METRICS.contentions.load(Ordering::Relaxed), before + 22);
        assert_eq!(
            recorder.consumer().pop(&mut [Frame::default(); 4]),
            Err(PopError::Empty)
        );
    }

    #[test]
    fn only_one_recorder_of_a_valid_capacity_is_installed() {
        let _guard = METRICS_LOCK.lock().unwrap();
        for capacity in [0, MIN_CAPACITY / 2, MIN_CAPACITY + 1, 3 * MIN_CAPACITY] {
            assert_eq!(
                Recorder::install(capacity, FrameFormat::Code).err(),
                Some(RecorderError::Capacity),
                "{capacity}"
            );
        }
        assert_eq!(
            Recorder::install(1 << (usize::BITS - 1), FrameFormat::Code).err(),
            Some(RecorderError::Alloc)
        );
        let recorder = Recorder::install(MIN_CAPACITY, FrameFormat::Code).unwrap();
        assert_eq!(
            Recorder::install(MIN_CAPACITY, FrameFormat::CodeAndInstruction).err(),
            Some(RecorderError::AlreadyInstalled)
        );
        drop(recorder);
        assert!(RECORDS.load(Ordering::Relaxed).is_null());
        let recorder =
            Recorder::install(MIN_CAPACITY * 2, FrameFormat::CodeAndInstruction).unwrap();
        assert_eq!(recorder.capacity(), MIN_CAPACITY * 2);
    }

    #[test]
    fn dropping_the_recorder_waits_for_the_handler_that_holds_its_records() {
        let _guard = METRICS_LOCK.lock().unwrap();
        static RETURNED: AtomicBool = AtomicBool::new(false);
        let mut recorder = Recorder::install(MIN_CAPACITY, FrameFormat::Code).unwrap();
        let (taken, take) = std::sync::mpsc::channel();
        let handler = std::thread::spawn(move || {
            let held = RECORDS.swap(ptr::null_mut(), Ordering::Acquire);
            assert!(!held.is_null());
            taken.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
            // SAFETY: held like a handler does; the recorder cannot free the records meanwhile.
            let pushed = push(unsafe { &*held }, &stack(2, 0), 1);
            RETURNED.store(true, Ordering::Relaxed);
            RECORDS.store(held, Ordering::Release);
            pushed.is_ok()
        });
        take.recv().unwrap();
        assert_eq!(
            recorder.consumer().pop(&mut [Frame::default(); 2]),
            Err(PopError::Empty)
        );
        drop(recorder);
        // The drop returned only after the handler put the records back.
        assert!(RETURNED.load(Ordering::Relaxed));
        assert!(handler.join().unwrap());
        assert!(RECORDS.load(Ordering::Relaxed).is_null());
        drop(Recorder::install(MIN_CAPACITY, FrameFormat::Code).unwrap());
    }

    #[test]
    fn a_recorder_held_past_the_deadline_is_leaked_and_blocks_new_ones() {
        let _guard = METRICS_LOCK.lock().unwrap();
        let recorder = Recorder::install(MIN_CAPACITY, FrameFormat::Code).unwrap();
        let held = RECORDS.swap(ptr::null_mut(), Ordering::Acquire);
        drop(recorder);
        assert_eq!(
            Recorder::install(MIN_CAPACITY, FrameFormat::Code).err(),
            Some(RecorderError::AlreadyInstalled)
        );
        // The late handler finds its leaked records alive.
        // SAFETY: the dropped recorder leaked the records.
        assert!(push(unsafe { &*held }, &stack(2, 0), 1).is_ok());
        RECORDS.store(held, Ordering::Release);

        // Reclaim them so that the other tests can install recorders.
        assert_eq!(RECORDS.swap(ptr::null_mut(), Ordering::Acquire), held);
        // SAFETY: nothing else refers to the leaked records.
        drop(unsafe { Box::from_raw(held) });
        INSTALLED.store(false, Ordering::Release);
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
