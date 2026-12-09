//! CPython 3.11 and later's co_linetable location entries:
//! https://github.com/python/cpython/blob/v3.14.0/Objects/locations.md
//! https://github.com/python/cpython/blob/v3.14.0/Objects/codeobject.c

use super::{Error, Memory, Table};

pub(super) fn line_number<M: Memory>(
    mut table: Table<M>,
    first: i32,
    offset: i32,
) -> Result<i32, Error> {
    let mut line = first;
    let mut end = 0i32;
    while !table.is_empty() {
        let header = table.next()?;
        if M::CHECKED && header & 0x80 == 0 {
            return Err(Error::LineTable);
        }
        let code = (header >> 3) & 15;
        // The column bytes are read only to be checked.
        let delta = match code {
            0..=9 => {
                if M::CHECKED {
                    payload(&mut table)?;
                } else {
                    table.skip(1)?;
                }
                0
            }
            10..=12 => {
                if M::CHECKED {
                    payload(&mut table)?;
                    payload(&mut table)?;
                } else {
                    table.skip(2)?;
                }
                i32::from(code - 10)
            }
            13 | 14 => {
                let encoded = varint(&mut table)?;
                let magnitude = (encoded >> 1) as i32;
                let delta = if encoded & 1 == 0 {
                    magnitude
                } else {
                    -magnitude
                };
                if code == 14 {
                    // End line delta and both columns do not affect the start line.
                    varint(&mut table)?;
                    varint(&mut table)?;
                    varint(&mut table)?;
                }
                delta
            }
            15 => 0,
            _ => unreachable!(),
        };
        let units = (i32::from(header & 7) + 1) * 2;
        if M::CHECKED {
            line = line.checked_add(delta).ok_or(Error::LineTable)?;
            end = end.checked_add(units).ok_or(Error::LineTable)?;
        } else {
            line = line.wrapping_add(delta);
            end = end.wrapping_add(units);
        }
        if offset < end {
            return Ok(if code == 15 { -1 } else { line });
        }
    }
    Ok(-1)
}

#[inline(always)]
fn payload<M: Memory>(table: &mut Table<M>) -> Result<u8, Error> {
    let byte = table.next()?;
    if M::CHECKED && byte & 0x80 != 0 {
        return Err(Error::LineTable);
    }
    Ok(byte)
}

#[inline(always)]
fn varint<M: Memory>(table: &mut Table<M>) -> Result<u32, Error> {
    if !M::CHECKED {
        return Ok(table.plain_varint());
    }
    let mut value = 0u32;
    for shift in (0..32).step_by(6) {
        let byte = payload(table)?;
        let part = u32::from(byte & 63);
        if part > u32::MAX >> shift {
            return Err(Error::LineTable);
        }
        value |= part << shift;
        if byte & 64 == 0 {
            return Ok(value);
        }
    }
    Err(Error::LineTable)
}

#[cfg(test)]
mod tests {
    use super::super::tests::direct_table;
    use super::*;

    /// Decodes with both readers, which must agree on a well-formed table.
    fn decode(table: &[u8], first: i32, offset: i32) -> Result<i32, Error> {
        let direct = line_number(direct_table(table), first, offset);
        #[cfg(not(miri))]
        {
            super::super::super::tests::recovery();
            let checked = line_number(
                super::super::tests::kindasafe_table(table.as_ptr() as usize, table.len())?,
                first,
                offset,
            );
            if let Ok(line) = checked {
                assert_eq!(direct.unwrap(), line, "{table:?} {first} {offset}");
            }
            checked
        }
        #[cfg(miri)]
        direct
    }

    #[test]
    fn empty_table_has_no_line_mapping() {
        for offset in [0, 2, i32::MAX] {
            assert_eq!(decode(&[], 10, offset).unwrap(), -1);
        }
    }

    #[test]
    fn locations_cover_all_forms_and_preserve_line_across_missing_locations() {
        let table = [
            0x87, 0x01, // short, eight units, unchanged
            0xd0, 1, 2, // one line, delta 0
            0xd8, 1, 2, // one line, delta 1
            0xe0, 1, 2, // one line, delta 2
            0xe8, 0x49, 0x03, // no columns, delta -100
            0xf0, 0x48, 0x03, 1, 2, 3,    // long, delta +100
            0xf8, // no location
            0x80, 0x01, // short after no location
        ];
        let expected: Vec<_> = [10; 16]
            .into_iter()
            .chain([10, 10, 11, 11, 13, 13, -87, -87, 13, 13, -1, -1, 13, 13])
            .collect();
        for (offset, line) in expected.into_iter().enumerate() {
            assert_eq!(
                decode(&table, 10, offset as i32).unwrap(),
                line,
                "offset {offset}"
            );
        }
        assert_eq!(decode(&table, 10, 30).unwrap(), -1);
    }

    /// Bad headers, truncated entries, and varints too long for 32 bits.
    const MALFORMED: [&[u8]; 8] = [
        &[0],
        &[0x80],
        &[0x80, 0x80],
        &[0xd0, 0],
        &[0xe8, 0x40],
        &[0xf0, 0, 0, 0],
        &[0xe8, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x04],
        &[0xe8, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0],
    ];

    /// Without the checks a malformed table gives some line, read within the table.
    #[test]
    fn plain_loads_stay_within_malformed_tables() {
        for table in MALFORMED {
            for offset in [0, 2, 30] {
                let _ = line_number(direct_table(table), 10, offset);
            }
        }
    }

    #[cfg(not(miri))]
    #[test]
    fn malformed_locations_fail_without_panics_or_unbounded_varints() {
        for table in MALFORMED {
            assert!(decode(table, 10, 0).is_err(), "{table:?}");
        }
        // Validate the next header only when the requested offset needs it.
        assert_eq!(decode(&[0x80, 0, 0], 10, 0).unwrap(), 10);
        assert!(matches!(
            decode(&[0x80, 0, 0], 10, 2),
            Err(Error::LineTable)
        ));
        assert!(decode(&[0xe8, 2], i32::MAX, 0).is_err());
        assert!(decode(&[0xe8, 3], i32::MIN, 0).is_err());
    }
}
