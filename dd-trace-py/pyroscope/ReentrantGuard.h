#pragma once

/* Pyroscope: dd's _memalloc_reentrant.{h,cpp} are ported to Rust
 * (rust/src/memory/reentrant.rs), which owns the thread-local
 * _MEMALLOC_ON_THREAD flag. This header keeps the C++ that is not ported yet
 * unchanged: _memalloc_heap.cpp takes dd's memalloc_reentrant_guard_t, and
 * _memalloc.cpp's free hooks check the flag in assert builds. It goes away
 * once those files are ported. */

#include <Python.h> // before pyroscope_ffi.h, which uses PyMemAllocatorDomain

#include <cstdlib>
#include <unistd.h>

#include "pyroscope_ffi.h"

#ifdef MEMALLOC_ASSERT_ON_REENTRY
/* The malloc -> malloc abort is in the Rust guard; this one is still used by
 * the C++ free hooks. */
static inline void
_memalloc_abort_free_reentry(void)
{
    static constexpr char msg[] = "[memalloc] FATAL: reentrant allocator hook detected: malloc -> free\n";
    (void)!write(STDERR_FILENO, msg, sizeof(msg) - 1);
    std::abort();
}
#endif // MEMALLOC_ASSERT_ON_REENTRY

/* dd's RAII guard for reentrancy protection, on top of the Rust guard. The
 * constructor acquires the calling thread's flag unless it is already set (a
 * reentrant call; assert builds abort there), the destructor releases it only
 * if this object acquired it. Callers check acquired() / operator bool() to
 * skip heap tracking. */
class memalloc_reentrant_guard_t
{
  public:
    memalloc_reentrant_guard_t()
      : acquired_(pyroscope_memalloc_reentrant_acquire())
    {
    }

    ~memalloc_reentrant_guard_t()
    {
        if (acquired_) {
            pyroscope_memalloc_reentrant_release();
        }
    }

    // Non-copyable, non-movable
    memalloc_reentrant_guard_t(const memalloc_reentrant_guard_t&) = delete;
    memalloc_reentrant_guard_t& operator=(const memalloc_reentrant_guard_t&) = delete;
    memalloc_reentrant_guard_t(memalloc_reentrant_guard_t&&) = delete;
    memalloc_reentrant_guard_t& operator=(memalloc_reentrant_guard_t&&) = delete;

    /* Check if the guard was successfully acquired */
    bool acquired() const { return acquired_; }

    /* Implicit conversion to bool for easy checking */
    operator bool() const { return acquired_; }

  private:
    const bool acquired_;
};
