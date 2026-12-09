//! Version-specific reads of CPython frames, code objects and strings for the
//! traceback walk.
//!
//! Every helper reads struct fields directly: no new references, no
//! `Py_INCREF`/`Py_DECREF`, and no call that can allocate or free Python
//! objects, because they run inside the allocator hooks. The offsets come from
//! `pyroscope-python-offsets`, whose checked-in layouts are verified against
//! the target interpreter's headers at build time and selected by pyo3's
//! `Py_3_*` cfgs: the extension is built per Python minor version.
//!
//! # Safety
//!
//! Every function here requires the calling thread to hold the GIL of the
//! interpreter that owns the walked frames, as the allocator hooks do when they
//! collect a traceback (they check for the profiled GIL, see
//! [`super::alloc`]). The thread's frame chain then cannot change, each frame
//! holds a strong reference to its code object, and a code object holds its
//! name, filename and line table: all of them are alive and immutable for the
//! duration of the walk. Plain loads are therefore enough (unlike the signal
//! sampler, which reads another thread's frames through kindasafe). The
//! pointers must come from the current thread's frame chain.
//!
//! Free-threaded CPython is unsupported (the build fails on `Py_GIL_DISABLED`).

use std::ffi::c_ulong;

use pyo3::ffi::{PyObject, PyThreadState};
use pyroscope_python_offsets as layout;

use super::linetable::parse_linetable;

/// CPython's `_PyInterpreterFrame`, read at the offsets of the target version.
#[repr(C)]
pub(super) struct InterpreterFrame {
    _opaque: [u8; 0],
}

/// `PyCodeObject`, read at the offsets of the target version.
#[repr(C)]
pub(super) struct CodeObject {
    _opaque: [u8; 0],
}

// From Python 3.14, f_executable is a tagged _PyStackRef: masking off its low
// 3 bits relies on this alignment.
#[cfg(Py_3_14)]
const _: () = {
    assert!(align_of::<PyObject>() >= 8);
    assert!(layout::EXECUTABLE_TAG_BITS & !7 == 0);
};

// The unicode state bit field is read as its 32-bit word. The masks are
// generated over the little-endian 64-bit word at the same offset, whose low
// half it is.
const _: () = {
    assert!(layout::UNICODE_STATE_SIZE == size_of::<u32>());
    assert!((layout::STATE_ASCII | layout::STATE_COMPACT) >> 32 == 0);
    assert!(cfg!(target_endian = "little"));
};

/// Reads the field at `offset` of a live CPython object.
///
/// # Safety
///
/// `base` must point to a live object of the type the offset belongs to, for
/// the target CPython version, and the field must have type `T`. See the
/// module docs.
#[inline(always)]
unsafe fn field<T: Copy, B>(base: *const B, offset: usize) -> T {
    // SAFETY: the caller guarantees a live object with a `T` field at `offset`;
    // offsetof() of a field of that type is suitably aligned.
    unsafe { base.byte_add(offset).cast::<T>().read() }
}

/// The innermost interpreter frame of the thread state.
///
/// # Safety
///
/// `tstate` is the calling thread's state and the GIL is held.
#[inline]
pub(super) unsafe fn get_frame_from_tstate(tstate: *mut PyThreadState) -> *const InterpreterFrame {
    #[cfg(Py_3_13)]
    {
        // 3.13+: tstate->current_frame.
        // SAFETY: the caller's contract.
        unsafe { field(tstate, layout::THREAD_FRAME) }
    }
    #[cfg(not(Py_3_13))]
    {
        // 3.11-3.12: tstate->cframe->current_frame. cframe can be NULL while a
        // thread is still being initialized.
        // SAFETY: the caller's contract; a non-null cframe is the thread's.
        unsafe {
            let cframe: *const u8 = field(tstate, layout::THREAD_FRAME);
            if cframe.is_null() {
                std::ptr::null()
            } else {
                field(cframe, layout::CFRAME_FRAME)
            }
        }
    }
}

/// The caller's frame (`previous`).
///
/// # Safety
///
/// `frame` is on the current thread's frame chain and the GIL is held.
#[inline]
pub(super) unsafe fn get_previous_frame(frame: *const InterpreterFrame) -> *const InterpreterFrame {
    // SAFETY: the caller's contract.
    unsafe { field(frame, layout::PREVIOUS) }
}

