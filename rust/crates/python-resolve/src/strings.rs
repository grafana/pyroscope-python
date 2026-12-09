//! Reads CPython Unicode objects and decodes their canonical character storage.

use super::{Error, Memory, Types, check_type, copy_bytes, layout, read_u64, word};

// CPython counts code points; UCS4 storage and UTF-8 need at most four bytes each.
pub(super) const MAX_STRING_CHARS: usize = 4096;
pub(super) const MAX_STRING_BYTES: usize = 4 * MAX_STRING_CHARS;

/// # Safety
///
/// `M`'s preconditions hold for the object at `address` and its character storage.
pub(super) unsafe fn read<T: Types, M: Memory>(
    address: usize,
    buffer: &mut [u8],
    text: &mut String,
) -> Result<(), Error> {
    // Include/cpython/unicodeobject.h: PyUnicode_DATA / PyUnicode_KIND, PEP 393.
    // https://github.com/python/cpython/blob/v3.14.0/Include/cpython/unicodeobject.h
    // SAFETY (every read below): the caller's contract.
    unsafe { check_type::<M>(address, T::string()) }?;
    let len = unsafe { word::<M>(address, layout::UNICODE_LENGTH) }?;
    if M::CHECKED && len > MAX_STRING_CHARS {
        return Err(Error::Length);
    }
    let state = unsafe { read_u64::<M>(address.wrapping_add(layout::UNICODE_STATE)) }?;
    let kind = ((state & layout::STATE_KIND_MASK) >> layout::STATE_KIND_SHIFT) as usize;
    let ascii = state & layout::STATE_ASCII != 0;
    if M::CHECKED && (!matches!(kind, 1 | 2 | 4) || (ascii && kind != 1)) {
        return Err(Error::Unicode);
    }
    let data = if state & layout::STATE_COMPACT != 0 {
        address.wrapping_add(if ascii {
            layout::ASCII_SIZE
        } else {
            layout::COMPACT_SIZE
        })
    } else {
        // PyUnicodeObject starts with PyCompactUnicodeObject, then the data pointer union.
        unsafe { word::<M>(address, layout::COMPACT_SIZE) }?
    };
    let bytes = if M::CHECKED {
        let size = len.checked_mul(kind).ok_or(Error::Length)?;
        unsafe { copy_bytes::<M>(data, size, buffer) }?
    } else {
        // An unchecked reader's memory is unchanged while it is used.
        unsafe { core::slice::from_raw_parts(data as *const u8, len * kind) }
    };
    if M::CHECKED {
        decode_unicode(bytes, kind, ascii, text)
    } else {
        decode_live_unicode(bytes, kind, ascii, text)
    }
}

/// The characters of a compact ASCII string, in place, for an unchecked reader. `None` for
/// a checked reader or another representation.
///
/// # Safety
///
/// `M`'s preconditions hold for the object at `address` and its characters, while the result
/// is used.
#[inline(always)]
pub(super) unsafe fn in_place<'a, M: Memory>(address: usize) -> Result<Option<&'a str>, Error> {
    if M::CHECKED || address == 0 {
        return Ok(None);
    }
    // SAFETY (both reads): the caller's contract.
    let state = unsafe { read_u64::<M>(address.wrapping_add(layout::UNICODE_STATE)) }?;
    if state & layout::STATE_ASCII == 0 || state & layout::STATE_COMPACT == 0 {
        return Ok(None);
    }
    let len = unsafe { word::<M>(address, layout::UNICODE_LENGTH) }?;
    // SAFETY: a compact ASCII string stores `len` characters, each a byte below 128, after
    // its header. They are unchanged while the result is used.
    Ok(Some(unsafe {
        let bytes =
            core::slice::from_raw_parts(address.wrapping_add(layout::ASCII_SIZE) as *const u8, len);
        core::str::from_utf8_unchecked(bytes)
    }))
}

// Not generic over the reader, so that each is compiled once, in this crate.

fn decode_unicode(
    bytes: &[u8],
    kind: usize,
    ascii: bool,
    result: &mut String,
) -> Result<(), Error> {
    decode::<true>(bytes, kind, ascii, result)
}

/// Decodes a string read by an unchecked reader.
fn decode_live_unicode(
    bytes: &[u8],
    kind: usize,
    ascii: bool,
    result: &mut String,
) -> Result<(), Error> {
    decode::<false>(bytes, kind, ascii, result)
}

