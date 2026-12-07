//! Heap tracking: allocation sampling and the live-allocation table. Port of
//! `_memalloc_heap.cpp`.
//!
//! How heap profiler sampling works:
//!
//! This is mostly derived from
//! <https://github.com/google/tcmalloc/blob/master/docs/sampling.md#detailed-treatment-of-weighting-weighting>
//!
//! We want to explain memory used by the program. We can't track every allocation with
//! reasonable overhead, so we sample. We'd like the heap to represent what's taking up the most
//! memory. We'd like to see large live allocations, or when many small allocations in some part
//! of the code add up to a lot of memory usage. So, we choose to sample based on bytes
//! allocated. We basically want every byte allocated to have the same probability of being
//! represented in the profile. Assume we want an average of one byte out of every R allocated
//! sampled. Call R the "sampling interval". In a simplified world where every allocation is 1
//! byte, we can just do a 1/R coin toss for every allocation. This can be simplified by
//! observing that the interval between samples done this way follows a geometric distribution
//! with average R. We can draw from a geometric distribution to pick the next sample point. For
//! computational simplicity, we use an exponential distribution, which is essentially the limit
//! of the geometric distribution if we were to divide each byte into smaller and smaller
//! sub-bytes. We set a target for sampling, T, drawn from the exponential distribution with
//! average R. We count the number of bytes allocated, C. For each allocation, we increment C by
//! the size of the allocation, and when C >= T, we take a sample, reset C to 0, and re-draw T.
//!
//! If we reported just the sampled allocation's sizes, we would significantly misrepresent the
//! actual heap size. We're probably going to hit some small allocations with our sampling, and
//! reporting their actual size would under-represent the size of the heap. Each sampled
//! allocation represents roughly R bytes of actual allocated memory. We want to weight our
//! samples accordingly, and account for the fact that large allocations are more likely to be
//! sampled than small allocations.
//!
//! The math for weighting is described in more detail in the tcmalloc docs. Basically, any
//! sampled allocation should get an average weight of R, our sampling interval. However, this
//! would under-weight allocations larger than R bytes, our sampling interval. When we pick the
//! next sampling point, it's probably going to be in the middle of an allocation. Bytes of the
//! sampled allocation past that point are going to be skipped by our sampling method, since we
//! re-draw the target _after_ the allocation. We can correct for this by looking at how big the
//! allocation was, and how much it would drive the counter C past the target T. The formula
//! W = R + (C - T) expresses this, where C is the counter including the sampled allocation. If
//! the allocation was large, we are likely to have significantly exceeded T, so the weight will
//! be larger. Conversely, if the allocation was small, C - T will likely be small, so the
//! allocation gets less weight, and as we get closer to our hypothetical 1-byte allocations
//! we'll get closer to a weight of R for each allocation. The current code simplifies this a
//! bit. We can also express the weight as C + (R - T), and note that on average T should equal
//! R, and just drop the (R - T) term and use C as the weight. We might want to use the full
//! formula if more testing shows us to be too inaccurate.
//!
//! All state is protected by the GIL: every entry point must be called with it held, from the
//! allocator hooks or from the profiler's start, stop, export and fork paths.

use crate::Sink;
use crate::reentrant::ReentrantGuard;
use crate::rng::MinstdRand;
use crate::traceback::{StackReader, TRACEBACK_ARRAY_MAX_COUNT, Traceback};
use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use hashbrown::HashMap;

/// The maximum heap sample size: the maximum value of the 32-bit sampling-interval draws.
pub const MAX_HEAP_SAMPLE_SIZE: u64 = u32::MAX as u64;

/// Traceback pool capacity. Reduces allocation overhead.
const POOL_CAPACITY: usize = 128;
/// Initial capacity of the allocations map, to avoid rehashing during ramp-up.
const INITIAL_ALLOC_MAP_CAPACITY: usize = 512;

/// The PRNG seed for a sampling interval: the interval itself, or 2^32 / phi for 0.
pub(crate) fn seed(sample_size: u32) -> u32 {
    if sample_size != 0 {
        sample_size
    } else {
        0x9e3779b9
    }
}