/// The frame's code object.
///
/// # Safety
///
/// `frame` is on the current thread's frame chain and the GIL is held.
#[inline]
unsafe fn get_code_from_frame(frame: *const InterpreterFrame) -> *const CodeObject {
    // SAFETY: the caller's contract. 3.11-3.12: f_code; 3.13: f_executable,
    // an untagged PyObject*.
    let executable: usize = unsafe { field(frame, layout::EXECUTABLE) };
    // 3.14+: f_executable is a tagged _PyStackRef; clear the tag bits.
    #[cfg(Py_3_14)]
    let executable = executable & !7;
    executable as *const CodeObject
}

/// `PyCode_Check`: `Py_IS_TYPE(op, &PyCode_Type)`.
///
/// # Safety
///
/// `object` points to a live object and the GIL is held.
#[inline]
unsafe fn code_check(object: *const CodeObject) -> bool {
    // SAFETY: the caller's contract; ob_type is the object's type pointer.
    let object_type: *const u8 = unsafe { field(object, layout::OB_TYPE) };
    std::ptr::eq(object_type, (&raw const pyo3::ffi::PyCode_Type).cast())
}

/// Python 3.11's `_PyFrame_IsIncomplete`, from `internal/pycore_frame.h`:
/// a frame that has not reached its first traceable instruction yet.
///
/// ```c
/// return frame->owner != FRAME_OWNED_BY_GENERATOR &&
///     frame->prev_instr < _PyCode_CODE(frame->f_code) + frame->f_code->_co_firsttraceable;
/// ```
///
/// # Safety
///
/// `frame` is on the current thread's frame chain, `code` is its `f_code`, and
/// the GIL is held.
#[cfg(not(Py_3_12))]
#[inline]
unsafe fn frame_is_incomplete(frame: *const InterpreterFrame, code: *const CodeObject) -> bool {
    // SAFETY: the caller's contract.
    unsafe {
        let owner: u8 = field(frame, layout::OWNER);
        let prev_instr: usize = field(frame, layout::INSTR);
        let first_traceable: i32 = field(code, layout::CO_FIRSTTRACEABLE);
        let first_traceable_instr = (code as usize)
            .wrapping_add(layout::CO_CODE_ADAPTIVE)
            .wrapping_add_signed(first_traceable as isize * layout::CODEUNIT_SIZE as isize);
        owner != layout::FRAME_OWNED_BY_GENERATOR && prev_instr < first_traceable_instr
    }
}

/// The frame's code object, or null for a frame the walk skips:
///   - frames whose code slot is NULL or not a real `PyCodeObject`
///   - Python 3.12+ frames not owned by a thread or a generator (C stack and
///     interpreter shim frames)
///   - Python 3.11 incomplete frames (`prev_instr < firsttraceable`)
///
/// # Safety
///
/// `frame` is on the current thread's frame chain and the GIL is held.
#[inline]
pub(super) unsafe fn get_code_if_not_skip(frame: *const InterpreterFrame) -> *const CodeObject {
    // SAFETY: the caller's contract; a non-null code slot points to a live object.
    unsafe {
        let code = get_code_from_frame(frame);
        if code.is_null() || !code_check(code) {
            return std::ptr::null();
        }
        #[cfg(Py_3_12)]
        {
            let owner: u8 = field(frame, layout::OWNER);
            if owner != layout::FRAME_OWNED_BY_THREAD && owner != layout::FRAME_OWNED_BY_GENERATOR {
                return std::ptr::null();
            }
        }
        #[cfg(not(Py_3_12))]
        if frame_is_incomplete(frame, code) {
            return std::ptr::null();
        }
        code
    }
}

/// `co_qualname` (e.g. `Class.method`), or `co_name` if it is null.
///
/// # Safety
///
/// `code` is the code object of a frame on the current thread's chain and the
/// GIL is held.
#[inline]
pub(super) unsafe fn get_code_name(code: *const CodeObject) -> *const PyObject {
    // SAFETY: the caller's contract.
    unsafe {
        let qualname: *const PyObject = field(code, layout::CO_QUALNAME);
        if qualname.is_null() {
            field(code, layout::CO_NAME)
        } else {
            qualname
        }
    }
}

/// `co_filename`.
///
/// # Safety
///
/// As for [`get_code_name`].
#[inline]
pub(super) unsafe fn get_code_filename(code: *const CodeObject) -> *const PyObject {
    // SAFETY: the caller's contract.
    unsafe { field(code, layout::CO_FILENAME) }
}

