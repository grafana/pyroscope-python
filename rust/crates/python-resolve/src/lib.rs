//! Resolves recorded code addresses on a normal thread of the same process. Layouts are
//! checked against CPython headers; names are copied and line tables are read in place.
//! No Python API is called on a sampled address and no reference to Python memory is formed.
//!
//! [`Resolver`] reads memory through its [`Memory`] parameter.
//!
//! With [`Kindasafe`], for the signal sampler's deferred resolution, session startup
//! initializes recovery. The application must preserve its handlers and keep SIGSEGV/SIGBUS
//! unblocked on the resolver thread. Source ranges must not overlap unrelated live Rust
//! exclusive borrows, including after allocation reuse. These are runtime assumptions, not
//! properties established by a recorded address or by fault recovery. Type and length checks
//! reject many stale reads, but torn reads or address reuse can still misattribute a sample.
//!
//! With [`Direct`], for a thread that resolves its own live frames with the GIL held, such as
//! the memory profiler's allocator hooks, the reads are plain loads and the caller guarantees
//! the memory is readable.

use pyroscope_python_offsets as layout;
use std::{
    marker::PhantomData,
    sync::atomic::{AtomicUsize, Ordering},
};

use pyroscope_pprof::{StringTable, ffi::FFIFrame};
pub use pyroscope_python_unwind::{Direct, Kindasafe, Memory};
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

pub struct Resolver<T: Types, M: Memory> {
    lines: Lines,
    frames: Vec<FFIFrame>,
    // Allocate bounded decoding storage once, before sampling. Re-reading Python memory
    // on every resolution avoids caching identities of freed or reused objects.
    string_bytes: Vec<u8>,
    text: String,
    _types: PhantomData<(T, M)>,
}

impl<T: Types> Resolver<T, Kindasafe> {
    /// Resolves `frames`, innermost first. On failure, the whole stack is discarded and its
    /// `count` sampling periods are counted once as resolve errors.
    pub fn resolve_stack(
        &mut self,
        frames: &[Frame],
        count: usize,
        strings: &mut StringTable,
    ) -> Result<&[FFIFrame], Error> {
        // Kindasafe's preconditions are the runtime assumptions documented at crate level.
        self.resolve(frames, count, strings)
    }
}

impl<T: Types> Resolver<T, Direct> {
    /// Like the [`Kindasafe`] resolver's `resolve_stack`, with plain loads.
    ///
    /// # Safety
    ///
    /// The frames' code objects, and the names and line tables they reference, are live and
    /// not mutated while resolved: in practice, the calling thread's own frames, resolved with
    /// the GIL held.
    pub unsafe fn resolve_stack(
        &mut self,
        frames: &[Frame],
        count: usize,
        strings: &mut StringTable,
    ) -> Result<&[FFIFrame], Error> {
        self.resolve(frames, count, strings)
    }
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

    /// Every read below goes through `M`; `resolve_stack` carries `M`'s preconditions.
    fn resolve(
        &mut self,
        frames: &[Frame],
        count: usize,
        strings: &mut StringTable,
    ) -> Result<&[FFIFrame], Error> {
        self.frames.clear();
        let result = (|| {
            if frames.len() > MAX_FRAMES {
                return Err(Error::Length);
            }
            for frame in frames {
                check_type::<M>(frame.code, T::code())?;
                strings::read::<T, M>(
                    word::<M>(frame.code, layout::CO_QUALNAME)?,
                    &mut self.string_bytes,
                    &mut self.text,
                )?;
                let name = strings.add(&self.text);
                strings::read::<T, M>(
                    word::<M>(frame.code, layout::CO_FILENAME)?,
                    &mut self.string_bytes,
                    &mut self.text,
                )?;
                let filename = strings.add(&self.text);
                let line = lines::resolve::<T, M>(frame, self.lines).unwrap_or_else(|_| {
                    LINE_RESOLUTION_ERRORS.fetch_add(1, Ordering::Relaxed);
                    -1
                });
                self.frames.push(FFIFrame {
                    function_name: (&name).into(),
                    file_name: (&filename).into(),
                    line,
                });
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

// The helpers below read through `M` on behalf of `Resolver::resolve_stack`, whose callers
// guarantee `M`'s preconditions for the addresses resolved. None forms a source reference.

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
    let addr = address.wrapping_add(offset);
    // SAFETY: `M`'s preconditions, as above. Read exactly the field width.
    unsafe { M::u32(addr) }
        .map(|value| value as i32)
        .map_err(|_| Error::ReadMemory)
}

#[inline(always)]
fn read_u64<M: Memory>(addr: usize) -> Result<u64, Error> {
    // SAFETY: `M`'s preconditions, as above.
    unsafe { M::usize(addr) }
        .map(|value| value as u64)
        .map_err(|_| Error::ReadMemory)
}

#[inline(always)]
fn copy_bytes<M: Memory>(address: usize, len: usize, buffer: &mut [u8]) -> Result<&[u8], Error> {
    let bytes = buffer.get_mut(..len).ok_or(Error::Length)?;
    read_into::<M>(address, bytes)?;
    Ok(bytes)
}

#[inline(always)]
fn read_into<M: Memory>(addr: usize, out: &mut [u8]) -> Result<(), Error> {
    // SAFETY: `M`'s preconditions, as above. The destination is initialized, exclusively
    // borrowed storage, separate from the source. Address calculations wrap.
    unsafe { M::copy(out, addr) }.map_err(|_| Error::ReadMemory)
}

#[cfg(test)]
static METRICS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
