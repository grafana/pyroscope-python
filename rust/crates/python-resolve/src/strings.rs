//! Reads CPython Unicode objects and decodes their canonical character storage.

use super::{Error, Memory, Types, check_type, copy_bytes, layout, read_u8, word};

// CPython counts code points; UCS4 storage and UTF-8 need at most four bytes each.
pub(super) const MAX_STRING_CHARS: usize = 4096;
pub(super) const MAX_STRING_BYTES: usize = 4 * MAX_STRING_CHARS;

/// `buffer` and `text` are storage for the result.
pub(super) fn read<'a, T: Types>(
    memory: impl Memory,
    address: usize,
    buffer: &'a mut [u8],
    text: &'a mut String,
) -> Result<&'a str, Error> {
    // Include/cpython/unicodeobject.h: PyUnicode_DATA / PyUnicode_KIND, PEP 393.
    // https://github.com/python/cpython/blob/v3.14.0/Include/cpython/unicodeobject.h
    check_type(memory, address, T::string())?;
    let len = word(memory, address, layout::UNICODE_LENGTH)?;
    if len > MAX_STRING_CHARS {
        return Err(Error::Length);
    }
    // CPython initializes only the first byte of the state. All flags are in it.
    let state = u64::from(read_u8(
        memory,
        address.wrapping_add(layout::UNICODE_STATE),
    )?);
    let kind = ((state & layout::STATE_KIND_MASK) >> layout::STATE_KIND_SHIFT) as usize;
    let ascii = state & layout::STATE_ASCII != 0;
    if !matches!(kind, 1 | 2 | 4) || (ascii && kind != 1) {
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
        word(memory, address, layout::COMPACT_SIZE)?
    };
    let size = len.checked_mul(kind).ok_or(Error::Length)?;
    let bytes = copy_bytes(memory, data, size, buffer)?;
    decode_unicode(bytes, kind, ascii, text)
}

/// Returns ASCII bytes as they are, and decodes others to `result`.
fn decode_unicode<'a>(
    bytes: &'a [u8],
    kind: usize,
    ascii: bool,
    result: &'a mut String,
) -> Result<&'a str, Error> {
    if !matches!(kind, 1 | 2 | 4) || !bytes.len().is_multiple_of(kind) || (ascii && kind != 1) {
        return Err(Error::Unicode);
    }
    if bytes.len() / kind > MAX_STRING_CHARS {
        return Err(Error::Length);
    }
    if ascii {
        if !bytes.is_ascii() {
            return Err(Error::Unicode);
        }
        // SAFETY: ASCII is valid UTF-8.
        return Ok(unsafe { str::from_utf8_unchecked(bytes) });
    }
    result.clear();
    for unit in bytes.chunks_exact(kind) {
        let codepoint = match kind {
            1 => u32::from(unit[0]),
            2 => u32::from(u16::from_ne_bytes(unit.try_into().unwrap())),
            4 => u32::from_ne_bytes(unit.try_into().unwrap()),
            _ => unreachable!(),
        };
        if codepoint > 0x10ffff {
            return Err(Error::Unicode);
        }
        // Python permits lone surrogates. Rust strings do not; replace each surrogate.
        // UCS2 data is a sequence of code points, not UTF-16 surrogate pairs.
        let character = char::from_u32(codepoint).unwrap_or(char::REPLACEMENT_CHARACTER);
        result.push(character);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    #[cfg(not(miri))]
    use super::super::Recovering;
    #[cfg(not(miri))]
    use super::super::tests::{TestTypes, put_word, recovery, string_object};
    use super::*;

    fn decode_unicode(bytes: &[u8], kind: usize, ascii: bool) -> Result<String, Error> {
        super::decode_unicode(bytes, kind, ascii, &mut String::new()).map(str::to_owned)
    }

    #[cfg(not(miri))]
    fn read<T: Types>(address: usize) -> Result<String, Error> {
        let mut buffer = vec![0; MAX_STRING_BYTES];
        super::read::<T>(Recovering, address, &mut buffer, &mut String::new()).map(str::to_owned)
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
            let decoded = super::decode_unicode(&bytes, kind, ascii, &mut text).unwrap();
            assert_eq!(decoded.len(), MAX_STRING_CHARS * utf8_width);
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
            let state = word(Recovering, object.as_ptr() as usize, layout::UNICODE_STATE).unwrap();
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
}
