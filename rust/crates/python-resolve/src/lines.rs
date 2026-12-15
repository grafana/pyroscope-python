//! Resolves line-number modes using the target CPython's co_linetable decoder.
//!
//! Offsets are bytes, ranges are half-open, and -1 means no source line. The decoder
//! consumes untrusted bytes, checking truncation and arithmetic.

use super::{Error, Frame, Lines, Memory, Types, check_type, integer, layout, word};
use std::marker::PhantomData;

// Bound decoder work for reused addresses or torn reads.
const MAX_LINE_TABLE_BYTES: usize = 1 << 20;

mod v3_11;

use v3_11::line_number as decode;

struct Table<M: Memory> {
    address: usize,
    end: usize,
    _memory: PhantomData<M>,
}

impl<M: Memory> Table<M> {
    unsafe fn new(address: usize, len: usize) -> Result<Self, Error> {
        if M::CHECKED && len > MAX_LINE_TABLE_BYTES {
            return Err(Error::Length);
        }
        Ok(Self {
            address,
            end: address.wrapping_add(len),
            _memory: PhantomData,
        })
    }

    #[inline(always)]
    fn is_empty(&self) -> bool {
        self.address == self.end
    }

    #[inline(always)]
    fn next(&mut self) -> Result<u8, Error> {
        if self.is_empty() {
            return Err(Error::LineTable);
        }
        // SAFETY: the resolver's recovery and source-borrow preconditions apply.
        // Read only a byte within the declared table, without forming a source reference.
        let byte = unsafe { M::u8(self.address) }.map_err(|_| Error::ReadMemory)?;
        self.address = self.address.wrapping_add(1);
        Ok(byte)
    }

    #[inline(always)]
    fn skip(&mut self, count: usize) -> Result<(), Error> {
        if self.end.wrapping_sub(self.address) < count {
            return Err(Error::LineTable);
        }
        self.address = self.address.wrapping_add(count);
        Ok(())
    }

    #[inline(always)]
    fn plain_varint(&mut self) -> u32 {
        let mut value = 0u32;
        for shift in (0..32).step_by(6) {
            if self.is_empty() {
                break;
            }
            let Ok(byte) = (unsafe { M::u8(self.address) }) else {
                break;
            };
            self.address = self.address.wrapping_add(1);
            value |= u32::from(byte & 63) << shift;
            if byte & 64 == 0 {
                break;
            }
        }
        value
    }
}

pub(super) unsafe fn resolve<T: Types, M: Memory>(
    frame: &Frame,
    mode: Lines,
) -> Result<i32, Error> {
    Ok(match mode {
        Lines::NoLine => 0,
        Lines::First => unsafe { integer::<M>(frame.code, layout::CO_FIRSTLINENO) }?,
        Lines::LastInstruction => {
            let offset = instruction_offset::<M>(frame)?;
            let first = unsafe { integer::<M>(frame.code, layout::CO_FIRSTLINENO) }?;
            if offset < 0 {
                first
            } else {
                let address = unsafe { word::<M>(frame.code, layout::CO_LINETABLE) }?;
                unsafe { check_type::<M>(address, T::bytes()) }?;
                let len = unsafe { word::<M>(address, layout::BYTES_SIZE) }?;
                let table =
                    unsafe { Table::<M>::new(address.wrapping_add(layout::BYTES_DATA), len) }?;
                line_number(table, first, offset)?
            }
        }
    })
}

#[inline(always)]
fn instruction_offset<M: Memory>(frame: &Frame) -> Result<i32, Error> {
    // CPython's _Py_CODEUNIT is two bytes. Instructions point into co_code_adaptive.
    // A frame that has not started can point one unit before it.
    if !M::CHECKED {
        let start = frame.code.wrapping_add(layout::CO_CODE_ADAPTIVE);
        return Ok(frame.instr.wrapping_sub(start) as isize as i32);
    }
    let start = frame
        .code
        .checked_add(layout::CO_CODE_ADAPTIVE)
        .ok_or(Error::InstructionOffset)?;
    let offset = if frame.instr == start - 2 {
        -2
    } else {
        let offset = frame
            .instr
            .checked_sub(start)
            .ok_or(Error::InstructionOffset)?;
        isize::try_from(offset).map_err(|_| Error::InstructionOffset)?
    };
    if offset < -2 || offset % 2 != 0 {
        return Err(Error::InstructionOffset);
    }
    i32::try_from(offset).map_err(|_| Error::InstructionOffset)
}