#[inline(always)]
fn decode<const CHECKED: bool>(
    bytes: &[u8],
    kind: usize,
    ascii: bool,
    result: &mut String,
) -> Result<(), Error> {
    // Decoding needs a known kind; the rest rejects stale or torn strings.
    if !matches!(kind, 1 | 2 | 4)
        || (CHECKED && (!bytes.len().is_multiple_of(kind) || (ascii && kind != 1)))
    {
        return Err(Error::Unicode);
    }
    if CHECKED && bytes.len() / kind > MAX_STRING_CHARS {
        return Err(Error::Length);
    }
    result.clear();
    for unit in bytes.chunks_exact(kind) {
        let codepoint = match kind {
            1 => u32::from(unit[0]),
            2 => u32::from(u16::from_ne_bytes(unit.try_into().unwrap())),
            4 => u32::from_ne_bytes(unit.try_into().unwrap()),
            _ => unreachable!(),
        };
        if CHECKED && (codepoint > 0x10ffff || (ascii && codepoint > 0x7f)) {
            return Err(Error::Unicode);
        }
        // Python permits lone surrogates. Rust strings do not; replace each surrogate.
        // UCS2 data is a sequence of code points, not UTF-16 surrogate pairs.
        let character = char::from_u32(codepoint).unwrap_or(char::REPLACEMENT_CHARACTER);
        result.push(character);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(not(miri))]
    use super::super::tests::recovery;
    use super::super::tests::{TestTypes, put_word, string_object};
    use super::*;
    use crate::{Direct, Kindasafe};

    fn decode_unicode(bytes: &[u8], kind: usize, ascii: bool) -> Result<String, Error> {
        let mut text = String::new();
        super::decode_unicode(bytes, kind, ascii, &mut text)?;
        Ok(text)
    }

    #[cfg(not(miri))]
    fn read<T: Types>(address: usize) -> Result<String, Error> {
        let mut text = String::new();
        // SAFETY: recovery is initialized; the tests' objects are live.
        unsafe { super::read::<T, Kindasafe>(address, &mut vec![0; MAX_STRING_BYTES], &mut text) }?;
        Ok(text)
    }

    #[test]
    fn decodes_python_code_points() {
        assert_eq!(
            decode_unicode(b"module\0name", 1, true).unwrap(),
            "module\0name"
        );
        assert_eq!(decode_unicode(&[0xe9, 0xff], 1, false).unwrap(), "éÿ");
        let ucs2: Vec<_> = [0x4e2du16, 0xd800, 0xdc00]
            .into_iter()
            .flat_map(u16::to_ne_bytes)
            .collect();
        assert_eq!(decode_unicode(&ucs2, 2, false).unwrap(), "中��");
        let ucs4: Vec<_> = [0x1f40du32, 0xd800]
            .into_iter()
            .flat_map(u32::to_ne_bytes)
            .collect();
        assert_eq!(decode_unicode(&ucs4, 4, false).unwrap(), "🐍�");
        for (bytes, kind, ascii) in [
            (vec![0xff], 1, true),
            (vec![0], 2, false),
            (vec![], 3, false),
            (vec![], 2, true),
            (0x110000u32.to_ne_bytes().to_vec(), 4, false),
        ] {
            assert!(matches!(
                decode_unicode(&bytes, kind, ascii),
                Err(Error::Unicode)
            ));
        }
    }

    #[test]
    fn bounds_character_count_without_growing_output() {
        for (unit, kind, ascii, utf8_width) in [
            (vec![b'a'], 1, true, 1),
            (vec![0xe9], 1, false, 2),
            (0x4e2du16.to_ne_bytes().to_vec(), 2, false, 3),
            (0xd800u16.to_ne_bytes().to_vec(), 2, false, 3),
            (0x1f40du32.to_ne_bytes().to_vec(), 4, false, 4),
        ] {
            let mut bytes = unit.repeat(MAX_STRING_CHARS);
            let mut text = String::with_capacity(MAX_STRING_BYTES);
            let capacity = text.capacity();
            super::decode_unicode(&bytes, kind, ascii, &mut text).unwrap();
            assert_eq!(text.len(), MAX_STRING_CHARS * utf8_width);
            bytes.extend_from_slice(&unit);
            assert!(matches!(
                super::decode_unicode(&bytes, kind, ascii, &mut text),
                Err(Error::Length)
            ));
            assert_eq!(text.capacity(), capacity);
        }
    }

    #[cfg(not(miri))]
    #[test]
    fn accepts_max_characters_from_ucs4_storage() {
        recovery();
        let mut bytes = (b'a' as u32).to_ne_bytes().repeat(MAX_STRING_CHARS - 1);
        bytes.extend_from_slice(&0x1f40du32.to_ne_bytes());
        let object = string_object(&bytes, 4, false);
        assert_eq!(
            read::<TestTypes>(object.as_ptr() as usize).unwrap(),
            format!("{}🐍", "a".repeat(MAX_STRING_CHARS - 1))
        );
    }

    #[cfg(not(miri))]
    #[test]
    fn accepts_unicode_names_above_4096_encoded_bytes() {
        recovery();
        for (unit, kind, character) in [
            (0x4e2du16.to_ne_bytes().to_vec(), 2, "中"),
            (0x1f40du32.to_ne_bytes().to_vec(), 4, "🐍"),
        ] {
            let expected = character.repeat(2000);
            assert!(expected.len() > 4096);
            let object = string_object(&unit.repeat(2000), kind, false);
            assert_eq!(
                read::<TestTypes>(object.as_ptr() as usize).unwrap(),
                expected
            );
        }
    }

    #[cfg(not(miri))]
    #[test]
    fn reads_compact_and_noncompact_unicode_with_bounds_and_types() {
        recovery();
        for (bytes, kind, ascii, expected) in [
            (b"hello".to_vec(), 1, true, "hello"),
            (vec![0xe9], 1, false, "é"),
            (0x4e2du16.to_ne_bytes().to_vec(), 2, false, "中"),
            (0x1f40du32.to_ne_bytes().to_vec(), 4, false, "🐍"),
        ] {
            let mut object = string_object(&bytes, kind, ascii);
            assert_eq!(
                read::<TestTypes>(object.as_ptr() as usize).unwrap(),
                expected
            );
            // The noncompact representation has an external canonical data buffer.
            object.resize(layout::COMPACT_SIZE + 8, 0);
            // SAFETY: a live local object.
            let state =
                unsafe { word::<Kindasafe>(object.as_ptr() as usize, layout::UNICODE_STATE) }
                    .unwrap();
            put_word(
                &mut object,
                layout::UNICODE_STATE,
                state & !(layout::STATE_COMPACT as usize),
            );
            put_word(&mut object, layout::COMPACT_SIZE, bytes.as_ptr() as usize);
            assert_eq!(
                read::<TestTypes>(object.as_ptr() as usize).unwrap(),
                expected
            );
            put_word(&mut object, layout::UNICODE_LENGTH, usize::MAX);
            assert!(matches!(
                read::<TestTypes>(object.as_ptr() as usize),
                Err(Error::Length)
            ));
            put_word(&mut object, layout::OB_TYPE, 999);
            assert!(matches!(
                read::<TestTypes>(object.as_ptr() as usize),
                Err(Error::ObjectType(_))
            ));
        }
    }

    /// Reads the string at `address` through `Direct`, in place where it can.
    fn read_direct(address: usize) -> Result<String, Error> {
        let mut text = String::new();
        // SAFETY: the tests' objects are live and unchanged while read.
        unsafe {
            if let Some(text) = in_place::<Direct>(address)? {
                return Ok(text.to_owned());
            }
            super::read::<TestTypes, Direct>(address, &mut [], &mut text)?;
        }
        Ok(text)
    }

    #[test]
    fn unchecked_reads_borrow_compact_ascii_and_decode_the_rest() {
        let object = string_object(b"hello", 1, true);
        let address = object.as_ptr() as usize;
        // SAFETY: a live local object.
        let text = unsafe { in_place::<Direct>(address) }.unwrap().unwrap();
        assert_eq!(text, "hello");
        assert_eq!(text.as_ptr() as usize, address + layout::ASCII_SIZE);
        // SAFETY: a checked reader never borrows, and reads nothing for it.
        assert!(unsafe { in_place::<Kindasafe>(address) }.unwrap().is_none());

        // An unchecked reader has no length limit.
        let long = "a".repeat(MAX_STRING_CHARS + 1);
        let snakes = "🐍".repeat(MAX_STRING_CHARS + 1);
        for (bytes, kind, ascii, expected) in [
            (long.as_bytes().to_vec(), 1, true, long.as_str()),
            (vec![0xe9], 1, false, "é"),
            (0x4e2du16.to_ne_bytes().to_vec(), 2, false, "中"),
            (0x1f40du32.to_ne_bytes().to_vec(), 4, false, "🐍"),
            (
                0x1f40du32.to_ne_bytes().repeat(MAX_STRING_CHARS + 1),
                4,
                false,
                snakes.as_str(),
            ),
        ] {
            let mut object = string_object(&bytes, kind, ascii);
            // A live object has the type its code object guarantees: not read.
            put_word(&mut object, layout::OB_TYPE, 999);
            assert_eq!(read_direct(object.as_ptr() as usize).unwrap(), expected);
            // The noncompact representation, as of a str subclass instance.
            object.resize(layout::COMPACT_SIZE + 8, 0);
            let state = (kind as u64) << layout::STATE_KIND_SHIFT
                | if ascii { layout::STATE_ASCII } else { 0 };
            put_word(&mut object, layout::UNICODE_STATE, state as usize);
            put_word(&mut object, layout::COMPACT_SIZE, bytes.as_ptr() as usize);
            assert_eq!(read_direct(object.as_ptr() as usize).unwrap(), expected);
        }
        assert!(matches!(read_direct(0), Err(Error::ObjectType(0))));
        // Decoding still needs a known kind.
        let mut object = string_object(&[0xe9; 3], 1, false);
        put_word(&mut object, layout::UNICODE_LENGTH, 1);
        put_word(
            &mut object,
            layout::UNICODE_STATE,
            (3u64 << layout::STATE_KIND_SHIFT | layout::STATE_COMPACT) as usize,
        );
        assert!(matches!(
            read_direct(object.as_ptr() as usize),
            Err(Error::Unicode)
        ));
    }
}
