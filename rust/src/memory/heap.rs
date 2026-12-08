//! The heap tracker: which allocations to sample, and the live samples.
//!
//! Port of dd's `_memalloc_heap.{h,cpp}`. The allocator hooks
//! ([`super::alloc`]) and the profiler's start, stop, dump and fork handler
//! call the `memalloc_heap_*` functions at the end of this file, which keep
//! dd's names.
//!
//! # How heap profiler sampling works
//!
//! This is mostly derived from
//! <https://github.com/google/tcmalloc/blob/master/docs/sampling.md#detailed-treatment-of-weighting-weighting>
//!
//! We want to explain memory used by the program. We can't track every
//! allocation with reasonable overhead, so we sample. We'd like the heap to
//! represent what's taking up the most memory. We'd like to see large live
//! allocations, or when many small allocations in some part of the code add up
//! to a lot of memory usage. So, we choose to sample based on bytes allocated.
//! We basically want every byte allocated to have the same probability of
//! being represented in the profile. Assume we want an average of one byte out
//! of every R allocated sampled. Call R the "sampling interval". In a
//! simplified world where every allocation is 1 byte, we can just do a 1/R
//! coin toss for every allocation. This can be simplified by observing that
//! the interval between samples done this way follows a geometric
//! distribution with average R. We can draw from a geometric distribution to
//! pick the next sample point. For computational simplicity, we use an
//! exponential distribution, which is essentially the limit of the geometric
//! distribution if we were to divide each byte into smaller and smaller
//! sub-bytes. We set a target for sampling, T, drawn from the exponential
//! distribution with average R. We count the number of bytes allocated, C. For
//! each allocation, we increment C by the size of the allocation, and when C >=
//! T, we take a sample, reset C to 0, and re-draw T.
//!
//! If we reported just the sampled allocation's sizes, we would significantly
//! misrepresent the actual heap size. We're probably going to hit some small
//! allocations with our sampling, and reporting their actual size would
//! under-represent the size of the heap. Each sampled allocation represents
//! roughly R bytes of actual allocated memory. We want to weight our samples
//! accordingly, and account for the fact that large allocations are more
//! likely to be sampled than small allocations.
//!
//! The math for weighting is described in more detail in the tcmalloc docs.
//! Basically, any sampled allocation should get an average weight of R, our
//! sampling interval. However, this would under-weight allocations larger than
//! R bytes, our sampling interval. When we pick the next sampling point, it's
//! probably going to be in the middle of an allocation. Bytes of the sampled
//! allocation past that point are going to be skipped by our sampling method,
//! since we re-draw the target _after_ the allocation. We can correct for this
//! by looking at how big the allocation was, and how much it would drive the
//! counter C past the target T. The formula W = R + (C - T) expresses this,
//! where C is the counter including the sampled allocation. If the allocation
//! was large, we are likely to have significantly exceeded T, so the weight
//! will be larger. Conversely, if the allocation was small, C - T will likely
//! be small, so the allocation gets less weight, and as we get closer to our
//! hypothetical 1-byte allocations we'll get closer to a weight of R for each
//! allocation. The current code simplifies this a bit. We can also express the
//! weight as C + (R - T), and note that on average T should equal R, and just
//! drop the (R - T) term and use C as the weight. We might want to use the
//! full formula if more testing shows us to be too inaccurate.
//!
//! # State and critical sections
//!
//! dd's `heap_tracker_t::instance` is [`HEAP_TRACKER`], a [`GilCell`]: the
//! GIL protects it, as in dd, and there is no lock on the hot path. (The
//! profiled GIL: the allocator hooks only call in here on threads that hold
//! the GIL of the interpreter that started the profiler, see the module docs
//! of [`super::alloc`].) dd names
//! every function after whether it may call into CPython: `_no_cpython`
//! functions must not (no Python API that can run Python code or the garbage
//! collector, no allocation or free with the Python allocator, no GIL
//! release), `_invokes_cpython` functions may. Here the `_no_cpython` work runs
//! inside [`GilCell::with`] critical sections, and nothing that may call into
//! CPython runs while a reference into the tracker exists:
//! [`memalloc_heap_track_invokes_cpython`] (with its sampled path,
//! [`memalloc_heap_track_sampled_invokes_cpython`]) takes the tracker in three
//! short sections and collects the traceback (and on 3.11 disables the GC)
//! between them, looking the instance up again afterwards, where dd re-checks
//! `instance`. Traceback collection reads frames directly and exporting only
//! takes the Rust string table and profile builder locks; Rust allocates with
//! libc `malloc`, which does not call the hooks.
//!
//! # Stale entries
//!
//! Pyroscope: the allocator hooks of a thread that does not hold the profiled
//! GIL (from Python 3.12, one of a subinterpreter with its own GIL; or a
//! thread without a thread state) neither track nor untrack. A tracked block
//! that such a thread frees therefore stays in the map: it is counted as live
//! until its address is sampled again, which replaces the entry, or the
//! profiler stops. With CPython's default allocator such a free is itself
//! wrong for small blocks (each interpreter with its own GIL has its own
//! obmalloc state, from 3.12), and CPython frees objects in the interpreter
//! that owns them; so this takes large blocks (which pymalloc serves from the
//! raw allocator) or `PYTHONMALLOC=malloc`, and code that passes blocks
//! between interpreters. dd asserts in debug builds that a sampled address is
//! not tracked yet; that assertion accepts a replaced entry once a hook let
//! such a free through (`note_untracked_free`).

