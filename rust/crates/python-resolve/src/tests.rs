use super::*;

#[cfg(not(miri))]
fn frame_ids(frames: &[InternedFrame]) -> Vec<(u32, u32, i32)> {
    frames
        .iter()
        .map(|frame| (frame.function_name.index, frame.file_name.index, frame.line))
        .collect()
}

pub(super) struct TestTypes;

impl Types for TestTypes {
    fn code() -> usize {
        1
    }

    fn string() -> usize {
        2
    }

    fn bytes() -> usize {
        3
    }
}

pub(super) fn put_word(bytes: &mut [u8], offset: usize, value: usize) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_ne_bytes());
}

pub(super) fn string_object(value: &[u8], kind: usize, ascii: bool) -> Vec<u8> {
    let header = if ascii {
        layout::ASCII_SIZE
    } else {
        layout::COMPACT_SIZE
    };
    let mut object = vec![0; header + value.len()];
    put_word(&mut object, layout::OB_TYPE, TestTypes::string());
    put_word(&mut object, layout::UNICODE_LENGTH, value.len() / kind);
    let mut state = ((kind as u64) << layout::STATE_KIND_SHIFT) | layout::STATE_COMPACT;
    if ascii {
        state |= layout::STATE_ASCII;
    }
    put_word(&mut object, layout::UNICODE_STATE, state as usize);
    object[header..].copy_from_slice(value);
    object
}

pub(super) fn recorded_frame(code: usize, byte_offset: usize) -> Frame {
    let instr = code + layout::CO_CODE_ADAPTIVE + byte_offset;
    Frame { code, instr }
}

#[cfg(not(miri))]
pub(super) fn recovery() {
    // SAFETY: tests preserve kindasafe's handlers and do not install other handlers.
    unsafe { kindasafe_init::init() }.unwrap();
}

#[cfg(not(miri))]
#[test]
fn empty_slice_reads_do_not_access_the_source() {
    recovery();
    // SAFETY: recovery is initialized.
    unsafe {
        for address in [0, usize::MAX] {
            read_into::<Kindasafe>(address, &mut []).unwrap();
            assert!(
                copy_bytes::<Kindasafe>(address, 0, &mut [])
                    .unwrap()
                    .is_empty()
            );
        }
    }
}

#[cfg(not(miri))]
#[test]
fn reads_and_recovers_after_faults() {
    recovery();
    // SAFETY: recovery is initialized; the values are live locals.
    unsafe {
        assert!(read_u64::<Kindasafe>(0).is_err());
        assert!(copy_bytes::<Kindasafe>(0, 4, &mut [0; 4]).is_err());
        assert!(matches!(
            copy_bytes::<Kindasafe>(usize::MAX - 1, 4, &mut [0; 4]),
            Err(Error::ReadMemory)
        ));
        assert!(matches!(
            word::<Kindasafe>(usize::MAX, 1),
            Err(Error::ReadMemory)
        ));
        assert!(matches!(
            integer::<Kindasafe>(usize::MAX, 1),
            Err(Error::ReadMemory)
        ));
        assert!(
            copy_bytes::<Kindasafe>(0, 0, &mut [0; 4])
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            copy_bytes::<Kindasafe>(0, usize::MAX, &mut [0; 4]),
            Err(Error::Length)
        ));
        let value = 0x8123_4567_89ab_cdefu64;
        let address = &raw const value as usize;
        assert_eq!(read_u64::<Kindasafe>(address).unwrap(), value);
        assert_eq!(word::<Kindasafe>(address, 0).unwrap(), value as usize);
        for value in [i32::MIN, -1, 0, i32::MAX] {
            assert_eq!(
                integer::<Kindasafe>(&raw const value as usize, 0).unwrap(),
                value
            );
        }
    }
}

