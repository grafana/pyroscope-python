//! Allocation-free line number resolution from CPython's `co_linetable`.
//!
//! Port of dd's `profiling_helpers/linetable_parser.h` (`DataDog::parse_linetable`,
//! `read_varint`, `read_signed_varint`). This is pure byte parsing: no Python API
//! calls, no allocation, which makes it safe inside the allocator hook. The caller
//! gets the table bytes and `lasti` from the code object and the frame
//! (`frame::memalloc_get_lineno`).
//!
//! Only the 3.11+ branch is ported, the PEP 657 location table
//! (`Objects/locations.md` in CPython): the build rejects older interpreters, so
//! dd's 3.10 (PEP 626) and 3.9 (`co_lnotab`) branches would be dead code.
//!
//! Like dd, the parser trusts the table's framing (it does not check the
//! entry-start bit) and never reads out of bounds, whatever the bytes are.

/// dd's `read_varint`: reads the unsigned varint whose first byte follows `table[*i]`,
/// leaving `*i` at its last byte. Returns 0, without reading, at the end of the table.
///
/// Inlined, as dd's header functions are (GCC inlines them into the parser), so
/// that `*i` stays in a register. `get` instead of indexing: dd's guard (`*i <
/// len - 1` before each read) is the bounds check.
#[inline(always)]
fn read_varint(table: &[u8], i: &mut usize) -> u32 {
    // The index of the byte to read. *i < table.len() <= isize::MAX, so this
    // does not overflow.
    let mut j = *i + 1;
    let Some(&first) = table.get(j) else {
        return 0;
    };

    // Accumulate in 64 bits in case the data we read is malformed, a 32 bit
    // accumulator could overflow on the << shift before we check for overflow.
    let mut val = u64::from(first & 63);
    let mut byte = first;
    let mut shift: u32 = 0;
    while byte & 64 != 0 {
        let Some(&next) = table.get(j + 1) else {
            break;
        };
        shift += 6;

        if shift >= 32 {
            // Bail out on over-large varints from malformed input; advance i
            // past remaining continuation bytes to leave it in a consistent
            // state, even though callers don't rely on the value of i or reuse it.
            while j + 1 < table.len() && table[j] & 64 != 0 {
                j += 1;
            }
            *i = j;

            return 0;
        }

        j += 1;
        val |= u64::from(next & 63) << shift;
        byte = next;
    }
    *i = j;

    // shift stays below 32, so val holds at most 36 significant bits.
    // Keep the low 32 bits for zigzag decoding; parse_linetable clamps the
    // final resolved line. Clamping to INT_MAX here would turn a valid
    // unsigned encoding of a large positive delta into an odd value and
    // decode it as a large negative line.
    val as u32
}

/// dd's `read_signed_varint`: zigzag decoding of [`read_varint`].
#[inline(always)]
fn read_signed_varint(table: &[u8], i: &mut usize) -> i32 {
    let val = read_varint(table, i);
    // val >> 1 is at most i32::MAX, so these conversions are lossless.
    let magnitude = (val >> 1) as i32;
    if val & 1 != 0 { -magnitude } else { magnitude }
}