#[inline(always)]
fn line_number<M: Memory>(table: Table<M>, first: i32, offset: i32) -> Result<i32, Error> {
    if offset < 0 {
        return Ok(first);
    }
    decode(table, first, offset)
}

#[cfg(test)]
mod tests {
    use super::super::tests::recorded_frame;
    use super::*;
    use crate::{Direct, Kindasafe};

    pub(crate) fn kindasafe_table(address: usize, len: usize) -> Result<Table<Kindasafe>, Error> {
        unsafe { Table::new(address, len) }
    }

    pub(crate) fn direct_table(bytes: &[u8]) -> Table<Direct> {
        unsafe { Table::new(bytes.as_ptr() as usize, bytes.len()) }.unwrap()
    }

    #[test]
    fn converts_instructions_to_byte_offsets() {
        let frame = recorded_frame(4096, 24);
        let start = recorded_frame(4096, 0);
        let before = Frame {
            instr: start.instr - 2,
            ..start
        };
        for (frame, offset) in [(frame, 24), (start, 0), (before, -2)] {
            assert_eq!(instruction_offset::<Kindasafe>(&frame).unwrap(), offset);
            assert_eq!(instruction_offset::<Direct>(&frame).unwrap(), offset);
        }
        let too_far = recorded_frame(4096, i32::MAX as usize + 1);
        assert!(instruction_offset::<Kindasafe>(&too_far).is_err());
        for frame in [
            Frame {
                instr: start.instr - 4,
                ..start
            },
            Frame {
                instr: start.instr + 1,
                ..start
            },
            Frame {
                code: usize::MAX,
                instr: 0,
            },
        ] {
            assert!(instruction_offset::<Kindasafe>(&frame).is_err());
        }
        assert_eq!(
            instruction_offset::<Direct>(&Frame {
                instr: start.instr - 4,
                ..start
            })
            .unwrap(),
            -4
        );
    }

    #[test]
    fn direct_table_reads_within_its_length_without_a_size_limit() {
        let bytes = [11u8, 22];
        let mut table = direct_table(&bytes);
        assert_eq!(table.next().unwrap(), 11);
        assert_eq!(table.next().unwrap(), 22);
        assert!(matches!(table.next(), Err(Error::LineTable)));
        assert!(matches!(direct_table(&[]).next(), Err(Error::LineTable)));
        let table = unsafe { Table::<Direct>::new(1, MAX_LINE_TABLE_BYTES + 1) };
        assert!(table.is_ok());
    }