use std::ffi::c_void;
#[cfg(debug_assertions)]
use std::sync::atomic::{AtomicBool, Ordering};

use hashbrown::HashMap;
use pyo3::Python;
use pyo3::ffi::{PyMemAllocatorDomain, PyThreadState};

use super::gil_cell::GilCell;
use super::random::{ExponentialDistribution, MinstdRand};
use super::reentrant::ReentrantGuard;
use super::traceback::{TRACEBACK_ARRAY_MAX_COUNT, Traceback};

/// The maximum heap sample size (dd: `UINT32_MAX`). dd's comment says it is
/// the maximum value a `heap_tracker_t.allocated_memory` can store; that
/// counter is 64 bits wide now, the bound is the 32-bit sampling target.
pub(crate) const MAX_HEAP_SAMPLE_SIZE: u32 = u32::MAX;

/// dd's seed for a sample size of 0: 2^32 / phi (golden ratio).
const ZERO_SAMPLE_SIZE_SEED: u32 = 0x9e3779b9;

/// Traceback pool capacity. Access is always under the GIL.
const POOL_CAPACITY: usize = 128;

/// Initial capacity of the allocations map (dd: `INITAL_ALLOC_MAP_CAPACITY`).
const INITIAL_ALLOC_MAP_CAPACITY: usize = 512;

/// dd's `heap_tracker_t`.
pub(crate) struct HeapTracker {
    /// Heap profiler sampling interval.
    sample_size: u64,
    /// PRNG engine used by `next_sample_size_no_cpython`. `MinstdRand` keeps
    /// all its state in the object (no global locks), so it is fork-safe
    /// (unlike `rand`).
    rng: MinstdRand,
    /// Next heap sample target, in bytes allocated.
    current_sample_size: u64,
    /// Tracked allocations, by address. dd keeps a `unique_ptr<traceback_t>`
    /// per entry; the boxes keep the map's slots small, as there.
    allocs_m: HashMap<usize, Box<Traceback>>,
    /// Bytes allocated since the last sample was collected.
    allocated_memory: u64,
    /// Traceback pool: reduces allocation overhead. Boxed like the map's
    /// values (dd: `unique_ptr`), so a traceback moves between the two
    /// without being copied or reallocated.
    #[allow(clippy::vec_box, reason = "the boxes move to and from allocs_m")]
    pool: Vec<Box<Traceback>>,
}

impl HeapTracker {
    /// dd's constructor. Makes no C Python API calls.
    pub(crate) fn new(sample_size_val: u32) -> Self {
        // The engine is initialised first (dd declares it before
        // current_sample_size for that), so the first target can be drawn
        // from it.
        let mut rng = MinstdRand::new(
            if sample_size_val != 0 {
                sample_size_val
            } else {
                ZERO_SAMPLE_SIZE_SEED
            }
            .into(),
        );
        let current_sample_size = next_sample_size_no_cpython(&mut rng, sample_size_val).into();
        Self {
            sample_size: sample_size_val.into(),
            rng,
            current_sample_size,
            // Pre-allocate map capacity to avoid rehashing during ramp-up.
            allocs_m: HashMap::with_capacity(INITIAL_ALLOC_MAP_CAPACITY),
            allocated_memory: 0,
            // Pre-allocate pool capacity to avoid reallocations.
            pool: Vec::with_capacity(POOL_CAPACITY),
        }
    }

    /// Get the sampling interval R.
    pub(crate) fn get_sample_size(&self) -> u64 {
        self.sample_size
    }

    /// Remove an allocation at the given address, if we are tracking it. The
    /// traceback goes back to the pool.
    ///
    /// Inlined into the allocator hooks (see
    /// [`memalloc_heap_untrack_no_cpython`]).
    #[inline(always)]
    pub(crate) fn untrack_no_cpython(&mut self, ptr: usize) {
        if let Some(tb) = self.allocs_m.remove(&ptr) {
            self.pool_put_no_cpython(tb);
        }
    }

    /// Decide whether we should sample an allocation of the given size.
    /// Returns the bytes allocated since the last sample, including this
    /// allocation (dd's `allocated_memory_val` out-parameter), if we should.
    ///
    /// Inlined into the allocator hooks (see
    /// [`memalloc_heap_track_invokes_cpython`]).
    #[inline(always)]
    pub(crate) fn should_sample_no_cpython(&mut self, size: usize) -> Option<u64> {
        self.allocated_memory = self.allocated_memory.wrapping_add(size as u64);
        let allocated_memory_val = self.allocated_memory;

        // Check if we have enough sample or not.
        if self.allocated_memory < self.current_sample_size {
            return None;
        }

        // This cap bounds memory use but creates blind spots: once allocs_m
        // is full, new allocations are not sampled.
        // Pyroscope patch: dd counts these drops (cap_drops) for its profiler
        // statistics, which Pyroscope does not have; the count is not kept.
        if self.allocs_m.len() >= TRACEBACK_ARRAY_MAX_COUNT {
            self.reset_sampling_state_no_cpython();
            return None;
        }

        Some(allocated_memory_val)
    }

    /// Track an allocation that we decided to sample. If an allocation at the
    /// same address is already tracked, the old traceback is dropped (not
    /// pooled), as dd's `insert_or_assign` does.
    pub(crate) fn add_sample_no_cpython(&mut self, ptr: usize, tb: Box<Traceback>) {
        let previous = self.allocs_m.insert(ptr, tb);

        // This should always be a new insertion. If not, we failed to properly
        // untrack a previous allocation. (dd asserts this in debug builds
        // only, as here; release builds keep the new traceback.) Pyroscope:
        // unless a hook let a free through untracked, which leaves the entry
        // of a block that was freed (see "Stale entries" in the module docs).
        #[cfg(debug_assertions)]
        assert!(
            previous.is_none() || UNTRACKED_FREES.load(Ordering::Relaxed),
            "add_sample: found existing entry for key that should have been removed"
        );
        drop(previous);

        // Get ready for the next sample.
        self.reset_sampling_state_no_cpython();
    }

