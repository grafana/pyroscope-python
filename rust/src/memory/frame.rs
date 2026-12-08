//! Version-specific frame-walking helpers for the memalloc profiler.
//!
//! Port of dd's `_memalloc_frame.h` (`memalloc_get_lineno`) and of the profiling
//! helpers it includes, `profiling_helpers/frame_accessors.h` and
//! `version_compat.h`, plus the string reader of `_memalloc_tb.cpp`
//! (`unicode_to_sv_no_alloc`).
//!
//! All helpers use direct struct field reads: no new Python references are
//! created, no `Py_INCREF`/`Py_DECREF`, and no calls that can allocate or free
//! Python objects. This is critical because these helpers run inside CPython's
//! `PYMEM_DOMAIN_OBJ` allocator hook.
//!
//! dd compiles against CPython's internal headers (`Py_BUILD_CORE`); here the
//! offsets come from `pyroscope-python-offsets`, whose checked-in layouts are
//! verified against the target interpreter's headers at build time and are
//! selected by pyo3's `Py_3_*` cfgs: the extension is built per Python minor
//! version, as dd's C++ is.
//!
//! # Safety
//!
//! Every function here requires the GIL to be held by the calling thread, which
//! is the case in the `PYMEM_DOMAIN_OBJ` and `PYMEM_DOMAIN_MEM` allocator hooks
//! when they collect a traceback (they check that the thread holds the
//! profiled GIL, see the module docs of [`super::alloc`]; the GIL of the
//! interpreter that owns the walked frames, which is all that matters here).
//! The frame chain of the current thread then cannot change under us, each
//! frame on it holds a strong reference to its code object, and a code object
//! holds its name, filename and line table: all of them are alive and
//! immutable for the duration of the walk. Plain loads are therefore enough
//! (unlike the signal sampler, which walks frames from a signal handler and
//! reads code objects from another thread, through kindasafe). The pointers
//! must come from the current thread's frame chain.
//!
//! Free-threaded CPython is unsupported (the build fails on `Py_GIL_DISABLED`):
//! direct frame walking relies on the GIL-held allocator hook.

use std::ffi::c_ulong;

use pyo3::ffi::{PyObject, PyThreadState};
use pyroscope_python_offsets as layout;

use super::linetable::parse_linetable;

/// dd's `DataDog::py_frame_t`: CPython's `_PyInterpreterFrame`, read at the
/// offsets of the target version.
#[repr(C)]
pub(super) struct InterpreterFrame {
    _opaque: [u8; 0],
}

/// `PyCodeObject`, read at the offsets of the target version.
#[repr(C)]
pub(super) struct CodeObject {
    _opaque: [u8; 0],
}

// On Python 3.14+, f_executable is a _PyStackRef tagged pointer. Assert the
// alignment invariant that tag masking relies on (dd's static_assert in
// version_compat.h). Expected on our supported 64-bit builds.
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

