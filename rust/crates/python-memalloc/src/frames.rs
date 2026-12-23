//! Walks the calling thread's Python frames from inside an allocation.
//!
//! CPython may be halfway through creating or resizing an object when it allocates. The walk
//! therefore only reads memory. It calls no API that can allocate, free, change a reference
//! count or run Python code, which rules out `PyFrame_GetBack` and `PyCode_Addr2Line`.
//!
//! The thread is attached and is inside a call made by its innermost frame, so the frames and
//! the code objects they run stay alive and unchanged. The field offsets come from
//! `pyroscope-python-offsets`, which checks them against the target Python's headers.

use crate::line_table::line_number;
use pyo3::Python;
use pyo3::ffi::PyCode_Type;
use pyroscope_python_offsets as layout;
use std::slice;

/// Bounds the walk when most frames are skipped or the chain is corrupt.
const MAX_VISITED: usize = 1024;

const UNKNOWN: &str = "<unknown>";
const TRUNCATED: &str = "<truncated>";

/// Calls `emit` with the name, file name and line of each frame, innermost first.
///
/// Emits a `<truncated>` frame in place of everything beyond `max_frames`, and a single marker
/// frame when the thread runs no Python code, so there is always at least one.
pub fn walk(_attached: Python<'_>, max_frames: usize, mut emit: impl FnMut(&str, &str, i32)) {
    // SAFETY: the thread is attached.
    let thread = unsafe { pyo3::ffi::compat::PyThreadState_GetUnchecked() };
    if thread.is_null() {
        return emit("<no thread state>", UNKNOWN, 0);
    }
    // SAFETY: `thread` is the attached thread's state.
    let mut frame = unsafe { innermost_frame(thread.cast()) };
    let mut visited = 0;
    let mut emitted = 0;
    while !frame.is_null() {
        if visited == MAX_VISITED || emitted == max_frames {
            return emit(TRUNCATED, TRUNCATED, 0);
        }
        visited += 1;
        // SAFETY: `frame` is on the attached thread's chain, which is alive as described above.
        unsafe {
            if let Some(code) = running_code(frame) {
                emit(
                    text(read(code, layout::CO_QUALNAME)),
                    text(read(code, layout::CO_FILENAME)),
                    current_line(frame, code),
                );
                emitted += 1;
            }
            frame = read(frame, layout::PREVIOUS);
        }
    }
    if emitted == 0 {
        emit("<no Python frames>", UNKNOWN, 0);
    }
}

/// # Safety
/// `thread` must be the attached thread's `PyThreadState`.
unsafe fn innermost_frame(thread: *const u8) -> *const u8 {
    let frame: *const u8 = unsafe { read(thread, layout::THREAD_FRAME) };
    // Until 3.12 this is a `_PyCFrame`, which is null while the thread is being created.
    #[cfg(not(Py_3_13))]
    let frame = if frame.is_null() {
        frame
    } else {
        unsafe { read(frame, layout::CFRAME_FRAME) }
    };
    frame
}

/// The code object that `frame` runs, or `None` if this is not a Python function's frame.
///
/// # Safety
/// `frame` must be a live `_PyInterpreterFrame` of the attached thread.
unsafe fn running_code(frame: *const u8) -> Option<*const u8> {
    let code: *const u8 = unsafe { read(frame, layout::EXECUTABLE) };
    #[cfg(Py_3_14)]
    let code = code.map_addr(|address| address & !layout::EXECUTABLE_TAG_BITS);
    if code.is_null() || unsafe { read::<*const u8>(code, layout::OB_TYPE) } != code_type() {
        return None;
    }
    let owner: u8 = unsafe { read(frame, layout::OWNER) };
    // Generators' and threads' frames run Python code. The other owners mark the frames that
    // CPython pushes when C code calls Python.
    #[cfg(Py_3_12)]
    let runs_python = owner <= layout::FRAME_OWNED_BY_GENERATOR;
    // A 3.11 frame is on the chain before it has created its cells or its generator object. As
    // CPython's own API does, count that work as the caller's.
    #[cfg(not(Py_3_12))]
    let runs_python = owner == layout::FRAME_OWNED_BY_GENERATOR
        || unsafe { instruction_index(frame, code) >= read(code, layout::CO_FIRSTTRACEABLE) };
    runs_python.then_some(code)
}

fn code_type() -> *const u8 {
    (&raw const PyCode_Type).cast()
}

/// # Safety
/// `frame` must be a live `_PyInterpreterFrame` that runs the code object `code`.
unsafe fn current_line(frame: *const u8, code: *const u8) -> i32 {
    unsafe {
        let table: *const u8 = read(code, layout::CO_LINETABLE);
        let table = slice::from_raw_parts(
            table.add(layout::BYTES_DATA),
            read(table, layout::BYTES_SIZE),
        );
        let first_line = read(code, layout::CO_FIRSTLINENO);
        line_number(table, first_line, instruction_index(frame, code) as isize)
    }
}

/// The instruction that `frame` is at, in code units. It is -1 before the first one.
///
/// # Safety
/// `frame` must be a live `_PyInterpreterFrame` that runs the code object `code`.
unsafe fn instruction_index(frame: *const u8, code: *const u8) -> i32 {
    unsafe {
        let instruction: *const u16 = read(frame, layout::INSTR);
        let start: *const u16 = code.add(layout::CO_CODE_ADAPTIVE).cast();
        instruction.offset_from(start) as i32
    }
}

/// The text of a `str`. Decoding one that is not ASCII could allocate through CPython, so its
/// text is replaced by a marker.
///
/// # Safety
/// `string` must be null or a `str` that lives for `'a`.
unsafe fn text<'a>(string: *const u8) -> &'a str {
    const COMPACT_ASCII: u64 = layout::STATE_COMPACT | layout::STATE_ASCII;
    if string.is_null() {
        return UNKNOWN;
    }
    unsafe {
        let state: u32 = read(string, layout::UNICODE_STATE);
        if u64::from(state) & COMPACT_ASCII != COMPACT_ASCII {
            return "<non-ascii>";
        }
        str::from_utf8_unchecked(slice::from_raw_parts(
            string.add(layout::ASCII_SIZE),
            read(string, layout::UNICODE_LENGTH),
        ))
    }
}

/// # Safety
/// `object` must point to a live CPython struct with a field of type `T` at `offset`.
#[inline(always)]
unsafe fn read<T: Copy>(object: *const u8, offset: usize) -> T {
    unsafe { object.add(offset).cast::<T>().read() }
}