    /// Export the live samples, as heap values, to the memory profile.
    ///
    /// Exporting a sample only pushes to the profile builder (its lock), with
    /// Rust allocations: nothing in it can reach the tracker again, which is
    /// why dd can iterate the map inside its debug-checked critical section,
    /// as this does.
    pub(crate) fn export_heap_no_cpython(&mut self) {
        // Iterate over live samples and export them.
        // Pyroscope: with the profile builder locked once for all of them
        // (Pyroscope::Sample's export locked it for each). Their frames are
        // complete (the walk appended any truncation marker), so nothing is
        // interned under this lock.
        let allocs_m = &self.allocs_m;
        super::with_profile_builder(|pb| {
            for tb in allocs_m.values() {
                tb.sample.export_sample_to(pb);
            }
        });

        // Pyroscope patch: heap samples are exported through the Rust profile
        // builder, which has no Datadog profile-state statistics object.
        // Datadog::Sample::profile_borrow().stats().set_heap_tracker_size(allocs_m.size());
    }

    /// The `_no_cpython` half of dd's `pool_get_with_alloc_data_invokes_cpython`:
    /// try to get a traceback from the pool. The caller initialises it (or a new
    /// one) with [`with_alloc_data_invokes_cpython`] outside the critical
    /// section.
    pub(crate) fn pool_get_no_cpython(&mut self) -> Option<Box<Traceback>> {
        self.pool.pop()
    }

    /// dd's `pool_put_no_cpython`: clear buffers before returning to the pool
    /// to prevent memory leaks, and keep the traceback if the pool has room.
    /// If the pool is full, the traceback is dropped.
    ///
    /// Out of line: [`HeapTracker::untrack_no_cpython`], which calls it for a
    /// tracked block, is inlined into the free hooks.
    #[inline(never)]
    pub(crate) fn pool_put_no_cpython(&mut self, mut tb: Box<Traceback>) {
        tb.sample.clear();
        if self.pool.len() < POOL_CAPACITY {
            self.pool.push(tb);
        }
    }

    /// Reset the heap tracker state after fork in the child process.
    pub(crate) fn postfork_child(&mut self) {
        // As we're in the child process after fork, we want to make sure that
        // the heap tracker state is consistent before running any Python code.
        // If not, we may end up triggering memory profiler code with an
        // inconsistent state, leading to undefined behaviors and/or crashes,
        // ref: incident-48649. To avoid this, we clear the heap tracker state
        // here.
        //
        // It is safe to free here: the tracker is only touched with the GIL
        // held and never releases it mid-update, so the thread that forked
        // (holding the GIL) left it consistent, and the child's libc malloc is
        // usable after fork. (Pyroscope leaks its profile builder instead,
        // because that one is behind a mutex another thread may have held.)

        // Sample pool contains traceback objects, which reference the global
        // profile state. Global profile state is reset after fork (in
        // `super::postfork_child`).
        self.pool.clear();

        // Allocations map may contain data from the parent process, and also
        // traceback objects may reference invalid profile state.
        self.allocs_m.clear();
        // absl's clear() also frees the backing array of a map this large
        // (capacity 128 or more, which the initial reserve already gives), so
        // the child starts from an empty, unreserved map, as in dd.
        self.allocs_m.shrink_to(0);

        // Reset the sampling state to start fresh after fork.
        self.reset_sampling_state_no_cpython();
    }

    /// Pyroscope: stop sampling and count the allocated bytes from 0, until
    /// [`HeapTracker::resume_sampling_no_cpython`]. Returns the sampling state
    /// to resume with.
    fn suspend_sampling_no_cpython(&mut self) -> SamplingState {
        let state = SamplingState {
            allocated_memory: self.allocated_memory,
            current_sample_size: self.current_sample_size,
        };
        self.allocated_memory = 0;
        // allocated_memory, which counts from 0, cannot reach it.
        self.current_sample_size = u64::MAX;
        state
    }

    /// Pyroscope: put back the sampling state that
    /// [`HeapTracker::suspend_sampling_no_cpython`] returned. Returns the
    /// bytes counted since then.
    fn resume_sampling_no_cpython(&mut self, state: SamplingState) -> u64 {
        let counted = self.allocated_memory;
        self.allocated_memory = state.allocated_memory;
        self.current_sample_size = state.current_sample_size;
        counted
    }

    fn next_sample_size_no_cpython(&mut self, sample_size: u32) -> u32 {
        next_sample_size_no_cpython(&mut self.rng, sample_size)
    }

    /// Called after each sample, and on a cap drop and from `postfork_child`,
    /// to reset the sampling state.
    ///
    /// Out of line: [`HeapTracker::should_sample_no_cpython`], which calls it
    /// on a cap drop, is inlined into the allocator hooks, and the draw is not
    /// needed there otherwise.
    #[inline(never)]
    fn reset_sampling_state_no_cpython(&mut self) {
        self.allocated_memory = 0;
        // sample_size came from a u32.
        let sample_size = self.sample_size as u32;
        self.current_sample_size = self.next_sample_size_no_cpython(sample_size).into();
    }