/// dd's `DataDog::get_frame_from_tstate`: the innermost interpreter frame of
/// the thread state, as a borrowed frame pointer (no reference created).
///
/// # Safety
///
/// `tstate` is the calling thread's state and the GIL is held.
#[inline]
pub(super) unsafe fn get_frame_from_tstate(tstate: *mut PyThreadState) -> *const InterpreterFrame {
    #[cfg(Py_3_13)]
    {
        // Python 3.13+: current_frame is directly on PyThreadState.
        // SAFETY: the caller's contract.
        unsafe { field(tstate, layout::THREAD_FRAME) }
    }
    #[cfg(not(Py_3_13))]
    {
        // Python 3.11-3.12: current_frame is on the _PyCFrame.
        // cframe can be NULL while a thread is still being initialized.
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

/// dd's `DataDog::get_previous_frame`: the caller's frame (one level up the
/// call stack), without creating a new reference.
///
/// # Safety
///
/// `frame` is on the current thread's frame chain and the GIL is held.
#[inline]
pub(super) unsafe fn get_previous_frame(frame: *const InterpreterFrame) -> *const InterpreterFrame {
    // SAFETY: the caller's contract.
    unsafe { field(frame, layout::PREVIOUS) }
}

/// dd's `DataDog::get_code_from_frame`: the code object for the frame as a
/// borrowed reference.
///
/// # Safety
///
/// `frame` is on the current thread's frame chain and the GIL is held.
#[inline]
unsafe fn get_code_from_frame(frame: *const InterpreterFrame) -> *const CodeObject {
    // SAFETY: the caller's contract. Python 3.9-3.12: f_code is a direct
    // PyCodeObject*. Python 3.13: f_executable is an untagged PyObject*.
    let executable: usize = unsafe { field(frame, layout::EXECUTABLE) };
    // Python 3.14+: f_executable is a _PyStackRef (tagged pointer).
    // Clear the tag bits to recover the PyObject* pointer.
    // Masking with ~7 (clearing 3 lowest bits) safely covers all
    // configs (debug, free-threading, release), since PyObject* is
    // always aligned to at least 8 bytes.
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

/// dd's `DataDog::get_code_if_not_skip`: the frame's code object if the frame
/// should be walked, or null if it should be skipped. Skipped frames are:
///   - frames whose code slot is NULL or not a real `PyCodeObject`
///   - Python 3.12+ "cstack"/interpreter shim frames
///   - Python 3.11 incomplete frames (`prev_instr < firsttraceable`)
///
/// Dereferences the code object's type (`PyCode_Check`), which is safe because
/// the GIL is held and the frame keeps its code alive.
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

/// dd's `DataDog::get_code_name`: the best available function name for a code
/// object. `co_qualname` (Python 3.11+) provides richer context (e.g.,
/// `Class.method`). Returns a borrowed reference.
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

/// `code->co_filename`, a borrowed reference.
///
/// # Safety
///
/// As for [`get_code_name`].
#[inline]
pub(super) unsafe fn get_code_filename(code: *const CodeObject) -> *const PyObject {
    // SAFETY: the caller's contract.
    unsafe { field(code, layout::CO_FILENAME) }
}

/// dd's `DataDog::get_lasti`: the last-instruction index of the frame, in
/// `_Py_CODEUNIT` units, suitable for passing to [`parse_linetable`].
///
/// - Python 3.13+: `instr_ptr` points to the CURRENT instruction. No -1
///   adjustment needed.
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
    // static_cast<int>(frame->instr_ptr - _PyCode_CODE(code)): a pointer
    // difference in code units, truncated to int.
    ((instr as isize).wrapping_sub(first as isize) / layout::CODEUNIT_SIZE as isize) as i32
}

/// dd's `memalloc_get_lineno`: the current line number for the frame, from
/// parsing the line table directly, without calling `PyCode_Addr2Line()`.
///
/// We avoid `PyCode_Addr2Line` because CPython does not guarantee it is
/// allocation-free, and we are called from inside the allocator hook where any
/// allocation or free would cause reentrant undefined behaviour.
///
/// The table bytes are `PyBytes_AS_STRING` / `PyBytes_GET_SIZE` of
/// `co_linetable`, which are struct field reads on `PyBytesObject` (`ob_sval` /
/// `ob_size`). The parsing is pure byte arithmetic.
///
/// Allocation safety: this function only performs pointer arithmetic and byte
/// reads from already-owned objects. It does not allocate, decref, or touch
/// Python exception state.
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

/// dd's `unicode_to_sv_no_alloc` (`_memalloc_tb.cpp`): the text of a Python
/// unicode object without any CPython API calls that could allocate, free, or
/// touch error state.
///
/// Uses only inline struct-field reads: `PyUnicode_Check`,
/// `PyUnicode_IS_COMPACT_ASCII`, `PyUnicode_DATA`, `PyUnicode_GET_LENGTH`.
///
/// For non-ASCII strings (extremely rare for function names and filenames),
/// returns `"<non-ascii>"` rather than calling `PyUnicode_AsUTF8AndSize`, which
/// can trigger allocation of a UTF-8 cache via `PyObject_Malloc`. That includes
/// instances of `str` subclasses, which are never compact. NULL or a non-`str`
/// object gives `"<unknown>"`.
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
