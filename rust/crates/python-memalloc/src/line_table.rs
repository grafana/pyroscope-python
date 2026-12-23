//! Decodes `co_linetable`, CPython 3.11 and later:
//! https://github.com/python/cpython/blob/v3.14.0/Objects/locations.md
//!
//! `pyroscope-python-resolve` has a decoder for the Signal profiler. That one reads possibly freed
//! memory through fault recovery and validates every byte. This one runs inside an allocation, on
//! a table that a running frame keeps alive, so it only skips to the entry it needs.

/// The source line of the instruction at `index`, counted in code units from the start of the
/// bytecode. An index before the start is a frame that has not run yet: its line is `first_line`.
///
/// Code without a location reports the line of the code before it. A malformed table gives a
/// wrong line, or 0.
pub fn line_number(table: &[u8], first_line: i32, index: isize) -> i32 {
    if index < 0 {
        return first_line;
    }
    let mut line = i64::from(first_line);
    let mut end = 0;
    let mut bytes = table.iter();
    while let Some(&header) = bytes.next() {
        match (header >> 3) & 15 {
            // No location.
            15 => {}
            // Line delta, end line delta, column, end column.
            14 => {
                line += signed_varint(&mut bytes);
                varint(&mut bytes);
                varint(&mut bytes);
                varint(&mut bytes);
            }
            // Line delta.
            13 => line += signed_varint(&mut bytes),
            // A delta of 0 to 2 lines, then two column bytes.
            code @ 10..=12 => {
                line += i64::from(code - 10);
                bytes.nth(1);
            }
            // The same line, then one column byte.
            _ => {
                bytes.next();
            }
        }
        end += isize::from(header & 7) + 1;
        if index < end {
            break;
        }
    }
    line.clamp(0, i64::from(i32::MAX)) as i32
}

fn signed_varint(bytes: &mut std::slice::Iter<'_, u8>) -> i64 {
    let value = varint(bytes);
    let magnitude = i64::from(value >> 1);
    if value & 1 == 0 {
        magnitude
    } else {
        -magnitude
    }
}

/// Six bits per byte, least significant first. Bit 6 is set when another byte follows.
fn varint(bytes: &mut std::slice::Iter<'_, u8>) -> u32 {
    let mut value = 0;
    let mut shift = 0;
    for &byte in bytes {
        value |= u32::from(byte & 63).checked_shl(shift).unwrap_or(0);
        if byte & 64 == 0 {
            break;
        }
        shift += 6;
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_every_form_and_keeps_the_line_where_there_is_no_location() {
        let table = [
            0x87, 0x01, // short, eight units, unchanged
            0xd0, 1, 2, // one line, delta 0
            0xd8, 1, 2, // one line, delta 1
            0xe0, 1, 2, // one line, delta 2
            0xe8, 0x49, 0x03, // no columns, delta -100
            0xf0, 0x48, 0x43, 0x01, 1, 2, 3,    // long, delta +2148
            0xf8, // no location
            0x80, 0x01, // short after no location
        ];
        let lines: Vec<_> = (-1..17)
            .map(|index| line_number(&table, 210, index))
            .collect();
        let expected: Vec<_> = [210; 9] // before the start, then the short form
            .into_iter()
            .chain([210, 211, 213, 113, 2261, 2261, 2261])
            .chain([2261; 2]) // past the end
            .collect();
        assert_eq!(lines, expected);
    }

    #[test]
    fn malformed_tables_end_without_a_panic() {
        assert_eq!(line_number(&[], 10, 0), 10);
        for table in [
            &[0x80][..],
            &[0xd0],
            &[0xe0, 1],
            &[0xe8],
            &[0xe8, 0x40],
            &[0xf0, 0, 0, 0],
            &[0xff; 64],
            &[0xe8, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x3f],
        ] {
            for first_line in [i32::MIN, 0, 10, i32::MAX] {
                for index in [0, 7, 1 << 20] {
                    assert!(line_number(table, first_line, index) >= 0, "{table:?}");
                }
            }
        }
    }

    #[cfg(not(miri))]
    #[test]
    fn matches_co_lines_of_the_target_python() {
        let python = std::env::var_os("Python3_EXECUTABLE").expect("target Python interpreter");
        let script = include_str!("../../../../scripts/tests/co_lines.py");
        for options in [&[][..], &["-X", "no_debug_ranges"]] {
            let output = std::process::Command::new(&python)
                .args(options)
                .args(["-c", script])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let mut checked = 0;
            for code in String::from_utf8(output.stdout).unwrap().lines() {
                let fields: Vec<_> = code.split('|').collect();
                let first_line = fields[0].parse().unwrap();
                let table: Vec<_> = (0..fields[1].len())
                    .step_by(2)
                    .map(|at| u8::from_str_radix(&fields[1][at..at + 2], 16).unwrap())
                    .collect();
                // The script prints a line per bytecode byte, and -1 where there is no location.
                for (index, expected) in fields[2].split(',').step_by(2).enumerate() {
                    if expected != "-1" {
                        let line = line_number(&table, first_line, index as isize);
                        assert_eq!(line.to_string(), expected, "index {index} of {code}");
                        checked += 1;
                    }
                }
            }
            assert!(checked > 500, "only {checked} instructions checked");
        }
    }
}
