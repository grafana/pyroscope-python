//! The ways to read CPython's memory.

use kindasafe::ReadMemError;

/// Reads CPython's memory without forming a reference to it. Addresses may be unaligned.
pub trait Memory {
    /// # Safety
    /// See the implementation.
    unsafe fn u8(address: usize) -> Result<u8, ReadMemError>;

    /// # Safety
    /// See the implementation.
    unsafe fn u32(address: usize) -> Result<u32, ReadMemError>;

    /// # Safety
    /// See the implementation.
    unsafe fn u64(address: usize) -> Result<u64, ReadMemError>;

    /// Fills `buffer`, which must not overlap the source.
    ///
    /// # Safety
    /// See the implementation.
    unsafe fn slice(buffer: &mut [u8], address: usize) -> Result<(), ReadMemError>;
}

/// Reads any address and fails if it is unreadable, for memory that may be gone or changing.
///
/// # Safety
/// Recovery must be initialized and its signals unblocked, as documented at crate level. The
/// source must not overlap a live Rust exclusive borrow.
pub struct Recovering;

impl Memory for Recovering {
    #[inline(always)]
    unsafe fn u8(address: usize) -> Result<u8, ReadMemError> {
        unsafe { kindasafe::u8(address as u64) }
    }

    #[inline(always)]
    unsafe fn u32(address: usize) -> Result<u32, ReadMemError> {
        unsafe { kindasafe::u32(address as u64) }
    }

    #[inline(always)]
    unsafe fn u64(address: usize) -> Result<u64, ReadMemError> {
        unsafe { kindasafe::u64(address as u64) }
    }

    #[inline(always)]
    unsafe fn slice(buffer: &mut [u8], address: usize) -> Result<(), ReadMemError> {
        unsafe { kindasafe::slice(buffer, address as u64) }
    }
}

/// Plain loads that never fail, for the calling thread's own frames while it is attached.
///
/// # Safety
/// The source must be initialized memory that no other thread writes or frees.
pub struct Direct;

impl Memory for Direct {
    #[inline(always)]
    unsafe fn u8(address: usize) -> Result<u8, ReadMemError> {
        Ok(unsafe { (address as *const u8).read() })
    }

    #[inline(always)]
    unsafe fn u32(address: usize) -> Result<u32, ReadMemError> {
        Ok(unsafe { (address as *const u32).read_unaligned() })
    }

    #[inline(always)]
    unsafe fn u64(address: usize) -> Result<u64, ReadMemError> {
        Ok(unsafe { (address as *const u64).read_unaligned() })
    }

    #[inline(always)]
    unsafe fn slice(buffer: &mut [u8], address: usize) -> Result<(), ReadMemError> {
        unsafe {
            (address as *const u8).copy_to_nonoverlapping(buffer.as_mut_ptr(), buffer.len());
        }
        Ok(())
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;

    fn reads_unaligned_values<M: Memory>() {
        let source: [u8; 9] = [1, 2, 3, 4, 5, 6, 7, 8, 9];
        let address = source.as_ptr() as usize + 1;
        let mut copy = [0; 3];
        // SAFETY: the source is alive, and recovery is initialized.
        unsafe {
            assert_eq!(M::u8(address), Ok(2));
            assert_eq!(M::u32(address), Ok(u32::from_ne_bytes([2, 3, 4, 5])));
            let expected = u64::from_ne_bytes([2, 3, 4, 5, 6, 7, 8, 9]);
            assert_eq!(M::u64(address), Ok(expected));
            assert_eq!(M::slice(&mut copy, address), Ok(()));
        }
        assert_eq!(copy, [2, 3, 4]);
    }

    #[test]
    fn both_ways_read_the_same() {
        // SAFETY: tests preserve kindasafe's handlers and do not install other handlers.
        unsafe { kindasafe_init::init() }.unwrap();
        reads_unaligned_values::<Recovering>();
        reads_unaligned_values::<Direct>();
    }
}