#[cfg(not(miri))]
#[test]
fn resolves_whole_stacks_and_counts_failures_once() {
    let _guard = crate::METRICS_LOCK.lock().unwrap();
    recovery();
    let mut strings = StringTable::new();
    let name = string_object(b"outer.inner", 1, true);
    let filename = string_object(b"source.py", 1, true);
    let name_id = strings.add("outer.inner");
    let filename_id = strings.add("source.py");
    let table = [0xe8, 0x02]; // no columns, one code unit, line delta +1
    let mut bytes = vec![0; layout::BYTES_DATA + table.len()];
    put_word(&mut bytes, layout::OB_TYPE, TestTypes::bytes());
    put_word(&mut bytes, layout::BYTES_SIZE, table.len());
    bytes[layout::BYTES_DATA..].copy_from_slice(&table);
    let mut code = vec![0; layout::CO_LINETABLE + 8];
    put_word(&mut code, layout::OB_TYPE, TestTypes::code());
    put_word(&mut code, layout::CO_QUALNAME, name.as_ptr() as usize);
    put_word(&mut code, layout::CO_FILENAME, filename.as_ptr() as usize);
    put_word(&mut code, layout::CO_LINETABLE, bytes.as_ptr() as usize);
    code[layout::CO_FIRSTLINENO..layout::CO_FIRSTLINENO + 4].copy_from_slice(&20i32.to_ne_bytes());
    let frame = recorded_frame(code.as_ptr() as usize, 0);
    for (mode, line) in [
        (Lines::LastInstruction, 21),
        (Lines::First, 20),
        (Lines::NoLine, 0),
    ] {
        let mut resolver = Resolver::<TestTypes>::new(mode);
        assert_eq!(
            frame_ids(
                resolver
                    .resolve_stack(&[frame, frame], 1, &mut strings)
                    .unwrap()
            ),
            vec![(name_id.index, filename_id.index, line); 2]
        );
    }
    let mut resolver = Resolver::<TestTypes>::new(Lines::LastInstruction);
    let before = METRICS.resolve_error.load(Ordering::Relaxed);
    let invalid = Frame {
        code: usize::MAX,
        instr: usize::MAX,
    };
    assert!(matches!(
        resolver.resolve_stack(&[frame, invalid, invalid], 7, &mut strings),
        Err(Error::ReadMemory)
    ));
    assert_eq!(METRICS.resolve_error.load(Ordering::Relaxed), before + 7);
    // A line-table type mismatch keeps the frame with an unknown line.
    put_word(&mut bytes, layout::OB_TYPE, 999);
    let line_errors = LINE_RESOLUTION_ERRORS.load(Ordering::Relaxed);
    assert_eq!(
        frame_ids(resolver.resolve_stack(&[frame], 11, &mut strings).unwrap()),
        [(name_id.index, filename_id.index, -1)]
    );
    assert_eq!(METRICS.resolve_error.load(Ordering::Relaxed), before + 7);
    assert_eq!(
        LINE_RESOLUTION_ERRORS.load(Ordering::Relaxed),
        line_errors + 1
    );
    assert!(
        Resolver::<TestTypes>::new(Lines::First)
            .resolve_stack(&[frame], 11, &mut strings)
            .is_ok()
    );
    assert!(
        Resolver::<TestTypes>::new(Lines::NoLine)
            .resolve_stack(&[frame], 11, &mut strings)
            .is_ok()
    );
    assert!(
        resolver
            .resolve_stack(&[], 13, &mut strings)
            .unwrap()
            .is_empty()
    );
    assert_eq!(METRICS.resolve_error.load(Ordering::Relaxed), before + 7);
    assert_eq!(
        LINE_RESOLUTION_ERRORS.load(Ordering::Relaxed),
        line_errors + 1
    );
}

