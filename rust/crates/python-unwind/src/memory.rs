pub trait Memory {
    const CHECKED: bool;

    type Fault: core::fmt::Debug;

    /// # Safety
    ///
    /// The reader's preconditions hold for `addr`.
    unsafe fn u8(addr: usize) -> Result<u8, Self::Fault>;

    /// # Safety
    ///
    /// The reader's preconditions hold for `addr..addr + 4`.
    unsafe fn u32(addr: usize) -> Result<u32, Self::Fault>;

    /// # Safety
    ///
    /// The reader's preconditions hold for `addr..addr + 8`.
    unsafe fn u64(addr: usize) -> Result<u64, Self::Fault>;

    /// # Safety
    ///
    /// The reader's preconditions hold for `addr..addr + out.len()`, which does not overlap
    /// `out`.
    unsafe fn copy(out: &mut [u8], addr: usize) -> Result<(), Self::Fault>;
}

pub struct Kindasafe;

impl Memory for Kindasafe {
    const CHECKED: bool = true;
    type Fault = kindasafe::ReadMemError;

    #[inline(always)]
    unsafe fn u8(addr: usize) -> Result<u8, Self::Fault> {
        unsafe { kindasafe::u8(addr as u64) }
    }

    #[inline(always)]
    unsafe fn u32(addr: usize) -> Result<u32, Self::Fault> {
        unsafe { kindasafe::u32(addr as u64) }
    }

    #[inline(always)]
    unsafe fn u64(addr: usize) -> Result<u64, Self::Fault> {
        unsafe { kindasafe::u64(addr as u64) }
    }

    #[inline(always)]
    unsafe fn copy(out: &mut [u8], addr: usize) -> Result<(), Self::Fault> {
        unsafe { kindasafe::slice(out, addr as u64) }
    }
}

pub struct Direct;

impl Memory for Direct {
    const CHECKED: bool = false;
    type Fault = core::convert::Infallible;

    #[inline(always)]
    unsafe fn u8(addr: usize) -> Result<u8, Self::Fault> {
        Ok(unsafe { (addr as *const u8).read() })
    }

    #[inline(always)]
    unsafe fn u32(addr: usize) -> Result<u32, Self::Fault> {
        Ok(unsafe { (addr as *const u32).read_unaligned() })
    }

    #[inline(always)]
    unsafe fn u64(addr: usize) -> Result<u64, Self::Fault> {
        Ok(unsafe { (addr as *const u64).read_unaligned() })
    }

    #[inline(always)]
    unsafe fn copy(out: &mut [u8], addr: usize) -> Result<(), Self::Fault> {
        unsafe { core::ptr::copy_nonoverlapping(addr as *const u8, out.as_mut_ptr(), out.len()) };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reads_live_values<M: Memory>() {
        let word = 0x8123_4567_89ab_cdefu64;
        let int = 0xdead_beefu32;
        let bytes = [1u8, 2, 3, 4, 5, 6, 7, 8, 9];
        let mut out = [0u8; 9];
        unsafe {
            assert_eq!(M::u64(&raw const word as usize).unwrap(), word);
            assert_eq!(M::u32(&raw const int as usize).unwrap(), int);
            assert_eq!(M::u8(bytes.as_ptr() as usize + 2).unwrap(), 3);
            assert_eq!(
                M::u64(bytes.as_ptr() as usize + 1).unwrap(),
                u64::from_ne_bytes([2, 3, 4, 5, 6, 7, 8, 9])
            );
            assert_eq!(
                M::u32(bytes.as_ptr() as usize + 3).unwrap(),
                u32::from_ne_bytes([4, 5, 6, 7])
            );
            M::copy(&mut out, bytes.as_ptr() as usize).unwrap();
            M::copy(&mut [], 0).unwrap();
        }
        assert_eq!(out, bytes);
    }

    #[test]
    fn direct_reads_live_values() {
        reads_live_values::<Direct>();
    }

    #[cfg(not(miri))]
    #[test]
    fn kindasafe_reads_live_values_and_recovers_faults() {
        unsafe { kindasafe_init::init() }.unwrap();
        reads_live_values::<Kindasafe>();
        unsafe {
            assert!(Kindasafe::u64(0).is_err());
            assert!(Kindasafe::u32(0).is_err());
            assert!(Kindasafe::u8(0).is_err());
            assert!(Kindasafe::copy(&mut [0; 4], 0).is_err());
        }
    }
}
