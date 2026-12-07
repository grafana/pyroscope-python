//! Version-specific frame-walking helpers for the allocator hook.
//!
//! Port of upstream's `profiling_helpers/frame_accessors.h` and `_memalloc_frame.h`. All helpers
//! are direct struct field reads at the offsets of `pyroscope-python-offsets`, which its build
//! script checks against the target CPython's headers: no new references, no
//! `Py_INCREF`/`Py_DECREF`, and no calls that can allocate or free Python objects. This is
//! critical because they run inside CPython's `PYMEM_DOMAIN_OBJ` and `PYMEM_DOMAIN_MEM`
//! allocator hooks, where an allocation or free would re-enter the hook.
//!
//! Unlike the Signal profiler's unwinder these reads are not fault-recovering: the hook walks
//! its own thread's frame chain with the GIL held, the same precondition upstream relies on.
//! Every function requires the GIL and pointers obtained from the calling thread's live chain.

use crate::linetable;
use pyo3_ffi::{PyCode_Check, PyObject, PyThreadState, PyUnicode_Check};
use pyroscope_python_offsets as layout;

#[cfg(Py_GIL_DISABLED)]
compile_error!(
    "memalloc frame walking relies on the GIL-held allocator hook and does not support free-threaded CPython"
);

/// Address of a `_PyInterpreterFrame`.
pub(crate) type Frame = *const u8;
/// Address of a `PyCodeObject`.
pub(crate) type Code = *const u8;

/// `f_executable` on 3.14+ is a `_PyStackRef`: clear the tag bits to recover the `PyObject*`.
const EXECUTABLE_MASK: usize = {
    #[cfg(Py_3_14)]
    let tag_bits = layout::EXECUTABLE_TAG_BITS;
    #[cfg(not(Py_3_14))]
    let tag_bits = 0;
    !tag_bits
};

/// Reads a field of a live CPython struct.
///
/// # Safety
/// `base + offset` must be a readable `T` of a live object.
#[inline(always)]
unsafe fn field<T: Copy>(base: *const u8, offset: usize) -> T {
    // SAFETY: the caller's contract. Unaligned reads cost nothing on the supported targets and
    // keep a wrong offset from also being an alignment violation.
    unsafe { base.add(offset).cast::<T>().read_unaligned() }
}

/// Returns the innermost interpreter frame of `tstate`, or null.
///
/// # Safety
/// `tstate` must be the calling thread's live thread state and the GIL must be held.
#[inline]
pub(crate) unsafe fn frame_from_tstate(tstate: *mut PyThreadState) -> Frame {
    let tstate = tstate.cast::<u8>().cast_const();
    // SAFETY: the caller's contract; the offsets are checked against the target headers.
    unsafe {
        #[cfg(Py_3_13)]
        {
            // 3.13+: current_frame is directly on PyThreadState.
            field::<Frame>(tstate, layout::THREAD_FRAME)
        }
        #[cfg(not(Py_3_13))]
        {
            // 3.11-3.12: current_frame is on the _PyCFrame, which can be null while a thread is
            // still being initialized.
            let cframe = field::<*const u8>(tstate, layout::THREAD_FRAME);
            if cframe.is_null() {
                core::ptr::null()
            } else {
                field::<Frame>(cframe, layout::CFRAME_FRAME)
            }
        }
    }
}

/// Returns the caller's frame (one level up the call stack), or null.
///
/// # Safety
/// `frame` must be a frame of the calling thread's live chain and the GIL must be held.
#[inline]
pub(crate) unsafe fn previous(frame: Frame) -> Frame {
    // SAFETY: the caller's contract.
    unsafe { field(frame, layout::PREVIOUS) }
}

/// # Safety
/// As for [`previous`].
#[inline]
unsafe fn code_from_frame(frame: Frame) -> Code {
    // SAFETY: the caller's contract.
    let executable: usize = unsafe { field(frame, layout::EXECUTABLE) };
    (executable & EXECUTABLE_MASK) as Code
}

/// Returns the frame's code object if the frame should be walked, or `None` to skip it:
///  - frames whose executable is null or not a real `PyCodeObject`,
///  - 3.12+ frames not owned by a thread or a generator (C-stack and interpreter shims),
///  - 3.11 incomplete frames (`prev_instr` before the first traceable instruction).
///
/// # Safety
/// As for [`previous`]. Dereferences the executable's type, which is only valid while the GIL
/// keeps the frame's executable alive.
#[inline]
pub(crate) unsafe fn code_if_not_skip(frame: Frame) -> Option<Code> {
    // SAFETY: the caller's contract.
    unsafe {
        let code = code_from_frame(frame);
        if code.is_null() || PyCode_Check(code.cast_mut().cast::<PyObject>()) == 0 {
            return None;
        }
        #[cfg(Py_3_12)]
        {
            let owner: u8 = field(frame, layout::OWNER);
            if owner != layout::FRAME_OWNED_BY_THREAD && owner != layout::FRAME_OWNED_BY_GENERATOR {
                return None;
            }
        }
        #[cfg(not(Py_3_12))]
        {
            // _PyFrame_IsIncomplete.
            let owner: u8 = field(frame, layout::OWNER);
            let prev_instr: *const u8 = field(frame, layout::INSTR);
            let first_traceable: i32 = field(code, layout::CO_FIRSTTRACEABLE);
            let first = code
                .wrapping_add(layout::CO_CODE_ADAPTIVE)
                .wrapping_offset(first_traceable as isize * CODE_UNIT);
            if owner != layout::FRAME_OWNED_BY_GENERATOR && prev_instr < first {
                return None;
            }
        }
        Some(code)
    }
}

