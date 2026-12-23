//! The ways to read CPython's memory.

pub use kindasafe::ReadMemError;

/// Reads CPython's memory without forming a reference to it. Addresses may be unaligned.
///
/// The reads are safe functions. What they rely on is documented at each implementation.
pub trait Memory: Copy {
    fn u8(self, address: usize) -> Result<u8, ReadMemError>;

    fn u32(self, address: usize) -> Result<u32, ReadMemError>;

    fn u64(self, address: usize) -> Result<u64, ReadMemError>;

    /// Fills `buffer`.
    fn slice(self, buffer: &mut [u8], address: usize) -> Result<(), ReadMemError>;
}

/// Reads any address and fails if it is unreadable, for memory that may be gone or changing.
///
/// Relies on the preconditions documented at crate level: recovery is initialized, its handlers
/// are preserved and its signals are unblocked. The source must not overlap a live Rust
/// exclusive borrow.
#[derive(Clone, Copy)]
pub struct Recovering;

// SAFETY of the reads: the preconditions of `Recovering`. They are not checked here, because
// that would cost a syscall per read.
impl Memory for Recovering {
    #[inline(always)]
    fn u8(self, address: usize) -> Result<u8, ReadMemError> {
        // SAFETY: as above.
        unsafe { kindasafe::u8(address as u64) }
    }

    #[inline(always)]
    fn u32(self, address: usize) -> Result<u32, ReadMemError> {
        // SAFETY: as above.
        unsafe { kindasafe::u32(address as u64) }
    }

    #[inline(always)]
    fn u64(self, address: usize) -> Result<u64, ReadMemError> {
        // SAFETY: as above.
        unsafe { kindasafe::u64(address as u64) }
    }

    #[inline(always)]
    fn slice(self, buffer: &mut [u8], address: usize) -> Result<(), ReadMemError> {
        // SAFETY: as above.
        unsafe { kindasafe::slice(buffer, address as u64) }
    }
}

/// Plain loads that never fail, for the calling thread's own frames while it is attached.
#[derive(Clone, Copy)]
pub struct Direct(());

impl Direct {
    /// # Safety
    /// Everything read through this value and its copies must be initialized memory that nothing
    /// writes, frees or borrows exclusively during the read.
    #[inline(always)]
    pub unsafe fn new() -> Self {
        Self(())
    }
}

// SAFETY of the loads: whoever called `Direct::new` answers for the addresses.
impl Memory for Direct {
    #[inline(always)]
    fn u8(self, address: usize) -> Result<u8, ReadMemError> {
        // SAFETY: as above.
        Ok(unsafe { (address as *const u8).read() })
    }

    #[inline(always)]
    fn u32(self, address: usize) -> Result<u32, ReadMemError> {
        // SAFETY: as above.
        Ok(unsafe { (address as *const u32).read_unaligned() })
    }

    #[inline(always)]
    fn u64(self, address: usize) -> Result<u64, ReadMemError> {
        // SAFETY: as above.
        Ok(unsafe { (address as *const u64).read_unaligned() })
    }

    #[inline(always)]
    fn slice(self, buffer: &mut [u8], address: usize) -> Result<(), ReadMemError> {
        // SAFETY: as above. `buffer` is an exclusive borrow, so it does not overlap the source.
        unsafe {
            (address as *const u8).copy_to_nonoverlapping(buffer.as_mut_ptr(), buffer.len());
        }
        Ok(())
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;

    fn reads_unaligned_values(memory: impl Memory) {
        let source: [u8; 9] = [1, 2, 3, 4, 5, 6, 7, 8, 9];
        let address = source.as_ptr() as usize + 1;
        let mut copy = [0; 3];
        assert_eq!(memory.u8(address), Ok(2));
        assert_eq!(memory.u32(address), Ok(u32::from_ne_bytes([2, 3, 4, 5])));
        let expected = u64::from_ne_bytes([2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(memory.u64(address), Ok(expected));
        assert_eq!(memory.slice(&mut copy, address), Ok(()));
        assert_eq!(copy, [2, 3, 4]);
    }

    #[test]
    fn both_ways_read_the_same() {
        // SAFETY: tests preserve kindasafe's handlers and do not install other handlers.
        unsafe { kindasafe_init::init() }.unwrap();
        reads_unaligned_values(Recovering);
        // SAFETY: reads only an array that is alive.
        reads_unaligned_values(unsafe { Direct::new() });
    }
}