    fn garbage_tables(rounds: usize, mut check: impl FnMut(&[u8], i32, i32)) {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            state.wrapping_mul(0x2545_f491_4f6c_dd1d)
        };
        let mut table = Vec::new();
        for round in 0..rounds {
            table.clear();
            table.extend((0..round % 48).map(|_| next() as u8));
            let offset = (next() % 128) as i32 * 2 - 2;
            let first = (next() % 2000) as i32 - 1000;
            check(&table, first, offset);
        }
    }

    #[test]
    fn direct_decoder_stays_within_arbitrary_tables() {
        #[cfg(not(miri))]
        let memory = GuardedMemory::new();
        garbage_tables(
            if cfg!(miri) { 200 } else { 50_000 },
            |table, first, offset| {
                #[cfg(miri)]
                let table: &[u8] = &table.to_vec().into_boxed_slice();
                #[cfg(not(miri))]
                let table = {
                    let address = memory.write_prefix(table);
                    unsafe { std::slice::from_raw_parts(address as *const u8, table.len()) }
                };
                let _ = line_number(direct_table(table), first, offset);
            },
        );
    }

    #[cfg(not(miri))]
    #[test]
    fn kindasafe_decoder_stays_within_arbitrary_tables() {
        super::super::tests::recovery();
        let memory = GuardedMemory::new();
        garbage_tables(50_000, |table, first, offset| {
            let address = memory.write_prefix(table);
            let result = line_number(
                kindasafe_table(address, table.len()).unwrap(),
                first,
                offset,
            );
            assert!(
                !matches!(result, Err(Error::ReadMemory)),
                "{table:?} {first} {offset}"
            );
        });
    }

    #[cfg(not(miri))]
    #[test]
    fn table_reads_live_bytes_with_length_bounds() {
        super::super::tests::recovery();
        let mut bytes = [11u8, 22];
        let mut table = kindasafe_table(bytes.as_ptr() as usize, bytes.len()).unwrap();
        assert_eq!(table.next().unwrap(), 11);
        bytes[1] = 33;
        assert_eq!(table.next().unwrap(), bytes[1]);
        assert!(matches!(table.next(), Err(Error::LineTable)));
        let mut empty = kindasafe_table(0, 0).unwrap();
        assert!(matches!(empty.next(), Err(Error::LineTable)));
        assert!(matches!(
            kindasafe_table(0, MAX_LINE_TABLE_BYTES + 1),
            Err(Error::Length)
        ));
    }

    #[cfg(not(miri))]
    #[test]
    fn decodes_readable_prefix_without_copying_unreadable_tail() {
        super::super::tests::recovery();
        let memory = GuardedMemory::new();

        let address = memory.write_prefix(&[0x80, 0x01, 0x80]);
        assert_eq!(
            v3_11::line_number(kindasafe_table(address, 4).unwrap(), 10, 0).unwrap(),
            10
        );
        assert!(matches!(
            v3_11::line_number(kindasafe_table(address, 4).unwrap(), 10, 2),
            Err(Error::ReadMemory)
        ));

        // A complete entry ending at the last readable byte must not overread.
        let address = memory.write_prefix(&[0x80, 0x01]);
        assert_eq!(
            v3_11::line_number(kindasafe_table(address, 2).unwrap(), 10, 0).unwrap(),
            10
        );
    }

    #[cfg(not(miri))]
    struct GuardedMemory {
        address: *mut libc::c_void,
        page_size: usize,
    }

    #[cfg(not(miri))]
    impl GuardedMemory {
        fn new() -> Self {
            // SAFETY: sysconf takes no pointers; the mapping is owned until Drop.
            let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            assert!(page_size > 0);
            let page_size = page_size as usize;
            // SAFETY: request two anonymous private pages with no fixed address.
            let address = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    page_size * 2,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            assert_ne!(address, libc::MAP_FAILED);
            let memory = Self { address, page_size };
            // SAFETY: the second page is aligned and belongs to this mapping.
            assert_eq!(
                unsafe { libc::mprotect(address.byte_add(page_size), page_size, libc::PROT_NONE) },
                0
            );
            memory
        }

        fn write_prefix(&self, bytes: &[u8]) -> usize {
            assert!(bytes.len() <= self.page_size);
            // SAFETY: the destination is within the writable first page and disjoint
            // from the fixture bytes. No source reference survives into decoding.
            unsafe {
                let address = self.address.cast::<u8>().add(self.page_size - bytes.len());
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), address, bytes.len());
                address as usize
            }
        }
    }

    #[cfg(not(miri))]
    impl Drop for GuardedMemory {
        fn drop(&mut self) {
            // SAFETY: this test owns both pages and no decoder uses them after Drop.
            unsafe {
                libc::munmap(self.address, self.page_size * 2);
            }
        }
    }

    #[cfg(not(miri))]
    fn oracle(script: &str) -> [(bool, String); 2] {
        // Generate the oracle with the target interpreter, never with another decoder.
        let python = std::env::var_os("Python3_EXECUTABLE").expect("target Python interpreter");
        [false, true].map(|no_columns| {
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
            (no_columns, String::from_utf8(output.stdout).unwrap())
        })
    }

    #[cfg(not(miri))]
    fn hex(text: &str) -> Vec<u8> {
        text.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    #[cfg(not(miri))]
    fn decode_both(table: &[u8], first: i32, offset: i32) -> i32 {
        let checked = line_number(
            kindasafe_table(table.as_ptr() as usize, table.len()).unwrap(),
            first,
            offset,
        )
        .unwrap();
        assert_eq!(
            line_number(direct_table(table), first, offset).unwrap(),
            checked
        );
        checked
    }

    #[cfg(not(miri))]
    #[test]
    fn matches_running_cpython_co_lines_for_every_byte() {
        super::super::tests::recovery();
        for (no_columns, stdout) in oracle(include_str!("../../../../scripts/tests/co_lines.py")) {
            let mut count = 0;
            for fixture in stdout.lines() {
                let fields: Vec<_> = fixture.split('|').collect();
                let first = fields[0].parse().unwrap();
                let table = hex(fields[1]);
                for (offset, expected) in fields[2].split(',').enumerate() {
                    assert_eq!(
                        decode_both(&table, first, offset as i32),
                        expected.parse::<i32>().unwrap(),
                        "CPython {:?}, no_columns={no_columns}, offset={offset}, fixture={fixture}",
                        pyroscope_python_unwind::PY_VERSION
                    );
                    count += 1;
                }
            }
            assert!(
                count > 1000,
                "oracle must exercise substantial bytecode: {count}"
            );
        }
    }
}
