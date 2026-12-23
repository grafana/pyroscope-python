//! Resolves recorded code addresses on a normal thread of the same process. Layouts are
//! checked against CPython headers; names are copied and line tables are read in place.
//! No Python API is called on a sampled address and no reference to Python memory is formed.
//!
//! A profiler that resolves the frames of its own attached thread reads them with
//! [`Direct`](pyroscope_python_unwind::memory::Direct) loads. The rest is about the Signal
//! profiler, which resolves the frames of other threads later.
//!
//! Session startup initializes recovery. The application must preserve its handlers and keep
//! SIGSEGV/SIGBUS unblocked on the resolver thread. Source ranges must not overlap unrelated
//! live Rust exclusive borrows, including after allocation reuse. These are runtime assumptions,
//! not properties established by a recorded address or by fault recovery. Type and length checks
//! reject many stale reads, but torn reads or address reuse can still misattribute a sample.

use pyroscope_python_offsets as layout;
use std::{
    marker::PhantomData,
    sync::atomic::{AtomicUsize, Ordering},
};

use pyroscope_pprof::{FunctionMirror, ResolvedFrame, StringTable};
use pyroscope_python_unwind::memory::{Memory, Recovering};
use pyroscope_python_unwind::{Frame, MAX_FRAMES, METRICS};

mod lines;
mod strings;

// TODO: expose this
static LINE_RESOLUTION_ERRORS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
mod tests;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid instruction address or offset")]
    InstructionOffset,
    #[error("unexpected Python object type at {0:#x}")]
    ObjectType(usize),
    #[error("invalid Python string representation")]
    Unicode,
    #[error("Python object length exceeds the resolver limit")]
    Length,
    #[error("invalid or truncated Python line table")]
    LineTable,
    #[error("failed to read memory")]
    ReadMemory,
}

#[derive(Debug, Clone, Copy)]
pub enum Lines {
    LastInstruction,
    First,
    NoLine,
}

pub trait Types {
    fn code() -> usize;
    fn string() -> usize;
    fn bytes() -> usize;
}

pub struct PYO3Types;

impl Types for PYO3Types {
    fn code() -> usize {
        (&raw mut pyo3_ffi::PyCode_Type) as usize
    }

    fn string() -> usize {
        (&raw mut pyo3_ffi::PyUnicode_Type) as usize
    }

    fn bytes() -> usize {
        (&raw mut pyo3_ffi::PyBytes_Type) as usize
    }
}

pub struct Resolver<T: Types, M: Memory = Recovering> {
    lines: Lines,
    frames: Vec<ResolvedFrame>,
    // Allocate bounded decoding storage once, before sampling. Re-reading Python memory
    // on every resolution avoids caching identities of freed or reused objects.
    string_bytes: Vec<u8>,
    text: String,
    _types: PhantomData<(T, M)>,
}

impl<T: Types, M: Memory> Resolver<T, M> {
    pub fn new(lines: Lines) -> Self {
        Self {
            lines,
            frames: Vec::with_capacity(MAX_FRAMES),
            // CPython may store every character as UCS4, even for mostly ASCII text.
            string_bytes: vec![0; strings::MAX_STRING_BYTES],
            text: String::with_capacity(strings::MAX_STRING_BYTES),
            _types: PhantomData,
        }
    }

    /// Fails if a name cannot be read. The line is -1 if it is unknown.
    ///
    /// # Safety
    /// Reading the code object of `frame`, its names and its line table must meet the
    /// requirements of `M`.
    pub unsafe fn resolve_frame(
        &mut self,
        frame: &Frame,
        strings: &mut StringTable,
    ) -> Result<ResolvedFrame, Error> {
        check_type::<M>(frame.code, T::code())?;
        let name = strings.add(strings::read::<T, M>(
            word::<M>(frame.code, layout::CO_QUALNAME)?,
            &mut self.string_bytes,
            &mut self.text,
        )?);
        let filename = strings.add(strings::read::<T, M>(
            word::<M>(frame.code, layout::CO_FILENAME)?,
            &mut self.string_bytes,
            &mut self.text,
        )?);
        let line = lines::resolve::<T, M>(frame, self.lines).unwrap_or_else(|_| {
            LINE_RESOLUTION_ERRORS.fetch_add(1, Ordering::Relaxed);
            -1
        });
        Ok(ResolvedFrame {
            function: FunctionMirror { name, filename },
            line,
        })
    }
}