/// dd's `parse_linetable`: the line number of the code unit at `lasti`.
///
/// - `table`: the raw bytes of `co_linetable` (PEP 657 location table).
/// - `lasti`: last instruction index, in `_Py_CODEUNIT` units, matching the
///   table's bytecode counter.
/// - `firstlineno`: `co_firstlineno` of the code object.
///
/// Returns the resolved line number, or 0 if it cannot be determined. A negative
/// `lasti` (a frame that has not started yet) resolves to `firstlineno`. An entry
/// without location info keeps the previous line, and a `lasti` past the table
/// gets the last line.
///
/// Not inlined into the frame walk, where GCC inlines dd's: inlined, the
/// walk and the parser executed about 2% more instructions per frame
/// (callgrind, CPython 3.13), and whether the inliner did it depended on
/// unrelated code.
#[inline(never)]
pub(crate) fn parse_linetable(table: &[u8], lasti: i32, firstlineno: i32) -> i32 {
    if lasti < 0 {
        return firstlineno;
    }
    let lasti = lasti as usize;

    // Accumulate in a signed 64-bit value in case the data we read is malformed, a 32 bit
    // accumulator could overflow on the << shift before we check for overflow.
    // Plain additions, as in dd, cannot overflow it: every entry advances bc by
    // at least 1 and the loop stops once bc passes lasti, so at most lasti + 1
    // <= 2^31 deltas are added, each of magnitude below 2^31. For the same
    // reason bc stays below lasti + 9.
    let mut lineno = i64::from(firstlineno);

    // Each entry byte: bits[2:0] = (codeunit_delta - 1), bits[6:3] = info code.
    // dd's `i < len - n` tests are `i + n < len` on the unsigned index: i <
    // len, so the sum does not overflow.
    let len = table.len();
    let mut i: usize = 0;
    let mut bc: usize = 0;
    while let Some(&entry) = table.get(i) {
        bc += usize::from(entry & 7) + 1;
        let info_code = (entry >> 3) & 15;
        match info_code {
            // No location info
            15 => {}
            // Long form: signed varint line delta + 3 varints
            14 => {
                lineno += i64::from(read_signed_varint(table, &mut i));
                read_varint(table, &mut i); // end_line
                read_varint(table, &mut i); // column
                read_varint(table, &mut i); // end_column
            }
            // No column data: signed varint line delta
            13 => {
                lineno += i64::from(read_signed_varint(table, &mut i));
            }
            // New lineno: delta = info_code - 10, skip 2 column bytes
            10..=12 => {
                lineno += i64::from(info_code - 10);
                if i + 2 < len {
                    i += 2;
                }
            }
            // Same line, skip 1 column byte
            _ => {
                if i + 1 < len {
                    i += 1;
                }
            }
        }
        if bc > lasti {
            break;
        }
        i += 1;
    }

    if lineno <= 0 {
        return 0;
    }

    lineno.min(i64::from(i32::MAX)) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    // Entry headers: 0x80 | info_code << 3 | (code units - 1).
    const fn entry(info_code: u8, units: u8) -> u8 {
        0x80 | info_code << 3 | (units - 1)
    }

    #[test]
    fn negative_lasti_resolves_to_the_first_line() {
        // 3.11 and 3.12 frames that have not started point one code unit
        // before the code, so lasti is -1.
        for firstlineno in [-5, 0, 7, i32::MAX] {
            assert_eq!(parse_linetable(&[], -1, firstlineno), firstlineno);
            assert_eq!(
                parse_linetable(&[entry(10, 1), 0, 0], i32::MIN, firstlineno),
                firstlineno
            );
        }
    }

    #[test]
    fn decodes_every_entry_form_per_code_unit() {
        let table = [
            entry(0, 2),
            0x01, // short form: same line, one column byte
            entry(11, 1),
            1,
            2, // one-line form: +1, two column bytes
            entry(12, 2),
            1,
            2, // one-line form: +2
            entry(13, 1),
            0x49,
            0x03, // no columns: zigzag 0xc9 = -100 (varint 0x09 | 0x03 << 6)
            entry(14, 1),
            0x48,
            0x03,
            0x01,
            0x02,
            0x03,         // long form: zigzag 0xc8 = +100, end line, columns
            entry(15, 2), // no location: keeps the line
            entry(10, 1),
            0x01,
            0x02, // one-line form: +0
        ];
        let expected = [10, 10, 11, 13, 13, -87, 13, 13, 13, 13];
        for (lasti, line) in expected.into_iter().enumerate() {
            let line = line.max(0);
            assert_eq!(
                parse_linetable(&table, lasti as i32, 10),
                line,
                "lasti {lasti}"
            );
        }
        // Past the end: the last computed line.
        assert_eq!(parse_linetable(&table, 1000, 10), 13);
        assert_eq!(parse_linetable(&[], 0, 10), 10);
    }

    #[test]
    fn clamps_the_result_to_positive_int() {
        // A first line of 0 stays 0, negative lines become 0.
        assert_eq!(parse_linetable(&[entry(0, 1), 0], 0, 0), 0);
        assert_eq!(parse_linetable(&[entry(13, 1), 0x03], 0, 1), 0); // 1 - 1
        assert_eq!(parse_linetable(&[entry(13, 1), 0x05], 0, 1), 0); // 1 - 2
        // Overflowing i32 clamps to i32::MAX instead of wrapping.
        let plus_max = [entry(13, 1), 0x7e, 0x7f, 0x7f, 0x7f, 0x7f, 0x03]; // +2^31-1
        assert_eq!(parse_linetable(&plus_max, 0, 1), i32::MAX);
        assert_eq!(parse_linetable(&plus_max, 0, i32::MAX), i32::MAX);
    }

    #[test]
    fn varints_bail_out_on_overlong_encodings() {
        // Six continuation bytes push the shift to 36: the delta reads as 0 and
        // the remaining continuation bytes are skipped.
        let mut i = 0;
        let table = [entry(13, 1), 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x01];
        assert_eq!(read_varint(&table, &mut i), 0);
        assert_eq!(i, 8);
        assert_eq!(parse_linetable(&table, 0, 10), 10);
        // At the last byte there is nothing to read.
        let mut i = 0;
        assert_eq!(read_varint(&[entry(13, 1)], &mut i), 0);
        assert_eq!(i, 0);
        // A continuation bit on the last byte stops the varint there.
        let mut i = 0;
        assert_eq!(read_varint(&[entry(13, 1), 0x41], &mut i), 1);
        assert_eq!(i, 1);
        let mut i = 0;
        assert_eq!(read_signed_varint(&[entry(13, 1), 0x03], &mut i), -1);
    }

    #[test]
    fn truncated_entries_do_not_read_past_the_table() {
        for table in [
            &[entry(10, 1)][..],
            &[entry(10, 1), 0],
            &[entry(0, 1)],
            &[entry(14, 1), 0x02],
            &[entry(14, 1), 0x42],
            &[entry(13, 1)],
        ] {
            for lasti in [0, 1, 100] {
                parse_linetable(table, lasti, 10);
            }
        }
        assert_eq!(parse_linetable(&[entry(11, 1)], 0, 10), 11);
        assert_eq!(parse_linetable(&[entry(14, 1), 0x02], 0, 10), 11);
    }

    #[test]
    fn arbitrary_bytes_never_panic() {
        // xorshift64*, fixed seed: deterministic garbage tables of every length.
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            state.wrapping_mul(0x2545_f491_4f6c_dd1d)
        };
        let rounds = if cfg!(miri) { 64 } else { 20_000 };
        let mut table = Vec::new();
        for round in 0..rounds {
            table.clear();
            table.extend((0..round % 48).map(|_| next() as u8));
            let lasti = (next() % 64) as i32 - 1;
            let firstlineno = (next() % 2000) as i32 - 1000;
            let line = parse_linetable(&table, lasti, firstlineno);
            assert!(line >= 0 || lasti < 0, "{table:?} {lasti} {firstlineno}");
        }
    }

    /// Every code unit of every code object the target interpreter compiles from a
    /// set of stdlib modules and synthetic sources, against its own `co_positions()`
    /// (cross-checked with `co_lines()` by the script), with and without column data.
    #[cfg(not(miri))]
    #[test]
    fn matches_running_cpython_co_positions_for_every_code_unit() {
        // Generate the oracle with the target interpreter, never with another decoder.
        let python = std::env::var_os("Python3_EXECUTABLE").expect("target Python interpreter");
        let script = include_str!("../../../scripts/tests/memalloc_linetable.py");
        let version = pyroscope_python_offsets::PY_VERSION;
        for no_columns in [false, true] {
            let mut command = std::process::Command::new(&python);
            if no_columns {
                command.args(["-X", "no_debug_ranges"]);
            }
            let output = command.args(["-I", "-c", script]).output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8(output.stdout).unwrap();
            let (mut codes, mut units, mut unmapped) = (0, 0, 0);
            for fixture in stdout.lines() {
                let fields: Vec<_> = fixture.split('|').collect();
                assert_eq!(fields.len(), 4, "{fixture}");
                let reported: (u8, u8) = {
                    let (major, minor) = fields[0].split_once('.').unwrap();
                    (major.parse().unwrap(), minor.parse().unwrap())
                };
                assert_eq!(reported, version, "the oracle must run the build's Python");
                let firstlineno: i32 = fields[1].parse().unwrap();
                let table: Vec<u8> = fields[2]
                    .as_bytes()
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                    .collect();
                // dd keeps the running line across entries without location info,
                // where co_positions() reports None: the previous mapped line, or
                // co_firstlineno before the first one (CPython's computed_line).
                let mut computed = firstlineno;
                for (lasti, line) in fields[3].split(',').enumerate() {
                    let expected = match line {
                        "" => {
                            unmapped += 1;
                            computed
                        }
                        line => {
                            computed = line.parse().unwrap();
                            computed
                        }
                    };
                    assert_eq!(
                        parse_linetable(&table, lasti as i32, firstlineno),
                        expected.max(0),
                        "CPython {version:?}, no_columns={no_columns}, lasti={lasti}, \
                         fixture={fixture}"
                    );
                    units += 1;
                }
                codes += 1;
            }
            assert!(
                codes > 1000 && units > 100_000 && unmapped > 0,
                "the oracle must exercise substantial bytecode: {codes} code objects, \
                 {units} code units, {unmapped} without location"
            );
        }
    }
}