/// Returns `co_qualname`, or `co_name` if it is null, as a borrowed reference.
///
/// # Safety
/// `code` must be a live code object and the GIL must be held.
#[inline]
pub(crate) unsafe fn code_name(code: Code) -> *mut PyObject {
    // SAFETY: the caller's contract.
    unsafe {
        let qualname: *mut PyObject = field(code, layout::CO_QUALNAME);
        if qualname.is_null() {
            field(code, layout::CO_NAME)
        } else {
            qualname
        }
    }
}

/// Returns `co_filename` as a borrowed reference.
///
/// # Safety
/// As for [`code_name`].
#[inline]
pub(crate) unsafe fn code_filename(code: Code) -> *mut PyObject {
    // SAFETY: the caller's contract.
    unsafe { field(code, layout::CO_FILENAME) }
}

/// `sizeof(_Py_CODEUNIT)`.
const CODE_UNIT: isize = 2;

/// The last-instruction index in `_Py_CODEUNIT` units, suitable for [`linetable::parse`].
/// 3.13+: `instr_ptr` points at the current instruction. 3.11-3.12: `prev_instr` points at the
/// last executed one, one unit before the code for a frame that has not started.
///
/// # Safety
/// As for [`code_name`], and `code` must be `frame`'s code object.
#[inline]
unsafe fn lasti(frame: Frame, code: Code) -> i32 {
    // SAFETY: the caller's contract.
    let instr: *const u8 = unsafe { field(frame, layout::INSTR) };
    let start = code.wrapping_add(layout::CO_CODE_ADAPTIVE);
    // Pointer difference in code units, truncated to int like upstream's static_cast<int>.
    ((instr as isize).wrapping_sub(start as isize) / CODE_UNIT) as i32
}

/// Returns the frame's current line by parsing `co_linetable` directly, or 0 if unknown.
///
/// Avoids `PyCode_Addr2Line`, which CPython does not guarantee to be allocation-free.
///
/// # Safety
/// As for [`lasti`].
#[inline]
pub(crate) unsafe fn lineno(frame: Frame, code: Code) -> i32 {
    // SAFETY: the caller's contract. co_linetable is an immutable bytes object owned by the
    // live code object; PyBytes_AS_STRING / PyBytes_GET_SIZE are plain field reads.
    unsafe {
        let lasti = lasti(frame, code);
        let firstlineno: i32 = field(code, layout::CO_FIRSTLINENO);
        let table: *const u8 = field(code, layout::CO_LINETABLE);
        let len: isize = field(table, layout::BYTES_SIZE);
        let Ok(len) = usize::try_from(len) else {
            return 0;
        };
        let bytes = core::slice::from_raw_parts(table.add(layout::BYTES_DATA), len);
        linetable::parse(bytes, lasti, firstlineno)
    }
}

/// Returns the text of a compact ASCII `str` without any API call that could allocate, free, or
/// touch the error state: only `PyUnicode_IS_COMPACT_ASCII`, `PyUnicode_DATA` and
/// `PyUnicode_GET_LENGTH`, as field reads.
///
/// Non-ASCII strings (rare for function names and file names) give `"<non-ascii>"` rather than
/// calling `PyUnicode_AsUTF8AndSize`, which can allocate the UTF-8 cache through
/// `PyObject_Malloc`.
///
/// # Safety
/// `object` must be null or a live object whose state is consistent, the GIL must be held, and
/// the returned text must not be used after the object can be freed.
#[inline]
pub(crate) unsafe fn unicode_to_str_no_alloc<'a>(object: *mut PyObject) -> &'a str {
    // SAFETY: the caller's contract. Compact ASCII data directly follows the PyASCIIObject
    // header and holds `length` bytes.
    unsafe {
        if object.is_null() || PyUnicode_Check(object) == 0 {
            return "<unknown>";
        }
        let base = object.cast::<u8>().cast_const();
        let state: u64 = field(base, layout::UNICODE_STATE);
        let compact_ascii = layout::STATE_COMPACT | layout::STATE_ASCII;
        if state & compact_ascii != compact_ascii {
            return "<non-ascii>";
        }
        let len: isize = field(base, layout::UNICODE_LENGTH);
        let Ok(len) = usize::try_from(len) else {
            return "<unknown>";
        };
        let bytes = core::slice::from_raw_parts(base.add(layout::ASCII_SIZE), len);
        // CPython sets the ascii flag only for data below 0x80, so it is valid UTF-8. Like
        // upstream's string_view, no other check: the object is live and read under the GIL.
        core::str::from_utf8_unchecked(bytes)
    }
}