pub(crate) struct HeapTracker {
    /// Heap profiler sampling interval R.
    sample_size: u32,
    rng: MinstdRand,
    /// Next heap sample target, in bytes allocated.
    current_sample_size: u64,
    /// Tracked allocations, by address.
    allocs: HashMap<usize, Box<Traceback>>,
    /// Bytes allocated since the last sample was collected.
    allocated_memory: u64,
    /// Samples silently dropped because `allocs` hit [`TRACEBACK_ARRAY_MAX_COUNT`]. Upstream
    /// reports it through its profile statistics, which Pyroscope profiles do not carry.
    cap_drops: usize,
    /// Recycled tracebacks, moved to and from `allocs` as boxes like upstream's `unique_ptr`s.
    #[allow(clippy::vec_box, reason = "boxes move between `allocs` and the pool")]
    pool: Vec<Box<Traceback>>,
    /// Taken while a sampled allocation collects its stack outside the tracker borrow.
    reader: Option<Box<StackReader>>,
    sink: &'static dyn Sink,
}

impl HeapTracker {
    /// Makes no Python API calls.
    fn new(sample_size: u32, sink: &'static dyn Sink) -> Self {
        let mut rng = MinstdRand::new(seed(sample_size));
        let current_sample_size = next_sample_size(&mut rng, sample_size);
        let mut allocs = HashMap::new();
        allocs.reserve(INITIAL_ALLOC_MAP_CAPACITY);
        Self {
            sample_size,
            rng,
            current_sample_size,
            allocs,
            allocated_memory: 0,
            cap_drops: 0,
            pool: Vec::with_capacity(POOL_CAPACITY),
            reader: Some(Box::new(StackReader::new())),
            sink,
        }
    }

    /// Removes the allocation at `ptr`, if tracked, recycling its traceback.
    fn untrack(&mut self, ptr: usize) {
        if let Some(traceback) = self.allocs.remove(&ptr) {
            self.pool_put(traceback);
        }
    }

    /// Counts `size` allocated bytes and decides whether to sample this allocation. Returns
    /// the bytes allocated since the last sample, including this one, if it should.
    #[inline(always)]
    fn should_sample(&mut self, size: usize) -> Option<u64> {
        self.allocated_memory = self.allocated_memory.wrapping_add(size as u64);
        if self.allocated_memory < self.current_sample_size {
            return None;
        }
        self.sample_unless_full()
    }

    /// The rest of [`Self::should_sample`], once the sampling target is reached.
    #[cold]
    #[inline(never)]
    fn sample_unless_full(&mut self) -> Option<u64> {
        // This cap bounds memory use but creates blind spots: once `allocs` is full, new
        // allocations are not sampled. `cap_drops` counts how often this happens.
        if self.allocs.len() >= TRACEBACK_ARRAY_MAX_COUNT {
            self.cap_drops += 1;
            self.reset_sampling_state();
            return None;
        }
        Some(self.allocated_memory)
    }

    /// Tracks an allocation that was sampled.
    fn add_sample(&mut self, ptr: usize, traceback: Box<Traceback>) {
        // This should always be a new insertion. If not, we failed to untrack a previous
        // allocation at the same address; replace it like upstream's insert_or_assign.
        // That happens when an extension frees hooked memory through an unhooked domain.
        let previous = self.allocs.insert(ptr, traceback);
        if let Some(previous) = previous {
            self.pool_put(previous);
        }
        // Get ready for the next sample.
        self.reset_sampling_state();
    }

    fn export_heap(&mut self) {
        let sink = self.sink;
        for traceback in self.allocs.values_mut() {
            traceback.sample.export_sample(sink);
        }
    }

    /// Out of line: only frees of sampled allocations get here, and inlining it would give every
    /// free hook its stack frame.
    #[cold]
    #[inline(never)]
    fn pool_put(&mut self, mut traceback: Box<Traceback>) {
        if self.pool.len() < POOL_CAPACITY {
            traceback.sample.clear();
            self.pool.push(traceback);
        }
        // A full pool drops the traceback.
    }

    fn reset_sampling_state(&mut self) {
        self.allocated_memory = 0;
        self.current_sample_size = next_sample_size(&mut self.rng, self.sample_size);
    }

    /// Resets the state after fork, in the child, before any Python code runs. Otherwise the
    /// profiler could run with inconsistent state inherited from the parent and crash
    /// (upstream incident-48649).
    fn postfork_child(&mut self) {
        self.pool.clear();
        self.allocs.clear();
        self.cap_drops = 0;
        self.reset_sampling_state();
    }
}

/// Draws a sampling target from an exponential distribution with mean `sample_size + 1`.
fn next_sample_size(rng: &mut MinstdRand, sample_size: u32) -> u64 {
    // Widen before adding 1 so sample_size == u32::MAX cannot make the rate infinite.
    let draw = rng.exponential(1.0 / (f64::from(sample_size) + 1.0));
    // The exponential distribution has unbounded support; clamp to the 32-bit range.
    if draw >= f64::from(u32::MAX) {
        u64::from(u32::MAX)
    } else {
        u64::from(draw as u32)
    }
}