    #[cfg(test)]
    fn tracked(&self, ptr: usize) -> Option<&Traceback> {
        self.allocs_m.get(&ptr).map(|tb| &**tb)
    }
}

/// The sampling state that [`HeapTracker::suspend_sampling_no_cpython`] saves.
struct SamplingState {
    allocated_memory: u64,
    current_sample_size: u64,
}

/// dd's `heap_tracker_t::next_sample_size_no_cpython`.
///
/// Draw a sampling target from an exponential distribution with mean
/// `sample_size` (see [`super::random`] for the libstdc++ port that does the
/// inverse-transform sampling).
///
/// NOTE: the exponential distribution calls log internally. log is not listed
/// as async-signal-safe by POSIX, but does not use locks in practice. We
/// assume it is safe to call from [`HeapTracker::postfork_child`].
fn next_sample_size_no_cpython(rng: &mut MinstdRand, sample_size: u32) -> u32 {
    // Pyroscope patch: widen to double before adding 1 so sample_size ==
    // UINT32_MAX cannot wrap the 32-bit addition to zero (which would make
    // the rate infinite).
    let dist = ExponentialDistribution::new(1.0 / (f64::from(sample_size) + 1.0));
    // Pyroscope patch: clamp before the cast. Converting a double >= 2^32 to
    // uint32_t is UB in C++, and the exponential distribution has unbounded
    // support, so large draws are expected for large sampling intervals.
    let draw = dist.sample(|| rng.next());
    if draw >= f64::from(u32::MAX) {
        return u32::MAX;
    }
    // Truncates toward zero, as the C++ cast; draws are never negative
    // (-0.0 becomes 0).
    draw as u32
}

/// The `_invokes_cpython` half of dd's
/// `pool_get_with_alloc_data_invokes_cpython`: initialise the traceback taken
/// from the pool with the new allocation data, or create one if the pool was
/// empty. Both collect the current Python frames.
///
/// # Safety
///
/// The calling thread holds the GIL, `tstate` is its attached thread state,
/// and no reference into [`HEAP_TRACKER`] is alive.
unsafe fn with_alloc_data_invokes_cpython(
    pooled: Option<Box<Traceback>>,
    size: usize,
    weighted_size: usize,
    max_nframe: u16,
    domain: PyMemAllocatorDomain,
    tstate: *mut PyThreadState,
) -> Box<Traceback> {
    // SAFETY (both): see above.
    match pooled {
        Some(mut tb) => {
            // Initialize it with the new allocation data.
            unsafe { tb.init_sample(size, weighted_size, max_nframe, domain, tstate) };
            tb
        }
        // Pool is empty, create a new traceback.
        None => {
            Box::new(unsafe { Traceback::new(size, weighted_size, max_nframe, domain, tstate) })
        }
    }
}

/// The heap count of a sampled allocation of `size` bytes, for sampling
/// interval `sample_size` (from dd's `memalloc_heap_track_invokes_cpython`).
///
/// For heap-live-samples, use the Horvitz-Thompson estimator:
/// w = 1 / (1 - exp(-S/R)) where S is the allocation size and R is the
/// sampling interval. This is the inverse of the probability that a contiguous
/// region of S bytes contains at least one Poisson sample point. Each sampled
/// allocation of size S represents w real allocations of that size in the
/// population.
fn heap_count(size: usize, sample_size: u64) -> i64 {
    let s = (if size > 0 { size } else { 1 }) as f64;
    let r = sample_size as f64;
    // R == 0 samples everything: S / R is infinite and the count 1.
    let p = 1.0 - (-s / r).exp();
    // In range: p >= 1 - exp(-2^-32) for S >= 1 and R < 2^32.
    (1.0 / p) as i64
}

/// Global instance of the heap tracker (dd's `heap_tracker_t::instance`).
static HEAP_TRACKER: GilCell<Option<HeapTracker>> = GilCell::new(None);

/// dd's `memalloc_heap_postfork_child`: reset the tracker in a forked child
/// (from an `os.register_at_fork` callback, which holds the GIL).
pub(crate) fn memalloc_heap_postfork_child(_py: Python<'_>) {
    // SAFETY: the token proves that the GIL is held; postfork_child makes no
    // CPython call.
    unsafe {
        HEAP_TRACKER.with(|instance| {
            if let Some(tracker) = instance {
                tracker.postfork_child();
            }
        });
    }
}

// The heap tracker API of dd's _memalloc_heap.h. All of it needs the GIL
// (the profiled one, see the module docs). memalloc_start / memalloc_stop /
// memalloc_heap_py (super::alloc) hold the token and pass it, as the fork
// handler does to memalloc_heap_postfork_child above. The allocator hooks of
// the OBJ and MEM domains hold the GIL without a token (they check that they
// do), so the two functions they call (untrack and track) are unsafe.

/// Debug builds: an allocator hook let a free or realloc through without
/// untracking its block while the profiler was tracking, because the calling
/// thread does not hold the profiled GIL (see "Stale entries" in the module
/// docs). Reset when a tracker is created: the entries of the previous one
/// are gone.
#[cfg(debug_assertions)]
static UNTRACKED_FREES: AtomicBool = AtomicBool::new(false);

/// Debug builds: called by the allocator hooks of any thread (see
/// [`UNTRACKED_FREES`]).
#[cfg(debug_assertions)]
pub(crate) fn note_untracked_free() {
    // Relaxed: the free that follows hands the address back to a profiled
    // thread only through the allocator's own synchronization, which orders
    // this store before that thread's load.
    UNTRACKED_FREES.store(true, Ordering::Relaxed);
}

