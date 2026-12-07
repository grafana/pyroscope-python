//! How the walker and the resolver read CPython memory.
//!
//! Both take the reader as a static type parameter, so each caller picks its read path at
//! compile time and pays nothing for the other:
//!
//! - [`Kindasafe`] recovers faults from unreadable addresses. The signal sampler needs it: it
//!   walks a thread interrupted at an arbitrary point and resolves code addresses later, when
//!   the objects may be gone.
//! - [`Direct`] loads memory with plain reads. It is for a thread that reads its own frame
//!   chain with the GIL held, such as the memory profiler's allocator hooks: the chain is
//!   consistent, its frames keep their code objects alive, and nothing else mutates them.
//!
//! Neither forms a Rust reference to the source, and callers treat the bytes as untrusted.

/// A read that failed. Only [`Kindasafe`] reports one; [`Direct`] has no way to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fault;

/// A reader of CPython memory.
pub trait Memory {
    /// Reads a byte.
    ///
    /// # Safety
    ///
    /// The implementation's preconditions hold for `addr`.
    unsafe fn u8(addr: usize) -> Result<u8, Fault>;

    /// Reads a 32-bit integer.
    ///
    /// # Safety
    ///
    /// The implementation's preconditions hold for `addr..addr + 4`.
    unsafe fn u32(addr: usize) -> Result<u32, Fault>;

    /// Reads a pointer-sized word.
    ///
    /// # Safety
    ///
    /// The implementation's preconditions hold for `addr..addr + 8`.
    unsafe fn usize(addr: usize) -> Result<usize, Fault>;

    /// Copies `out.len()` bytes from `addr` into `out`. An empty `out` reads nothing.
    ///
    /// # Safety
    ///
    /// The implementation's preconditions hold for `addr..addr + out.len()`, and that range
    /// does not overlap `out`.
    unsafe fn copy(out: &mut [u8], addr: usize) -> Result<(), Fault>;
}

/// Reads through kindasafe, which turns a fault on the source into [`Fault`].
///
/// Recovery must be initialized, its `SIGSEGV`/`SIGBUS` handlers preserved, and both signals
/// unblocked on the reading thread, as the crate documentation describes. The source must not
/// overlap a live Rust exclusive borrow. These are not checked: if they do not hold, a failed
/// read can crash the process.
pub struct Kindasafe;

impl Memory for Kindasafe {
    #[inline(always)]
    unsafe fn u8(addr: usize) -> Result<u8, Fault> {
        // SAFETY: the caller's contract.
        unsafe { kindasafe::u8(addr as u64) }.map_err(|_| Fault)
    }

    #[inline(always)]
    unsafe fn u32(addr: usize) -> Result<u32, Fault> {
        // SAFETY: the caller's contract.
        unsafe { kindasafe::u32(addr as u64) }.map_err(|_| Fault)
    }

    #[inline(always)]
    unsafe fn usize(addr: usize) -> Result<usize, Fault> {
        // SAFETY: the caller's contract.
        unsafe { kindasafe::u64(addr as u64) }
            .map(|word| word as usize)
            .map_err(|_| Fault)
    }

    #[inline(always)]
    unsafe fn copy(out: &mut [u8], addr: usize) -> Result<(), Fault> {
        // SAFETY: the caller's contract.
        unsafe { kindasafe::slice(out, addr as u64) }.map_err(|_| Fault)
    }
}

/// Reads with plain, unaligned loads. Never fails.
///
/// The source must be readable and must not be written concurrently: in practice, memory of
/// the calling thread's own frame chain and the objects it keeps alive, read with the GIL
/// held. If that does not hold, a read is undefined behavior and can crash the process.
pub struct Direct;

impl Memory for Direct {
    #[inline(always)]
    unsafe fn u8(addr: usize) -> Result<u8, Fault> {
        // SAFETY: the caller's contract.
        Ok(unsafe { (addr as *const u8).read() })
    }

    #[inline(always)]
    unsafe fn u32(addr: usize) -> Result<u32, Fault> {
        // SAFETY: the caller's contract.
        Ok(unsafe { (addr as *const u32).read_unaligned() })
    }

    #[inline(always)]
    unsafe fn usize(addr: usize) -> Result<usize, Fault> {
        // SAFETY: the caller's contract.
        Ok(unsafe { (addr as *const usize).read_unaligned() })
    }

    #[inline(always)]
    unsafe fn copy(out: &mut [u8], addr: usize) -> Result<(), Fault> {
        if !out.is_empty() {
            // SAFETY: the caller's contract; `out` is exclusively borrowed and does not overlap.
            unsafe {
                core::ptr::copy_nonoverlapping(addr as *const u8, out.as_mut_ptr(), out.len())
            };
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reads_live_values<M: Memory>() {
        let word = 0x8123_4567_89ab_cdefusize;
        let int = 0xdead_beefu32;
        let bytes = [1u8, 2, 3, 4, 5];
        let mut out = [0u8; 5];
        // SAFETY: live locals, readable and not written while read.
        unsafe {
            assert_eq!(M::usize(&raw const word as usize), Ok(word));
            assert_eq!(M::u32(&raw const int as usize), Ok(int));
            assert_eq!(M::u8(bytes.as_ptr() as usize + 2), Ok(3));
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
            assert_eq!(Kindasafe::usize(0), Err(Fault));
            assert_eq!(Kindasafe::u8(0), Err(Fault));
            assert_eq!(Kindasafe::copy(&mut [0; 4], 0), Err(Fault));
        }
    }
}