/// The tracker of the running profiler, or null.
static INSTANCE: AtomicPtr<HeapTracker> = AtomicPtr::new(core::ptr::null_mut());
/// Set while a `&mut HeapTracker` exists. The main GIL serializes the threads that reach the
/// tracker (see the crate docs); this catches a same-thread reentrant access, which would
/// otherwise alias the exclusive borrow.
static BORROWED: AtomicBool = AtomicBool::new(false);

/// Runs `f` on the tracker, or returns `None` when there is none or it is already borrowed.
/// The GIL must be held; `f` must not call back into this module.
#[inline(always)]
fn with_instance<R>(f: impl FnOnce(&mut HeapTracker) -> R) -> Option<R> {
    let tracker = INSTANCE.load(Ordering::Acquire);
    if tracker.is_null() {
        return None;
    }
    if BORROWED.load(Ordering::Relaxed) {
        #[cfg(feature = "assert-on-reentry")]
        if true {
            crate::reentrant::abort_reentry("heap tracker -> heap tracker");
        }
        return None;
    }
    BORROWED.store(true, Ordering::Relaxed);
    // SAFETY: the GIL serializes all access and BORROWED excludes a nested borrow on this
    // thread. The tracker is freed only by `tracker_deinit`, also under the GIL and never from
    // inside `f`.
    let result = f(unsafe { &mut *tracker });
    BORROWED.store(false, Ordering::Relaxed);
    Some(result)
}

/// Creates the tracker. Fails if one exists. Makes no Python API calls.
pub(crate) fn tracker_init(sample_size: u32, sink: &'static dyn Sink) -> bool {
    if !INSTANCE.load(Ordering::Acquire).is_null() {
        return false;
    }
    let tracker = Box::into_raw(Box::new(HeapTracker::new(sample_size, sink)));
    INSTANCE.store(tracker, Ordering::Release);
    true
}

/// Destroys the tracker, if any. Makes no Python API calls.
pub(crate) fn tracker_deinit() {
    // Unpublish first, so nothing can observe a tracker being destroyed.
    let tracker = INSTANCE.swap(core::ptr::null_mut(), Ordering::AcqRel);
    if !tracker.is_null() {
        debug_assert!(!BORROWED.load(Ordering::Relaxed));
        // SAFETY: created by Box::into_raw in tracker_init and unpublished above; under the GIL
        // no borrow from `with_instance` is live.
        drop(unsafe { Box::from_raw(tracker) });
    }
}

/// Stops tracking the allocation at `ptr`. Makes no Python API calls.
#[inline]
pub(crate) fn untrack_no_cpython(ptr: *mut core::ffi::c_void) {
    with_instance(|tracker| tracker.untrack(ptr as usize));
}

/// Exports every live heap sample to the sink. Makes no Python API calls.
pub(crate) fn export_heap_no_cpython() {
    with_instance(HeapTracker::export_heap);
}

pub(crate) fn postfork_child() {
    with_instance(HeapTracker::postfork_child);
}

/// Disables the garbage collector while held, restoring it if it was enabled.
///
/// Before 3.12, collecting tracebacks inside the allocator hook could trigger garbage collection
/// (upstream PR #14550, a realloc + GC use-after-free): the collection runs arbitrary code,
/// can release the GIL, and can visit a data structure whose reallocation already happened but
/// whose pointer our wrapper has not returned yet. 3.12 only schedules GC from allocations.
#[cfg(not(Py_3_12))]
struct GcDisableGuard {
    was_enabled: bool,
}

#[cfg(not(Py_3_12))]
impl GcDisableGuard {
    fn new() -> Self {
        // PyGC_Disable reads the thread state's interpreter: skip it for a hook without one,
        // which breaks the caller contract but gets the "<no thread state>" frame.
        // SAFETY: reads the calling thread's current thread state, or null.
        if unsafe { pyo3_ffi::compat::PyThreadState_GetUnchecked() }.is_null() {
            return Self { was_enabled: false };
        }
        // SAFETY: the GIL is held. PyGC_Disable only toggles a flag.
        Self {
            was_enabled: unsafe { pyo3_ffi::PyGC_Disable() } != 0,
        }
    }
}

#[cfg(not(Py_3_12))]
impl Drop for GcDisableGuard {
    fn drop(&mut self) {
        if self.was_enabled {
            // SAFETY: the GIL is held.
            unsafe { pyo3_ffi::PyGC_Enable() };
        }
    }
}