#[cfg(not(miri))]
#[test]
fn rejects_recorded_code_addresses_reused_for_another_type() {
    let _guard = crate::METRICS_LOCK.lock().unwrap();
    recovery();
    let mut strings = StringTable::new();
    let name = string_object(b"original", 1, true);
    let filename = string_object(b"original.py", 1, true);
    let name_id = strings.add("original");
    let filename_id = strings.add("original.py");
    let table = [0xe8, 0x02];
    let mut bytes = vec![0; layout::BYTES_DATA + table.len()];
    put_word(&mut bytes, layout::OB_TYPE, TestTypes::bytes());
    put_word(&mut bytes, layout::BYTES_SIZE, table.len());
    bytes[layout::BYTES_DATA..].copy_from_slice(&table);
    let mut code = vec![0; layout::CO_LINETABLE + 8];
    put_word(&mut code, layout::CO_QUALNAME, name.as_ptr() as usize);
    put_word(&mut code, layout::CO_FILENAME, filename.as_ptr() as usize);
    put_word(&mut code, layout::CO_LINETABLE, bytes.as_ptr() as usize);
    code[layout::CO_FIRSTLINENO..layout::CO_FIRSTLINENO + 4].copy_from_slice(&20i32.to_ne_bytes());
    let frame = recorded_frame(code.as_ptr() as usize, 0);

    for (mode, line) in [
        (Lines::LastInstruction, 21),
        (Lines::First, 20),
        (Lines::NoLine, 0),
    ] {
        let mut resolver = Resolver::<TestTypes>::new(mode);
        put_word(&mut code, layout::OB_TYPE, TestTypes::code());
        assert_eq!(
            frame_ids(resolver.resolve_stack(&[frame], 1, &mut strings).unwrap()),
            vec![(name_id.index, filename_id.index, line)]
        );

        // Model reuse after recording: the address is unchanged and every field the
        // decoder needs still looks valid, but ob_type now identifies another object.
        put_word(&mut code, layout::OB_TYPE, TestTypes::bytes());
        let before = METRICS.resolve_error.load(Ordering::Relaxed);
        let result = resolver
            .resolve_stack(&[frame, frame], 7, &mut strings)
            .map(frame_ids);
        assert!(
            matches!(result, Err(Error::ObjectType(address)) if address == frame.code),
            "reused code storage must be rejected for {mode:?}: {result:?}"
        );
        assert_eq!(METRICS.resolve_error.load(Ordering::Relaxed), before + 7);
    }
}

#[cfg(not(miri))]
#[test]
fn interns_unicode_by_content_and_rereads_reused_string_storage() {
    recovery();
    let mut strings = StringTable::new();
    let mut name = string_object(&[0xe9], 1, false);
    let filename = string_object(&0x1f40du32.to_ne_bytes(), 4, false);
    let mut code = vec![0; layout::CO_LINETABLE + 8];
    put_word(&mut code, layout::OB_TYPE, TestTypes::code());
    put_word(&mut code, layout::CO_QUALNAME, name.as_ptr() as usize);
    put_word(&mut code, layout::CO_FILENAME, filename.as_ptr() as usize);
    let frame = recorded_frame(code.as_ptr() as usize, 0);
    let mut resolver = Resolver::<TestTypes>::new(Lines::NoLine);
    for (byte, text) in [(0xe9, "é"), (0xff, "ÿ"), (0xe9, "é")] {
        name[layout::COMPACT_SIZE] = byte;
        let resolved = resolver.resolve_stack(&[frame], 1, &mut strings).unwrap();
        let expected = (strings.add(text).index, strings.add("🐍").index, 0);
        assert_eq!(frame_ids(resolved), [expected]);
    }
    assert_eq!(strings.set.len(), 4); // Empty, two distinct names and one filename.
}

#[cfg(not(miri))]
#[test]
fn limits_both_function_names_and_filenames_to_max_characters() {
    let _guard = crate::METRICS_LOCK.lock().unwrap();
    recovery();
    let mut strings = StringTable::new();
    let short = string_object(b"short", 1, true);
    let boundary_text = "a".repeat(strings::MAX_STRING_CHARS);
    let boundary = string_object(boundary_text.as_bytes(), 1, true);
    let oversized = string_object(&vec![b'a'; strings::MAX_STRING_CHARS + 1], 1, true);
    let mut code = vec![0; layout::CO_LINETABLE + 8];
    put_word(&mut code, layout::OB_TYPE, TestTypes::code());
    let frame = recorded_frame(code.as_ptr() as usize, 0);
    let mut resolver = Resolver::<TestTypes>::new(Lines::NoLine);
    for field in [layout::CO_QUALNAME, layout::CO_FILENAME] {
        put_word(&mut code, layout::CO_QUALNAME, short.as_ptr() as usize);
        put_word(&mut code, layout::CO_FILENAME, short.as_ptr() as usize);
        put_word(&mut code, field, oversized.as_ptr() as usize);
        let before = METRICS.resolve_error.load(Ordering::Relaxed);
        assert!(matches!(
            resolver.resolve_stack(&[frame, frame], 7, &mut strings),
            Err(Error::Length)
        ));
        assert_eq!(METRICS.resolve_error.load(Ordering::Relaxed), before + 7);
        put_word(&mut code, field, boundary.as_ptr() as usize);
        let actual = frame_ids(resolver.resolve_stack(&[frame], 1, &mut strings).unwrap());
        let short_id = strings.add("short").index;
        let boundary_id = strings.add(&boundary_text).index;
        let expected = if field == layout::CO_QUALNAME {
            (boundary_id, short_id, 0)
        } else {
            (short_id, boundary_id, 0)
        };
        assert_eq!(actual, [expected]);
    }
}

