//! Resolves recorded code addresses on a normal thread of the same process. Layouts are
//! checked against CPython headers; names are copied and line tables are read in place.
//! No Python API is called on a sampled address and no reference to Python memory is formed.
//!
//! The resolver reads through a [`Memory`] reader, a type parameter. The Signal profiler resolves
//! with [`Kindasafe`], as described below. The memory profiler resolves the frames of its own
//! thread with the GIL held, with [`Direct`] plain loads, which do not depend on kindasafe's fault
//! handlers; it borrows compact ASCII names in place and skips the checks against stale or torn
//! memory.
//!
//! For `Kindasafe`, session startup initializes recovery. The application must preserve its
//! handlers and keep SIGSEGV/SIGBUS unblocked on the resolver thread. Source ranges must not
//! overlap unrelated live Rust exclusive borrows, including after allocation reuse. These are
//! runtime assumptions, not properties established by a recorded address or by fault recovery.
//! Type and length checks reject many stale reads, but torn reads or address reuse can still
//! misattribute a sample.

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

/// Resolves frames through the reader `M`.
pub struct Resolver<T: Types, M: Memory = Kindasafe> {
    lines: Lines,
    frames: Vec<FFIFrame>,
    // Allocate bounded decoding storage once, before sampling. Re-reading Python memory
    // on every resolution avoids caching identities of freed or reused objects.
    string_bytes: Vec<u8>,
    text: String,
    _types: PhantomData<(T, M)>,
}

impl<T: Types, M: Memory> Resolver<T, M> {
    pub fn new(lines: Lines) -> Self {
        // An unchecked reader decodes strings in place and resolves frames one at a time.
        let checked = |len| if M::CHECKED { len } else { 0 };
        Self {
            lines,
            frames: Vec::with_capacity(checked(MAX_FRAMES)),
            // CPython may store every character as UCS4, even for mostly ASCII text.
            string_bytes: vec![0; checked(strings::MAX_STRING_BYTES)],
            text: String::with_capacity(strings::MAX_STRING_BYTES),
            _types: PhantomData,
        }
    }

    /// The qualified name of the frame's code.
    ///
    /// # Safety
    ///
    /// `M`'s preconditions hold for the frame's code object and the objects it references,
    /// while the result is used.
    pub unsafe fn function_name(&mut self, frame: &Frame) -> Result<&str, Error> {
        // SAFETY: the caller's contract.
        unsafe {
            check_type::<M>(frame.code, T::code())?;
            self.string(frame.code, layout::CO_QUALNAME)
        }
    }

    /// The file name of the frame's code.
    ///
    /// # Safety
    ///
    /// As for [`Resolver::function_name`].
    pub unsafe fn file_name(&mut self, frame: &Frame) -> Result<&str, Error> {
        // SAFETY: the caller's contract.
        unsafe {
            check_type::<M>(frame.code, T::code())?;
            self.string(frame.code, layout::CO_FILENAME)
        }
    }

    /// The text of the string at `offset` of the code object at `code`.
    ///
    /// # Safety
    ///
    /// `M`'s preconditions hold for the code object and the string, while the result is used.
    #[inline(always)]
    unsafe fn string(&mut self, code: usize, offset: usize) -> Result<&str, Error> {
        // SAFETY (every read below): the caller's contract.
        let address = unsafe { word::<M>(code, offset) }?;
        if let Some(text) = unsafe { strings::in_place::<M>(address) }? {
            return Ok(text);
        }
        unsafe { strings::read::<T, M>(address, &mut self.string_bytes, &mut self.text) }?;
        Ok(&self.text)
    }
}

