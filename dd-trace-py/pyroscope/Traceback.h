#pragma once

/* Pyroscope: dd's _memalloc_tb.{h,cpp} (traceback_t), _memalloc_frame.h, the
 * profiling_helpers headers and Pyroscope.h (Pyroscope::Sample) are ported to
 * Rust (rust/src/memory/{traceback,frame,linetable}.rs), which owns the frame
 * walk and the sample. This header keeps the C++ that is not ported yet
 * unchanged: _memalloc_heap.cpp keeps dd's traceback_t in its map and pool,
 * and _memalloc.cpp checks max_nframe against TRACEBACK_MAX_NFRAME (defined,
 * with TRACEBACK_ARRAY_MAX_COUNT, by the Rust side in pyroscope_ffi.h). It goes
 * away once those files are ported. */

#include <Python.h>

#include <cstddef>
#include <cstdint>

#include "pyroscope_ffi.h"

/* dd's traceback_t, on top of a Rust Traceback that this object owns. All
 * calls need the GIL, as in dd. */
class traceback_t
{
  public:
    /* dd's `Pyroscope::Sample sample` member: the operations the heap tracker
     * uses, forwarded to the Rust sample. */
    class sample_t
    {
      public:
        void clear() { pyroscope_traceback_clear(tb_); }
        void export_sample() { pyroscope_traceback_export_sample(tb_); }
        void reset_alloc() { pyroscope_traceback_reset_alloc(tb_); }
        void push_heap(size_t size, size_t count) { pyroscope_traceback_push_heap(tb_, size, count); }

      private:
        friend class traceback_t;
        explicit sample_t(Traceback* tb)
          : tb_(tb)
        {
        }
        Traceback* const tb_;
    };

    sample_t sample;

    /* Constructor - also collects frames from the current Python frame chain. */
    traceback_t(size_t size, size_t weighted_size, uint16_t max_nframe, PyMemAllocatorDomain domain)
      : sample(pyroscope_traceback_new(size, weighted_size, max_nframe, domain))
    {
    }

    ~traceback_t() { pyroscope_traceback_free(sample.tb_); }

    /* Initialize/populate this traceback with allocation data and collect frames.
     * Assumes sample buffers are already clean (cleared when returned to pool). */
    void init_sample(size_t size, size_t weighted_size, uint16_t max_nframe, PyMemAllocatorDomain domain)
    {
        pyroscope_traceback_init_sample(sample.tb_, size, weighted_size, max_nframe, domain);
    }

    // Non-copyable, non-movable
    traceback_t(const traceback_t&) = delete;
    traceback_t& operator=(const traceback_t&) = delete;
    traceback_t(traceback_t&&) = delete;
    traceback_t& operator=(traceback_t&&) = delete;
};