#[cfg(not(miri))]
#[test]
fn line_failures_preserve_frames_and_only_increment_the_private_counter() {
    let _guard = crate::METRICS_LOCK.lock().unwrap();
    recovery();
    let mut strings = StringTable::new();
    let name = string_object(b"work", 1, true);
    let filename = string_object(b"source.py", 1, true);
    let name_id = strings.add("work").index;
    let filename_id = strings.add("source.py").index;
    let mut bytes = vec![0; layout::BYTES_DATA + 1];
    put_word(&mut bytes, layout::OB_TYPE, TestTypes::bytes());
    put_word(&mut bytes, layout::BYTES_SIZE, 1);
    bytes[layout::BYTES_DATA] = 0x80; // Truncated location entry.
    let mut code = vec![0; layout::CO_LINETABLE + 8];
    put_word(&mut code, layout::OB_TYPE, TestTypes::code());
    put_word(&mut code, layout::CO_QUALNAME, name.as_ptr() as usize);
    put_word(&mut code, layout::CO_FILENAME, filename.as_ptr() as usize);
    let mut resolver = Resolver::<TestTypes>::new(Lines::LastInstruction);
    for failure in ["malformed", "unreadable", "oversized", "instruction"] {
        put_word(&mut code, layout::CO_LINETABLE, bytes.as_ptr() as usize);
        put_word(&mut bytes, layout::BYTES_SIZE, 1);
        let mut frame = recorded_frame(code.as_ptr() as usize, 0);
        match failure {
            "unreadable" => put_word(&mut code, layout::CO_LINETABLE, 1),
            "oversized" => put_word(&mut bytes, layout::BYTES_SIZE, usize::MAX),
            "instruction" => frame = recorded_frame(frame.code, i32::MAX as usize + 1),
            _ => {}
        }
        let dropped = METRICS.resolve_error.load(Ordering::Relaxed);
        let line_errors = LINE_RESOLUTION_ERRORS.load(Ordering::Relaxed);
        let actual = frame_ids(
            resolver
                .resolve_stack(&[frame, frame], 7, &mut strings)
                .unwrap(),
        );
        assert_eq!(actual, [(name_id, filename_id, -1); 2], "{failure}");
        assert_eq!(
            METRICS.resolve_error.load(Ordering::Relaxed),
            dropped,
            "{failure}"
        );
        assert_eq!(
            LINE_RESOLUTION_ERRORS.load(Ordering::Relaxed),
            line_errors + 2,
            "{failure}"
        );
    }
}

/// A code object named `outer.inner` in `source.py`, first line 20, whose line table maps
/// its first code unit to line 21 and its second to no line.
struct Code {
    code: Vec<u8>,
    _name: Vec<u8>,
    _filename: Vec<u8>,
    _table: Vec<u8>,
}

impl Code {
    fn new() -> Self {
        let name = string_object(b"outer.inner", 1, true);
        let filename = string_object(b"source_\xe9.py", 1, false);
        let table = [0xe8, 0x02, 0xf8]; // line delta +1; no location
        let mut bytes = vec![0; layout::BYTES_DATA + table.len()];
        put_word(&mut bytes, layout::OB_TYPE, TestTypes::bytes());
        put_word(&mut bytes, layout::BYTES_SIZE, table.len());
        bytes[layout::BYTES_DATA..].copy_from_slice(&table);
        let mut code = vec![0; layout::CO_LINETABLE + 8];
        put_word(&mut code, layout::OB_TYPE, TestTypes::code());
        put_word(&mut code, layout::CO_QUALNAME, name.as_ptr() as usize);
        put_word(&mut code, layout::CO_FILENAME, filename.as_ptr() as usize);
        put_word(&mut code, layout::CO_LINETABLE, bytes.as_ptr() as usize);
        code[layout::CO_FIRSTLINENO..layout::CO_FIRSTLINENO + 4]
            .copy_from_slice(&20i32.to_ne_bytes());
        Self {
            code,
            _name: name,
            _filename: filename,
            _table: bytes,
        }
    }