impl<T: Types> Resolver<T, Kindasafe> {
    pub fn resolve_stack(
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
            // SAFETY (every read below): kindasafe's recovery and the source-borrow assumptions
            // are documented at module level.
            for frame in frames {
                unsafe { check_type::<Kindasafe>(frame.code, T::code()) }?;
                unsafe {
                    strings::read::<T, Kindasafe>(
                        word::<Kindasafe>(frame.code, layout::CO_QUALNAME)?,
                        &mut self.string_bytes,
                        &mut self.text,
                    )
                }?;
                let name = strings.add(&self.text);
                unsafe {
                    strings::read::<T, Kindasafe>(
                        word::<Kindasafe>(frame.code, layout::CO_FILENAME)?,
                        &mut self.string_bytes,
                        &mut self.text,
                    )
                }?;
                let filename = strings.add(&self.text);
                let line = unsafe { lines::resolve::<T, Kindasafe>(frame, self.lines) }
                    .unwrap_or_else(|_| {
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

/// The frame's line as `mode` selects it, -1 for an instruction without one.
///
/// # Safety
///
/// `M`'s preconditions hold for the frame's code object and its line table.
#[inline(always)]
pub unsafe fn line<T: Types, M: Memory>(frame: &Frame, mode: Lines) -> Result<i32, Error> {
    // SAFETY: the caller's contract.
    unsafe { lines::resolve::<T, M>(frame, mode) }
}

// The helpers below read through `M`: each one's safety contract is `M`'s preconditions for
// the memory it reads. None forms a reference to the source.

/// Checks that the object at `address` is not null and, for a checked reader, has the type
/// `expected`. A live object has the type its referrer guarantees.
///
/// # Safety
///
/// `M`'s preconditions hold for the object header at `address`.
#[inline(always)]
unsafe fn check_type<M: Memory>(address: usize, expected: usize) -> Result<(), Error> {
    // SAFETY: the caller's contract.
    if address == 0 || (M::CHECKED && unsafe { word::<M>(address, layout::OB_TYPE) }? != expected) {
        return Err(Error::ObjectType(address));
    }
    Ok(())
}

/// # Safety
///
/// `M`'s preconditions hold for the word at `address + offset`.
#[inline(always)]
unsafe fn word<M: Memory>(address: usize, offset: usize) -> Result<usize, Error> {
    // SAFETY: the caller's contract.
    unsafe { read_u64::<M>(address.wrapping_add(offset)) }.map(|value| value as usize)
}

/// # Safety
///
/// `M`'s preconditions hold for the 4 bytes at `address + offset`.
#[inline(always)]
unsafe fn integer<M: Memory>(address: usize, offset: usize) -> Result<i32, Error> {
    let addr = address.wrapping_add(offset);
    // SAFETY: the caller's contract. Read exactly the field width.
    unsafe { M::u32(addr) }
        .map(|value| value as i32)
        .map_err(|_| Error::ReadMemory)
}

/// # Safety
///
/// `M`'s preconditions hold for the word at `addr`.
#[inline(always)]
unsafe fn read_u64<M: Memory>(addr: usize) -> Result<u64, Error> {
    // SAFETY: the caller's contract.
    unsafe { M::u64(addr) }.map_err(|_| Error::ReadMemory)
}

/// # Safety
///
/// `M`'s preconditions hold for `address..address + len`, which does not overlap `buffer`.
#[inline(always)]
unsafe fn copy_bytes<M: Memory>(
    address: usize,
    len: usize,
    buffer: &mut [u8],
) -> Result<&[u8], Error> {
    let bytes = buffer.get_mut(..len).ok_or(Error::Length)?;
    // SAFETY: the caller's contract.
    unsafe { read_into::<M>(address, bytes) }?;
    Ok(bytes)
}

/// # Safety
///
/// `M`'s preconditions hold for `addr..addr + out.len()`, which does not overlap `out`.
#[inline(always)]
unsafe fn read_into<M: Memory>(addr: usize, out: &mut [u8]) -> Result<(), Error> {
    // SAFETY: the caller's contract. The destination is initialized, exclusively borrowed
    // storage. Address calculations wrap.
    unsafe { M::copy(out, addr) }.map_err(|_| Error::ReadMemory)
}

#[cfg(test)]
static METRICS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