/// dd's `memalloc_heap_tracker_init_no_cpython`: create the heap tracker,
/// unless it exists. Returns whether it did.
#[must_use]
pub(crate) fn memalloc_heap_tracker_init_no_cpython(_py: Python<'_>, sample_size: u32) -> bool {
    // TODO(dsn): what should we do if this was already initialized?
    // SAFETY: the token proves that the GIL is held; creating the tracker
    // only allocates with the Rust allocator.
    unsafe {
        HEAP_TRACKER.with(|instance| {
            if instance.is_none() {
                *instance = Some(HeapTracker::new(sample_size));
                #[cfg(debug_assertions)]
                UNTRACKED_FREES.store(false, Ordering::Relaxed);
                true
            } else {
                false
            }
        })
    }
}

/// dd's `memalloc_heap_tracker_deinit_no_cpython`: delete the heap tracker,
/// if any.
pub(crate) fn memalloc_heap_tracker_deinit_no_cpython(_py: Python<'_>) {
    // Clear the instance first and drop the old one outside the critical
    // section, so that if the drop released the GIL (it does not: it only
    // frees Rust memory), None would be the sentinel.
    // SAFETY: the token proves that the GIL is held; take() makes no CPython
    // call.
    let old_instance = unsafe { HEAP_TRACKER.with(Option::take) };
    drop(old_instance);
}

/// dd's `memalloc_heap_no_cpython`: export the live heap samples.
pub(crate) fn memalloc_heap_no_cpython(_py: Python<'_>) {
    // SAFETY: the token proves that the GIL is held; see
    // export_heap_no_cpython.
    unsafe {
        HEAP_TRACKER.with(|instance| {
            if let Some(tracker) = instance {
                tracker.export_heap_no_cpython();
            }
        });
    }
}

/// Pyroscope: runs `probe` with sampling suspended, and returns the bytes that
/// the allocator hooks counted meanwhile (0 without a tracker). The sampling
/// state is put back afterwards, so the probe changes no sample. Used by
/// `super::alloc` to find out whether allocations still reach the hooks.
pub(crate) fn memalloc_heap_count_bytes_no_sampling(_py: Python<'_>, probe: impl FnOnce()) -> u64 {
    // SAFETY (both sections): the token proves that the GIL is held, and the
    // closures only swap the sampling state. The probe runs between them,
    // without a reference into the tracker.
    let suspended = unsafe {
        HEAP_TRACKER.with(|instance| Some(instance.as_mut()?.suspend_sampling_no_cpython()))
    };
    probe();
    let Some(state) = suspended else {
        return 0;
    };
    unsafe {
        HEAP_TRACKER.with(|instance| {
            instance
                .as_mut()
                .map_or(0, |tracker| tracker.resume_sampling_no_cpython(state))
        })
    }
}

/// Test hook: whether the allocation at `ptr` is tracked.
#[cfg(all(test, Py_3_12, not(miri)))]
pub(crate) fn memalloc_heap_is_tracked(_py: Python<'_>, ptr: *mut c_void) -> bool {
    // SAFETY: the token proves that the GIL is held; the lookup makes no
    // CPython call.
    unsafe {
        HEAP_TRACKER.with(|instance| {
            instance
                .as_ref()
                .is_some_and(|tracker| tracker.tracked(ptr as usize).is_some())
        })
    }
}

/// dd's `memalloc_heap_untrack_no_cpython`: stop tracking the allocation at
/// `ptr`, if it is tracked.
///
/// Pyroscope deviation: inlined into the allocator hooks, down to the map
/// lookup, which misses for nearly every free; returning a tracked block's
/// traceback to the pool stays out of line.
///
/// # Safety
///
/// The calling thread holds the profiled GIL (see the module docs of
/// [`super::alloc`]).
#[inline(always)]
pub(crate) unsafe fn memalloc_heap_untrack_no_cpython(ptr: *mut c_void) {
    // SAFETY: the caller holds the GIL; untrack_no_cpython makes no CPython
    // call.
    unsafe {
        HEAP_TRACKER.with(|instance| {
            if let Some(tracker) = instance {
                tracker.untrack_no_cpython(ptr as usize);
            }
        });
    }
}

/// dd's `memalloc_heap_track_invokes_cpython`: track a memory allocation in
/// the heap profiler: sample it or not.
///
/// Pyroscope deviation: dd's function is split in two. This part, which only
/// decides whether to sample, is inlined into the allocator hooks; the
/// sampled path continues in [`memalloc_heap_track_sampled_invokes_cpython`],
/// out of line, so that an allocation that is not sampled (nearly all of them)
/// does not pay for its prologue and epilogue.
///
/// # Safety
///
/// The calling thread holds the profiled GIL (see the module docs of
/// [`super::alloc`]), and no reference into GIL-protected state of the memory
/// profiler is alive (this may collect a traceback).
#[inline(always)]
pub(crate) unsafe fn memalloc_heap_track_invokes_cpython(
    max_nframe: u16,
    ptr: *mut c_void,
    size: usize,
    domain: PyMemAllocatorDomain,
) {
    // SAFETY: the allocator hooks hold the GIL, and the closure only does
    // _no_cpython work.
    let Some(allocated_memory_val) = (unsafe {
        HEAP_TRACKER.with(|instance| instance.as_mut()?.should_sample_no_cpython(size))
    }) else {
        return;
    };

    // SAFETY: the caller's contract; the tracker is not borrowed.
    unsafe {
        memalloc_heap_track_sampled_invokes_cpython(
            max_nframe,
            ptr,
            size,
            domain,
            allocated_memory_val,
        );
    }
}

