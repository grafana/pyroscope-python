#pragma once

/* Pyroscope: dd's _memalloc_reentrant.{h,cpp} are ported to Rust
 * (rust/src/memory/reentrant.rs), which owns the thread-local
 * _MEMALLOC_ON_THREAD flag and dd's memalloc_reentrant_guard_t. This header
 * keeps the C++ that is not ported yet unchanged: _memalloc.cpp's free hooks
 * check the flag in assert builds. It goes away once that file is ported. */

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