/// The frame's instruction index, in `_Py_CODEUNIT` units, for
/// [`parse_linetable`]:
///
/// - Python 3.13+: `instr_ptr` points to the current instruction.
/// - Python 3.11-3.12: `prev_instr` points to the last executed instruction.
///
/// # Safety
///
/// `code` is the code object of `frame`, which is on the current thread's
/// chain, and the GIL is held.
#[inline]
unsafe fn get_lasti(frame: *const InterpreterFrame, code: *const CodeObject) -> i32 {
    // SAFETY: the caller's contract.
    let instr: usize = unsafe { field(frame, layout::INSTR) };
    let first = (code as usize).wrapping_add(layout::CO_CODE_ADAPTIVE);
    // instr - _PyCode_CODE(code), in code units, truncated to int.
    ((instr as isize).wrapping_sub(first as isize) / layout::CODEUNIT_SIZE as isize) as i32
}

/// The frame's current line, parsed from `co_linetable` (its `ob_sval` and
/// `ob_size`). Not `PyCode_Addr2Line`, which CPython does not guarantee to be
/// allocation-free.
///
/// # Safety
///
/// `code` is the code object of `frame`, which is on the current thread's
/// chain, and the GIL is held.
#[inline]
pub(super) unsafe fn memalloc_get_lineno(
    frame: *const InterpreterFrame,
    code: *const CodeObject,
) -> i32 {
    // SAFETY: the caller's contract. co_linetable is the code object's bytes
    // object; bytes are immutable, and the code object keeps it alive while the
    // frame runs, so the slice is valid and unchanged while it is parsed.
    unsafe {
        let lasti = get_lasti(frame, code);
        let linetable: *const u8 = field(code, layout::CO_LINETABLE);
        let len: isize = field(linetable, layout::BYTES_SIZE);
        let table = std::slice::from_raw_parts(
            linetable.byte_add(layout::BYTES_DATA),
            usize::try_from(len).unwrap_or(0),
        );
        parse_linetable(table, lasti, field(code, layout::CO_FIRSTLINENO))
    }
}

/// The text of a Python `str`, read with field reads only (`PyUnicode_Check`,
/// `PyUnicode_IS_COMPACT_ASCII`, `PyUnicode_DATA`, `PyUnicode_GET_LENGTH`).
///
/// A string that is not compact ASCII, including any instance of a `str`
/// subclass, gives `"<non-ascii>"`: `PyUnicode_AsUTF8AndSize` can allocate its
/// UTF-8 cache with `PyObject_Malloc`. NULL or a non-`str` object gives
/// `"<unknown>"`.
///
/// # Safety
///
/// `object` is null or a live object kept alive (and, if a string, unchanged)
/// for `'a`, and the GIL is held. A code object's name and filename are.
#[inline]
pub(super) unsafe fn unicode_to_str_no_alloc<'a>(object: *const PyObject) -> &'a str {
    if object.is_null() {
        return "<unknown>";
    }
    // SAFETY: the caller's contract. PyUnicode_Check:
    // PyType_FastSubclass(Py_TYPE(op), Py_TPFLAGS_UNICODE_SUBCLASS).
    let is_unicode = unsafe {
        let object_type: *const u8 = field(object, layout::OB_TYPE);
        let flags: c_ulong = field(object_type, layout::TP_FLAGS);
        flags & layout::TPFLAGS_UNICODE_SUBCLASS as c_ulong != 0
    };
    if !is_unicode {
        return "<unknown>";
    }
    // SAFETY: a str object (or subclass instance) starts with PyASCIIObject.
    let state = u64::from(unsafe { field::<u32, _>(object, layout::UNICODE_STATE) });
    // PyUnicode_IS_COMPACT_ASCII: state.ascii && state.compact.
    if state & layout::STATE_ASCII == 0 || state & layout::STATE_COMPACT == 0 {
        return "<non-ascii>";
    }
    // SAFETY: a compact ASCII object stores its `length` characters, one byte
    // each, right after the PyASCIIObject header (PyUnicode_DATA). Strings are
    // immutable, and the caller keeps the object alive for 'a. state.ascii
    // means every character is below 128, so the bytes are valid UTF-8.
    unsafe {
        let len: isize = field(object, layout::UNICODE_LENGTH);
        let bytes = std::slice::from_raw_parts(
            object.byte_add(layout::ASCII_SIZE).cast::<u8>(),
            usize::try_from(len).unwrap_or(0),
        );
        debug_assert!(bytes.is_ascii());
        std::str::from_utf8_unchecked(bytes)
    }
}