/// The sampled path of dd's `memalloc_heap_track_invokes_cpython` (see
/// [`memalloc_heap_track_invokes_cpython`]): `allocated_memory_val` is the
/// weight that `should_sample_no_cpython` returned.
///
/// # Safety
///
/// As for [`memalloc_heap_track_invokes_cpython`].
#[cold]
#[inline(never)]
unsafe fn memalloc_heap_track_sampled_invokes_cpython(
    max_nframe: u16,
    ptr: *mut c_void,
    size: usize,
    domain: PyMemAllocatorDomain,
    allocated_memory_val: u64,
) {
    // SAFETY (every HEAP_TRACKER.with below): the allocator hooks hold the
    // GIL, and each closure only does _no_cpython work; nothing that may call
    // into CPython runs while one of them holds the tracker.

    // Pyroscope: skip the sample without an attached thread state. From
    // Python 3.12 the hooks already pass such a thread through (see
    // super::alloc). On 3.11 they do not check, to keep the hot path free of
    // the call, and a caller that breaks the GIL contract while no thread
    // holds the GIL gets here: PyObject_Malloc through ctypes (which releases
    // the GIL) with a sample size of 0 crashed in PyGC_Disable below, which
    // dereferences the thread state. Skipping turns that into an unsampled
    // allocation; it does not make such a caller safe (its tracker accesses
    // are unsynchronized), it only keeps the profiler from turning a usually
    // harmless contract violation into a crash. (3.11's thread state is the
    // GIL holder's, so this does not catch a caller that runs while another
    // thread holds the GIL.) dd called PyGC_Disable and then
    // PyThreadState_Get (fatal without a thread state) here.
    //
    // SAFETY: reads the current thread state pointer: no lock, no
    // allocation.
    let tstate = unsafe { pyo3::ffi::compat::PyThreadState_GetUnchecked() };
    if tstate.is_null() {
        return;
    }

    // Skip tracking if we're already inside the malloc hook on this thread.
    // Reentrant tracking would corrupt the heap tracker's data structures.
    // (As in dd, this comes after should_sample_no_cpython: a reentrant
    // allocation still counts towards the next sample.)
    let Some(_guard) = ReentrantGuard::acquire() else {
        return;
    };

    // PR #14550 — realloc+GC use-after-free crash.
    // Prior to Python 3.12, and particularly in Python 3.11, collecting
    // tracebacks while intercepting allocations is prone to crashes. We
    // currently use the C Python API to collect tracebacks, which can do
    // allocations. These allocations can in turn trigger garbage collection,
    // allowing other code to run. In the past we've seen this lead to GIL
    // release and cause corruption in the memory profiler.
    //
    // This can also lead to use-after-free crashes. For example, calling
    // realloc to grow a data structure, we can trigger garbage collection
    // which visits the data structure. The underlying reallocation will have
    // already happened (we want to track the new address) but the data
    // structure will still point to old memory since our wrapper hasn't
    // returned.
    //
    // Python 3.12 doesn't trigger GC during allocation. Instead, a flag is set
    // for GC to run later, at a safe point in the interpreter. But for earlier
    // versions, we disable GC temporarily. This will allow a small, temporary
    // increase in memory usage during sampling. But it is overall cheap
    // (mostly just toggling a boolean) and the alternative is
    // hard-to-diagnose crashes.
    //
    // (Traceback collection no longer calls the C Python API, in dd or here:
    // it reads the frames directly. The guard stays, as in dd.)
    //
    // RAII guard automatically re-enables GC when it goes out of scope (after
    // the traceback is added, and before the reentrancy guard is released).
    #[cfg(not(Py_3_12))]
    // SAFETY: the GIL is held here and where the guard is dropped.
    let _gc_guard = unsafe { super::gc_guard::PyGcTempDisableGuard::new() };

    // The weight of the allocation is described in the module docs, but
    // briefly: it's the count of bytes allocated since the last sample,
    // including this one, which will tend to be larger for large allocations
    // and smaller for small allocations, and close to the average sampling
    // interval so that the sum of sample live allocations stays close to the
    // actual heap size.
    let weighted_size = allocated_memory_val as usize;

    // Check that instance is valid before creating traceback, and take a
    // pooled one.
    let Some(pooled) =
        (unsafe { HEAP_TRACKER.with(|instance| Some(instance.as_mut()?.pool_get_no_cpython())) })
    else {
        return;
    };

    // SAFETY: the GIL is held, tstate is the calling thread's, and the
    // tracker is not borrowed.
    let mut tb = unsafe {
        with_alloc_data_invokes_cpython(pooled, size, weighted_size, max_nframe, domain, tstate)
    };

    // Pyroscope patch: birth timestamps are not exported by the Rust profile builder.
    // tb->birth_ns = Datadog::get_monotonic_ns();
    // tb->sample.push_monotonic_ns(tb->birth_ns);

    // Export allocation sample right away to avoid holding it.
    tb.sample.export_sample();
    // Reset the allocation data, keep heap data for tracking.
    tb.sample.reset_alloc();

    // Check that instance is still valid after collecting the traceback, then
    // add the heap data and the sample. If the instance is gone, the traceback
    // is dropped. (dd reads the sample size before this check; the order does
    // not matter unless the tracker went away, where dd would dereference
    // null.)
    unsafe {
        HEAP_TRACKER.with(|instance| {
            let Some(tracker) = instance else {
                return;
            };
            // The traceback was created with allocation data only (no heap
            // data), to avoid double-pushing allocation data; push the heap
            // data now. Use the weighted size (allocated_memory_val) so the
            // heap profile accounts for sampling, matching the tcmalloc/Go
            // pprof approach: each sampled live allocation represents ~R bytes
            // of heap, not just its own raw size.
            let heap_count = heap_count(size, tracker.get_sample_size());
            tb.sample.push_heap(weighted_size, heap_count as usize);
            tracker.add_sample_no_cpython(ptr as usize, tb);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::sampling_reference::{ALLOC_COUNT, HEAP_COUNT, NEXT_SAMPLE_SIZE};
    use super::super::traceback::{SampleValues, alloc_count};
    use super::*;

    /// A traceback without frames (max_nframe 0 walks nothing, so no
    /// interpreter is needed) whose heap values identify it.
    fn traceback(id: usize) -> Box<Traceback> {
        // SAFETY: max_nframe 0 reads no thread state.
        let mut tb = Box::new(unsafe {
            Traceback::new(
                1,
                1,
                0,
                PyMemAllocatorDomain::PYMEM_DOMAIN_OBJ,
                std::ptr::null_mut(),
            )
        });
        tb.sample.push_heap(id, 1);
        tb
    }

    fn values(tb: &Traceback) -> (usize, usize, usize, usize) {
        let SampleValues {
            alloc_space,
            alloc_count,
            heap_space,
            heap_count,
        } = *tb.sample.values();
        (alloc_space, alloc_count, heap_space, heap_count)
    }

    /// The targets a tracker of `sample_size` draws, from the reference.
    fn reference_targets(sample_size: u32) -> &'static [u32] {
        &NEXT_SAMPLE_SIZE
            .iter()
            .find(|(size, _)| *size == sample_size)
            .unwrap()
            .1
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri perturbs the results of ln()")]
    fn sampling_targets_match_libstdcxx() {
        for (sample_size, expected) in NEXT_SAMPLE_SIZE {
            let mut tracker = HeapTracker::new(*sample_size);
            let mut got = vec![tracker.current_sample_size];
            for _ in 1..expected.len() {
                tracker.reset_sampling_state_no_cpython();
                got.push(tracker.current_sample_size);
            }
            let expected: Vec<u64> = expected.iter().copied().map(u64::from).collect();
            assert_eq!(got, expected, "sample size {sample_size}");
            assert_eq!(tracker.get_sample_size(), u64::from(*sample_size));
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri perturbs the results of exp()")]
    fn heap_count_matches_dd() {
        for (size, sample_size, expected) in HEAP_COUNT {
            assert_eq!(
                heap_count(*size, *sample_size),
                *expected,
                "size {size}, sample size {sample_size}"
            );
        }
    }

    #[test]
    fn alloc_count_matches_dd() {
        // Traceback::init_sample's count for the weighted size.
        for (size, weighted_size, expected) in ALLOC_COUNT {
            assert_eq!(
                alloc_count(*size, *weighted_size),
                *expected,
                "size {size}, weighted size {weighted_size}"
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri perturbs the results of ln()")]
    fn samples_once_the_allocated_bytes_reach_the_target() {
        let targets = reference_targets(1024);
        let mut tracker = HeapTracker::new(1024);
        let mut target = 0;
        for round in 0..6 {
            let threshold = u64::from(targets[target]);
            // 10-byte allocations below the target are not sampled; the one
            // that reaches it is, weighted with every byte since the last
            // sample.
            let mut allocated = 0;
            loop {
                allocated += 10;
                let sampled = tracker.should_sample_no_cpython(10);
                if allocated < threshold {
                    assert_eq!(sampled, None, "round {round}");
                } else {
                    assert_eq!(sampled, Some(allocated), "round {round}");
                    break;
                }
            }
            // Not sampled until the sample is added (and the state reset)...
            assert_eq!(tracker.should_sample_no_cpython(0), Some(allocated));
            tracker.add_sample_no_cpython(round, traceback(round));
            target += 1;
            // ... which draws the next target.
            assert_eq!(tracker.allocated_memory, 0);
            assert_eq!(tracker.current_sample_size, u64::from(targets[target]));
        }
        assert_eq!(tracker.allocs_m.len(), 6);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri perturbs the results of ln()")]
    fn sample_size_zero_samples_almost_everything() {
        // Seeded with 0x9e3779b9, the targets have mean 1 byte.
        let targets = reference_targets(0);
        let mut tracker = HeapTracker::new(0);
        assert_eq!(tracker.current_sample_size, u64::from(targets[0]));
        for (index, target) in targets.iter().enumerate().skip(1) {
            assert_eq!(tracker.should_sample_no_cpython(8), Some(8));
            tracker.add_sample_no_cpython(index, traceback(index));
            assert_eq!(tracker.current_sample_size, u64::from(*target));
        }
        // A zero-byte allocation only reaches a zero target.
        assert_eq!(heap_count(0, 0), 1);
    }

    #[test]
    #[cfg_attr(miri, ignore = "fills 65535 entries")]
    fn the_tracked_entries_are_capped() {
        let mut tracker = HeapTracker::new(1);
        for ptr in 0..TRACEBACK_ARRAY_MAX_COUNT {
            tracker.add_sample_no_cpython(ptr, traceback(ptr));
        }
        assert_eq!(tracker.allocs_m.len(), usize::from(u16::MAX));
        let mut rng = tracker.rng.clone();
        // Full: an allocation that reaches the target is dropped and starts
        // a new sampling interval.
        tracker.allocated_memory = 5;
        assert_eq!(tracker.should_sample_no_cpython(usize::MAX >> 1), None);
        assert_eq!(tracker.allocated_memory, 0);
        assert_eq!(
            tracker.current_sample_size,
            u64::from(next_sample_size_no_cpython(&mut rng, 1))
        );
        // Below the target nothing changes.
        tracker.current_sample_size = 100;
        assert_eq!(tracker.should_sample_no_cpython(1), None);
        assert_eq!(
            (tracker.allocated_memory, tracker.current_sample_size),
            (1, 100)
        );
        // One untracked entry makes room again.
        tracker.untrack_no_cpython(7);
        assert_eq!(tracker.should_sample_no_cpython(99), Some(100));
    }

    #[test]
    fn untrack_returns_tracebacks_to_a_bounded_pool() {
        let mut tracker = HeapTracker::new(1);
        assert!(tracker.pool.capacity() >= POOL_CAPACITY);
        assert!(tracker.allocs_m.capacity() >= INITIAL_ALLOC_MAP_CAPACITY);
        let count = POOL_CAPACITY + 10;
        for ptr in 0..count {
            tracker.add_sample_no_cpython(ptr * 16, traceback(ptr + 1));
        }
        // Untracking an address that is not tracked does nothing.
        tracker.untrack_no_cpython(8);
        assert!(tracker.pool.is_empty());
        assert_eq!(tracker.allocs_m.len(), count);

        tracker.untrack_no_cpython(16);
        assert!(tracker.tracked(16).is_none());
        // Pooled tracebacks are cleared.
        assert_eq!(tracker.pool.len(), 1);
        assert_eq!(values(&tracker.pool[0]), (0, 0, 0, 0));
        // Untracking twice does nothing the second time.
        tracker.untrack_no_cpython(16);
        assert_eq!(tracker.pool.len(), 1);

        for ptr in 0..count {
            tracker.untrack_no_cpython(ptr * 16);
        }
        assert!(tracker.allocs_m.is_empty());
        // The pool keeps POOL_CAPACITY tracebacks; the others are dropped.
        assert_eq!(tracker.pool.len(), POOL_CAPACITY);

        // pool_get takes the most recently pooled one.
        let last: *const Traceback = &*tracker.pool[POOL_CAPACITY - 1];
        let tb = tracker.pool_get_no_cpython().unwrap();
        assert!(std::ptr::eq(&*tb, last));
        assert_eq!(tracker.pool.len(), POOL_CAPACITY - 1);
    }

    #[test]
    fn retracking_an_address_replaces_its_traceback() {
        let mut tracker = HeapTracker::new(1);
        tracker.add_sample_no_cpython(0x1000, traceback(1));
        // dd asserts in debug builds that the address was untracked; in
        // release builds the new traceback replaces the old one, which is
        // dropped rather than pooled, and the sampling state is reset.
        tracker.allocated_memory = 3;
        let retracked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            tracker.add_sample_no_cpython(0x1000, traceback(2));
        }));
        assert_eq!(retracked.is_err(), cfg!(debug_assertions));
        assert_eq!(values(tracker.tracked(0x1000).unwrap()), (0, 0, 2, 1));
        assert_eq!(tracker.allocs_m.len(), 1);
        assert!(tracker.pool.is_empty());
        if !cfg!(debug_assertions) {
            assert_eq!(tracker.allocated_memory, 0);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri perturbs the results of ln()")]
    fn suspended_sampling_counts_bytes_and_resumes_where_it_was() {
        let targets = reference_targets(1024);
        let mut tracker = HeapTracker::new(1024);
        assert_eq!(tracker.should_sample_no_cpython(10), None);
        let state = tracker.suspend_sampling_no_cpython();
        // Nothing is sampled, however much is allocated; the bytes count from
        // 0.
        assert_eq!(tracker.should_sample_no_cpython(usize::MAX >> 1), None);
        assert_eq!(tracker.should_sample_no_cpython(64), None);
        assert_eq!(
            tracker.resume_sampling_no_cpython(state),
            (usize::MAX >> 1) as u64 + 64
        );
        // The target and the bytes before the suspension are back: 10 + 67
        // reaches the first target, 77.
        assert_eq!(targets[0], 77);
        assert_eq!(tracker.should_sample_no_cpython(66), None);
        assert_eq!(tracker.should_sample_no_cpython(1), Some(77));
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri perturbs the results of ln()")]
    fn postfork_child_clears_the_state_and_keeps_drawing() {
        let mut tracker = HeapTracker::new(1024);
        let targets = reference_targets(1024);
        for ptr in 0..5 {
            tracker.add_sample_no_cpython(ptr, traceback(ptr));
        }
        for ptr in 0..2 {
            tracker.untrack_no_cpython(ptr);
        }
        tracker.allocated_memory = 17;
        assert_eq!((tracker.allocs_m.len(), tracker.pool.len()), (3, 2));

        tracker.postfork_child();
        assert!(tracker.allocs_m.is_empty());
        assert_eq!(tracker.allocs_m.capacity(), 0);
        assert!(tracker.pool.is_empty());
        assert_eq!(tracker.allocated_memory, 0);
        // The engine is not reseeded: the child continues the sequence.
        assert_eq!(tracker.current_sample_size, u64::from(targets[6]));
        assert_eq!(tracker.get_sample_size(), 1024);
    }
}
