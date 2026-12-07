//! Allocation-free line number resolution from CPython 3.11+'s PEP 657 `co_linetable`.
//!
//! Port of upstream's `profiling_helpers/linetable_parser.h` (`DataDog::parse_linetable`),
//! keeping its semantics: an entry without location info keeps the previous line, malformed or
//! truncated input never reads out of bounds, and the result is 0 when no line is known.
//! Pure byte arithmetic: no Python API calls, safe inside the allocator hook.
//! <https://github.com/python/cpython/blob/v3.14.0/Objects/locations.md>

/// Reads an unsigned 6-bit-chunk varint whose first byte is at `*i + 1`, leaving `*i` on its
/// last byte. Returns 0 on truncated or over-large (32 bits or more) input.
#[inline(always)]
fn read_varint(table: &[u8], i: &mut isize) -> u32 {
    let guard = table.len() as isize - 1;
    if *i >= guard {
        return 0;
    }
    // `*i < guard` keeps every index below `table.len()`.
    let byte = |i: isize| table[i as usize];

    // Accumulate in 64 bits so malformed input cannot overflow the shift before the check.
    *i += 1;
    let mut value = u64::from(byte(*i) & 63);
    let mut shift = 0u32;
    while *i < guard && byte(*i) & 64 != 0 {
        shift += 6;
        if shift >= 32 {
            // Bail out on over-large varints; skip the remaining continuation bytes.
            while *i < guard && byte(*i) & 64 != 0 {
                *i += 1;
            }
            return 0;
        }
        *i += 1;
        value |= u64::from(byte(*i) & 63) << shift;
    }
    // Keep the low 32 bits for zigzag decoding; `parse` clamps the resolved line.
    value as u32
}

#[inline(always)]
fn read_signed_varint(table: &[u8], i: &mut isize) -> i32 {
    let value = read_varint(table, i);
    // value >> 1 is at most i32::MAX.
    let magnitude = (value >> 1) as i32;
    if value & 1 != 0 {
        -magnitude
    } else {
        magnitude
    }
}

/// Returns the line of the instruction at `lasti` (in `_Py_CODEUNIT` units), `firstlineno` for a
/// negative `lasti`, or 0 if it cannot be determined.
pub(crate) fn parse(table: &[u8], lasti: i32, firstlineno: i32) -> i32 {
    if lasti < 0 {
        return firstlineno;
    }

    let len = table.len() as isize;
    let mut lineno = i64::from(firstlineno);
    // Each entry byte: bits[2:0] = (codeunit_delta - 1), bits[6:3] = info code.
    let mut i: isize = 0;
    let mut bc: i64 = 0;
    while i < len {
        let entry = table[i as usize];
        bc += i64::from(entry & 7) + 1;
        let info_code = (entry >> 3) & 15;
        match info_code {
            // No location info.
            15 => {}
            // Long form: signed varint line delta, then end line, column and end column.
            14 => {
                lineno = lineno.saturating_add(i64::from(read_signed_varint(table, &mut i)));
                read_varint(table, &mut i);
                read_varint(table, &mut i);
                read_varint(table, &mut i);
            }
            // No column data: signed varint line delta.
            13 => {
                lineno = lineno.saturating_add(i64::from(read_signed_varint(table, &mut i)));
            }
            // One-line forms: delta = info_code - 10, then two column bytes.
            10..=12 => {
                lineno += i64::from(info_code - 10);
                if i < len - 2 {
                    i += 2;
                }
            }
            // Short forms: same line, one column byte.
            _ => {
                if i < len - 1 {
                    i += 1;
                }
            }
        }
        if bc > i64::from(lasti) {
            break;
        }
        i += 1;
    }

    if lineno <= 0 {
        0
    } else {
        lineno.min(i64::from(i32::MAX)) as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_lasti_is_the_first_line() {
        assert_eq!(parse(&[], -1, 7), 7);
        assert_eq!(parse(&[0x80, 0x01], -1, 7), 7);
    }

    #[test]
    fn decodes_every_form() {
        let table = [
            0x87, 0x01, // short, eight units, same line
            0xd0, 1, 2, // one line, delta 0
            0xd8, 1, 2, // one line, delta 1
            0xe0, 1, 2, // one line, delta 2
            0xe8, 0x49, 0x03, // no columns, delta -100 (zigzag 201)
            0xf0, 0x48, 0x03, 1, 2, 3,    // long, delta +100 (zigzag 200)
            0xf8, // no location: keeps the line
            0x80, 0x01, // short, one unit
        ];
        let expected = [
            (0, 10),
            (7, 10),
            (8, 10),
            (9, 11),
            (10, 13),
            (11, -87),
            (12, 13),
            (13, 13),
            (14, 13),
            (1000, 13),
        ];
        for (lasti, line) in expected {
            let line = line.max(0);
            assert_eq!(parse(&table, lasti, 10), line, "lasti {lasti}");
        }
    }

    #[test]
    fn malformed_input_stays_in_bounds_and_clamps() {
        for table in [
            &[0xe8][..],
            &[0xf0],
            &[0xf0, 0x40],
            &[0xe8, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f],
            &[0xd0],
            &[0xd0, 1],
            &[0x80],
            &[0xff; 64],
            &[0x00; 64],
        ] {
            for lasti in [0, 1, 5, 100] {
                let line = parse(table, lasti, 10);
                assert!(line >= 0, "{table:?} {lasti}");
            }
        }
        // Lines at or below zero report "unknown".
        assert_eq!(parse(&[0xe8, 0x03], 0, 1), 0);
        // Large positive deltas clamp to i32::MAX rather than wrapping.
        assert_eq!(
            parse(&[0xe8, 0x3e, 0x7f, 0x7f, 0x7f, 0x7f], 0, i32::MAX),
            i32::MAX
        );
    }

    /// Compares every instruction's line with the running interpreter's `co_lines()`.
    /// Upstream's parser keeps the previous line where CPython reports none, so those
    /// instructions are only checked to resolve to some line.
    #[cfg(not(miri))]
    #[test]
    fn matches_running_cpython_co_lines() {
        let Some(python) = std::env::var_os("Python3_EXECUTABLE") else {
            panic!("Python3_EXECUTABLE must name the target interpreter");
        };
        let script = include_str!("../../../../scripts/tests/co_lines.py");
        for no_columns in [false, true] {
            let mut command = std::process::Command::new(&python);
            if no_columns {
                command.args(["-X", "no_debug_ranges"]);
            }
            let output = command.args(["-c", script]).output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8(output.stdout).unwrap();
            let mut checked = 0;
            for fixture in stdout.lines() {
                let fields: Vec<_> = fixture.split('|').collect();
                let first: i32 = fields[0].parse().unwrap();
                let table: Vec<u8> = (0..fields[1].len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&fields[1][i..i + 2], 16).unwrap())
                    .collect();
                // co_lines() is indexed by byte; lasti counts two-byte code units.
                for (offset, expected) in fields[2].split(',').enumerate().step_by(2) {
                    let expected: i32 = expected.parse().unwrap();
                    let line = parse(&table, (offset / 2) as i32, first);
                    if expected >= 0 {
                        assert_eq!(
                            line, expected,
                            "no_columns={no_columns}, offset={offset}, fixture={fixture}"
                        );
                        checked += 1;
                    } else {
                        assert!(line >= 0);
                    }
                }
            }
            assert!(
                checked > 1000,
                "the oracle must exercise substantial bytecode: {checked}"
            );
        }
    }
}