impl<T: Types> Resolver<T> {
    /// Resolves a stack of the Signal profiler. A name that cannot be read can mean that the
    /// code object is gone, so it fails the whole stack.
    pub fn resolve_stack(
        &mut self,
        frames: &[Frame],
        count: usize,
        strings: &mut StringTable,
    ) -> Result<&[ResolvedFrame], Error> {
        self.frames.clear();
        let result = (|| {
            if frames.len() > MAX_FRAMES {
                return Err(Error::Length);
            }
            for frame in frames {
                // SAFETY: recovery and source-borrow assumptions are documented at module level.
                let resolved = unsafe { self.resolve_frame(frame, strings) }?;
                self.frames.push(resolved);
            }
            Ok(())
        })();
        if let Err(error) = result {
            // Discard the entire stack, counting its sampling periods once regardless of depth.
            self.frames.clear();
            METRICS.resolve_error.fetch_add(count, Ordering::Relaxed);
            return Err(error);
        }
        Ok(&self.frames)
    }
}

#[inline(always)]
fn check_type<M: Memory>(address: usize, expected: usize) -> Result<(), Error> {
    if address == 0 || word::<M>(address, layout::OB_TYPE)? != expected {
        return Err(Error::ObjectType(address));
    }
    Ok(())
}

#[inline(always)]
fn word<M: Memory>(address: usize, offset: usize) -> Result<usize, Error> {
    read_u64::<M>(address.wrapping_add(offset)).map(|value| value as usize)
}

#[inline(always)]
fn integer<M: Memory>(address: usize, offset: usize) -> Result<i32, Error> {
    // SAFETY: the callers of `resolve_frame` meet the requirements of `M`.
    // Read exactly the field width without forming a source reference.
    unsafe { M::u32(address.wrapping_add(offset)) }
        .map(|value| value as i32)
        .map_err(|_| Error::ReadMemory)
}

#[inline(always)]
fn read_u8<M: Memory>(addr: usize) -> Result<u8, Error> {
    // SAFETY: the callers of `resolve_frame` meet the requirements of `M`.
    // No Rust reference to the source is created.
    unsafe { M::u8(addr) }.map_err(|_| Error::ReadMemory)
}

#[inline(always)]
fn read_u64<M: Memory>(addr: usize) -> Result<u64, Error> {
    // SAFETY: the callers of `resolve_frame` meet the requirements of `M`.
    // No Rust reference to the source is created.
    unsafe { M::u64(addr) }.map_err(|_| Error::ReadMemory)
}

#[inline(always)]
fn copy_bytes<M: Memory>(address: usize, len: usize, buffer: &mut [u8]) -> Result<&[u8], Error> {
    let bytes = buffer.get_mut(..len).ok_or(Error::Length)?;
    read_into::<M>(address, bytes)?;
    Ok(bytes)
}

#[inline(always)]
fn read_into<M: Memory>(addr: usize, out: &mut [u8]) -> Result<(), Error> {
    // SAFETY: the callers of `resolve_frame` meet the requirements of `M`.
    // The destination is initialized, exclusively borrowed storage, separate from the source.
    // Address calculations wrap; `Recovering` recovers faults from unreadable source addresses.
    // The copy does not form a source reference.
    unsafe { M::slice(out, addr) }.map_err(|_| Error::ReadMemory)
}

#[cfg(test)]
static METRICS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
