//! How the walker and the resolver read CPython memory.
//!
//! Both take the reader as a type parameter, so each caller's read path is fixed at compile
//! time. [`Kindasafe`] recovers faults from unreadable addresses: the signal handler walks a
//! thread interrupted at an arbitrary point, and the resolver reads code objects that may be
//! gone by then. [`Direct`] uses plain loads, for a thread that walks its own frames with the
//! GIL held, and does not depend on kindasafe's fault handlers.

/// A reader of CPython memory. No read forms a Rust reference to the source.
pub trait Memory {
    /// Whether what is read can be stale, torn or reused. The walker and the resolver skip
    /// the checks that only defend against that when it is false.
    const CHECKED: bool;

    /// Why a read failed.
    type Fault: core::fmt::Debug;

    /// # Safety
    ///
    /// The reader's preconditions hold for `addr`.
    unsafe fn u8(addr: usize) -> Result<u8, Self::Fault>;

    /// Reads 4 bytes, unaligned.
    ///
    /// # Safety
    ///
    /// The reader's preconditions hold for `addr..addr + 4`.
    unsafe fn u32(addr: usize) -> Result<u32, Self::Fault>;

    /// Reads 8 bytes, unaligned.
    ///
    /// # Safety
    ///
    /// The reader's preconditions hold for `addr..addr + 8`.
    unsafe fn u64(addr: usize) -> Result<u64, Self::Fault>;

    /// Copies `out.len()` bytes from `addr`. An empty `out` reads nothing.
    ///
    /// # Safety
    ///
    /// The reader's preconditions hold for `addr..addr + out.len()`, which does not overlap
    /// `out`.
    unsafe fn copy(out: &mut [u8], addr: usize) -> Result<(), Self::Fault>;
}

/// Reads through kindasafe, which turns a fault into an error.
///
/// Recovery must be initialized, its `SIGSEGV`/`SIGBUS` handlers kept, and both signals
/// unblocked on the reading thread, as the crate documentation describes. The source must not
/// overlap a live Rust exclusive borrow. None of this is checked: a failed read can crash the
/// process if it does not hold. What is read can be stale or torn.
pub struct Kindasafe;

impl Memory for Kindasafe {
    const CHECKED: bool = true;
    type Fault = kindasafe::ReadMemError;

    #[inline(always)]
    unsafe fn u8(addr: usize) -> Result<u8, Self::Fault> {
        // SAFETY: the caller's contract.
        unsafe { kindasafe::u8(addr as u64) }
    }

    #[inline(always)]
    unsafe fn u32(addr: usize) -> Result<u32, Self::Fault> {
        // SAFETY: the caller's contract.
        unsafe { kindasafe::u32(addr as u64) }
    }

    #[inline(always)]
    unsafe fn u64(addr: usize) -> Result<u64, Self::Fault> {
        // SAFETY: the caller's contract.
        unsafe { kindasafe::u64(addr as u64) }
    }

    #[inline(always)]
    unsafe fn copy(out: &mut [u8], addr: usize) -> Result<(), Self::Fault> {
        // SAFETY: the caller's contract.
        unsafe { kindasafe::slice(out, addr as u64) }
    }
}

/// Plain loads. A read never fails.
///
/// For memory that is live and unchanged while it is read and while what was read is used:
/// the calling thread's own frame chain, with the GIL held, which also keeps the code objects
/// and their names and line tables alive. Strings may then be borrowed in place, and checks
/// against stale or torn memory are skipped. Reading anything else is undefined behaviour.
pub struct Direct;

impl Memory for Direct {
    const CHECKED: bool = false;
    type Fault = core::convert::Infallible;

    #[inline(always)]
    unsafe fn u8(addr: usize) -> Result<u8, Self::Fault> {
        // SAFETY: the caller's contract.
        Ok(unsafe { (addr as *const u8).read() })
    }

    #[inline(always)]
    unsafe fn u32(addr: usize) -> Result<u32, Self::Fault> {
        // SAFETY: the caller's contract.
        Ok(unsafe { (addr as *const u32).read_unaligned() })
    }

    #[inline(always)]
    unsafe fn u64(addr: usize) -> Result<u64, Self::Fault> {
        // SAFETY: the caller's contract.
        Ok(unsafe { (addr as *const u64).read_unaligned() })
    }

    #[inline(always)]
    unsafe fn copy(out: &mut [u8], addr: usize) -> Result<(), Self::Fault> {
        // SAFETY: the caller's contract.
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
        // SAFETY: live locals, not written while read.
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
        // SAFETY: tests preserve kindasafe's handlers and do not install other handlers.
        unsafe { kindasafe_init::init() }.unwrap();
        reads_live_values::<Kindasafe>();
        // SAFETY: recovery is initialized; the null page is unmapped.
        unsafe {
            assert!(Kindasafe::u64(0).is_err());
            assert!(Kindasafe::u32(0).is_err());
            assert!(Kindasafe::u8(0).is_err());
            assert!(Kindasafe::copy(&mut [0; 4], 0).is_err());
        }
    }
}