/// Tracks an allocation in the heap profiler.
///
/// # Safety
/// Must be called from an allocator hook with the GIL held, after the underlying allocator
/// returned `ptr`.
#[inline(always)]
pub(crate) unsafe fn track_invokes_cpython(
    max_nframe: u16,
    ptr: *mut core::ffi::c_void,
    size: usize,
) {
    let Some(Some(allocated_memory)) = with_instance(|tracker| tracker.should_sample(size)) else {
        return;
    };
    // SAFETY: the caller's contract.
    unsafe { track_sampled(max_nframe, ptr, size, allocated_memory) };
}

/// The rest of [`track_invokes_cpython`] for a sampled allocation, out of the hooks' fast path.
///
/// # Safety
/// As for [`track_invokes_cpython`].
#[cold]
#[inline(never)]
unsafe fn track_sampled(
    max_nframe: u16,
    ptr: *mut core::ffi::c_void,
    size: usize,
    allocated_memory: u64,
) {
    // Skip tracking if we're already inside the malloc hook on this thread: reentrant tracking
    // would corrupt the heap tracker's data structures.
    let Some(_reentrant) = ReentrantGuard::acquire() else {
        return;
    };

    #[cfg(not(Py_3_12))]
    let _gc = GcDisableGuard::new();

    // The weight of the allocation is described above, but briefly: it's the count of bytes
    // allocated since the last sample, including this one, which will tend to be larger for
    // large allocations and smaller for small allocations, and close to the average sampling
    // interval so that the sum of sampled live allocations stays close to the actual heap size.
    let Some((pooled, reader, sink, sample_size)) = with_instance(|tracker| {
        (
            tracker.pool.pop(),
            tracker.reader.take(),
            tracker.sink,
            tracker.sample_size,
        )
    }) else {
        return;
    };
    // The reentrancy guard keeps the reader from being taken twice.
    let Some(mut reader) = reader else {
        return;
    };
    let weighted_size = allocated_memory as usize;
    // Collect the stack outside the tracker borrow: it interns strings through the sink.
    let mut traceback = match pooled {
        Some(mut traceback) => {
            // SAFETY: the caller's contract.
            unsafe { traceback.init_sample(size, weighted_size, max_nframe, &mut reader, sink) };
            traceback
        }
        // SAFETY: the caller's contract.
        None => unsafe { Traceback::new(size, weighted_size, max_nframe, &mut reader, sink) },
    };

    // Export the allocation sample right away instead of holding it.
    traceback.sample.export_sample(sink);
    // Keep only heap data for tracking.
    traceback.sample.reset_alloc();
    // Use the weighted size so the heap profile accounts for sampling, matching the tcmalloc /
    // Go pprof approach: each sampled live allocation represents ~R bytes of heap, not just its
    // own raw size.
    //
    // For heap-live-samples, use the Horvitz-Thompson estimator: w = 1 / (1 - exp(-S/R)), where
    // S is the allocation size and R the sampling interval. This is the inverse of the
    // probability that a contiguous region of S bytes contains at least one Poisson sample
    // point: each sampled allocation of size S represents w real allocations of that size.
    let s = size.max(1) as f64;
    let r = f64::from(sample_size);
    let p = 1.0 - (-s / r).exp();
    let heap_count = (1.0 / p) as i64;
    traceback
        .sample
        .push_heap(weighted_size, heap_count as usize);

    // If the tracker is gone, the traceback is dropped.
    with_instance(|tracker| {
        tracker.reader = Some(reader);
        tracker.add_sample(ptr as usize, traceback);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_sampling_targets_to_32_bits() {
        let mut rng = MinstdRand::new(seed(u32::MAX));
        for _ in 0..1000 {
            assert!(next_sample_size(&mut rng, u32::MAX) <= u64::from(u32::MAX));
        }
    }

    #[test]
    fn sampling_targets_average_the_interval() {
        for interval in [1024u32, 512 * 1024] {
            let mut rng = MinstdRand::new(seed(interval));
            let n = if cfg!(miri) { 20_000 } else { 200_000 };
            let sum: u64 = (0..n).map(|_| next_sample_size(&mut rng, interval)).sum();
            let mean = sum as f64 / f64::from(n);
            // Mean interval + 1, minus ~0.5 from truncating each draw to an integer. The
            // standard error of the mean is interval / sqrt(n): under 0.25% for 200k draws.
            let expected = f64::from(interval) + 0.5;
            let tolerance = if cfg!(miri) { 0.03 } else { 0.01 };
            assert!(
                (mean - expected).abs() / expected < tolerance,
                "interval {interval}: mean {mean}"
            );
        }
    }
}