    fn frame(&self, byte_offset: usize) -> Frame {
        recorded_frame(self.code.as_ptr() as usize, byte_offset)
    }
}

/// Resolves the frame's name, file name and line.
///
/// # Safety
///
/// `M`'s preconditions hold for the frame's code object and what it references.
unsafe fn resolve_frame<M: Memory>(
    resolver: &mut Resolver<TestTypes, M>,
    frame: &Frame,
) -> Result<(String, String, i32), Error> {
    // SAFETY: the caller's contract.
    unsafe {
        Ok((
            resolver.function_name(frame)?.to_owned(),
            resolver.file_name(frame)?.to_owned(),
            line::<TestTypes, M>(frame, Lines::LastInstruction)?,
        ))
    }
}

fn resolves_single_frames<M: Memory>() {
    let _guard = crate::METRICS_LOCK.lock().unwrap();
    let errors = || {
        (
            METRICS.resolve_error.load(Ordering::Relaxed),
            LINE_RESOLUTION_ERRORS.load(Ordering::Relaxed),
        )
    };
    let errors_before = errors();
    let mut code = Code::new();
    let mut resolver = Resolver::<TestTypes, M>::new(Lines::LastInstruction);
    let expected = |line| ("outer.inner".to_owned(), "source_é.py".to_owned(), line);
    // SAFETY (every resolution below): the code object and what it references are live
    // locals; kindasafe recovery is initialized for a checked reader.
    for (offset, line) in [(0, 21), (2, -1), (4, -1)] {
        let frame = code.frame(offset);
        assert_eq!(
            unsafe { resolve_frame(&mut resolver, &frame) }.unwrap(),
            expected(line)
        );
    }
    let mut before = code.frame(0);
    before.instr -= 2;
    assert_eq!(
        unsafe { resolve_frame(&mut resolver, &before) }.unwrap(),
        expected(20)
    );
    for (mode, expected) in [(Lines::First, 20), (Lines::NoLine, 0)] {
        let line = unsafe { line::<TestTypes, M>(&code.frame(0), mode) };
        assert_eq!(line.unwrap(), expected);
    }

    // Another type where a code object should be: only a checked reader looks.
    put_word(&mut code.code, layout::OB_TYPE, 999);
    let frame = code.frame(0);
    let result = unsafe { resolve_frame(&mut resolver, &frame) };
    if M::CHECKED {
        assert!(matches!(result, Err(Error::ObjectType(_))), "{result:?}");
    } else {
        assert_eq!(result.unwrap(), expected(21));
    }
    put_word(&mut code.code, layout::OB_TYPE, TestTypes::code());
    put_word(&mut code.code, layout::CO_QUALNAME, 0);
    assert!(matches!(
        unsafe { resolver.function_name(&frame) },
        Err(Error::ObjectType(0))
    ));
    assert!(matches!(
        unsafe { resolver.function_name(&Frame { code: 0, instr: 0 }) },
        Err(Error::ObjectType(0))
    ));
    // A short entry without its column byte.
    put_word(&mut code._table, layout::BYTES_SIZE, 1);
    code._table[layout::BYTES_DATA] = 0x80;
    let line = unsafe { line::<TestTypes, M>(&frame, Lines::LastInstruction) };
    assert!(matches!(line, Err(Error::LineTable)), "{line:?}");
    // Unlike `resolve_stack`, the per-frame functions count no errors.
    assert_eq!(errors(), errors_before);
}

#[test]
fn resolves_single_frames_with_plain_loads() {
    resolves_single_frames::<Direct>();
}

#[cfg(not(miri))]
#[test]
fn resolves_single_frames_with_kindasafe() {
    recovery();
    resolves_single_frames::<Kindasafe>();
}
