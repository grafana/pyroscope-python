//! The heap tracker: which allocations to sample, and the live samples.
//!
//! # Sampling
//!
//! See <https://github.com/google/tcmalloc/blob/master/docs/sampling.md>. Every
//! allocated byte should have the same probability of being represented in the
//! profile: one in R on average, the sampling interval (`heap_sample_size`).
//! The tracker counts the bytes allocated, C, and samples the allocation that
//! makes C reach the target T, which is drawn from an exponential distribution
//! with mean R; then C restarts from 0 and T is drawn again.
//!
//! A sampled allocation stands for about R bytes, more if it is large: the
//! bytes of it past T are not sampled again. Its full weight is R + (C - T);
//! the tracker uses C, dropping the (R - T) term, which is 0 on average. The
//! heap count of a live sample is the inverse of the probability that an
//! allocation of its size is sampled (see `heap_count`).
//!
//! # State and critical sections
//!
//! [`HEAP_TRACKER`] is a [`GilCell`]: the profiled GIL protects it (see
//! [`super::gil_cell`]), with no lock on the hot path. Functions are named
//! after whether they may call into CPython: `_no_cpython` work runs inside
//! [`GilCell::with`] critical sections, and `_invokes_cpython` work runs while
//! no reference into the tracker exists. The sampled path
//! ([`memalloc_heap_track_sampled_invokes_cpython`]) takes the tracker in three
//! short sections, collects the traceback (and on 3.11 disables the GC)
//! between them, and looks the tracker up again afterwards. Traceback
//! collection reads frames directly, and exporting only takes the string table
//! and profile builder locks; Rust allocates with libc `malloc`, which does not
//! call the hooks.
//!
//! # Stale entries
//!
//! The hooks of a thread that does not hold the profiled GIL (from 3.12, one of
//! a subinterpreter with its own GIL; or a thread without a thread state)
//! neither track nor untrack. A tracked block that such a thread frees stays in
//! the map, counted as live, until its address is sampled again or the
//! profiler stops. That takes code that passes blocks between interpreters,
//! and large blocks (which pymalloc serves from the raw allocator) or
//! `PYTHONMALLOC=malloc`: from 3.12, each interpreter with its own GIL has its
//! own obmalloc state. The debug assertion that a sampled address is not
//! tracked yet accepts a replaced entry once such a free went through
//! (`note_untracked_free`).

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

/// The maximum heap sample size: the sampling target is 32 bits wide.
pub(crate) const MAX_HEAP_SAMPLE_SIZE: u32 = u32::MAX;

/// The engine's seed for a sample size of 0: 2^32 / phi (golden ratio).
const ZERO_SAMPLE_SIZE_SEED: u32 = 0x9e3779b9;

/// Traceback pool capacity.
const POOL_CAPACITY: usize = 128;

/// Initial capacity of the allocations map.
const INITIAL_ALLOC_MAP_CAPACITY: usize = 512;

/// The sampling state and the tracked allocations.
pub(crate) struct HeapTracker {
    /// Heap profiler sampling interval.
    sample_size: u64,
    /// Draws the sampling targets. All its state is here (no global lock),
    /// so it is fork-safe.
    rng: MinstdRand,
    /// Next heap sample target, in bytes allocated.
    current_sample_size: u64,
    /// Tracked allocations, by address. Boxed, to keep the map's slots small.
    allocs_m: HashMap<usize, Box<Traceback>>,
    /// Bytes allocated since the last sample was collected.
    allocated_memory: u64,
    /// Traceback pool: reduces allocation overhead. Boxed like the map's
    /// values, so a traceback moves between the two without being copied.
    #[allow(clippy::vec_box, reason = "the boxes move to and from allocs_m")]
    pool: Vec<Box<Traceback>>,
}

impl HeapTracker {
    /// Makes no CPython API call.
    pub(crate) fn new(sample_size_val: u32) -> Self {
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
    /// allocation, if we should.
    ///
    /// Inlined into the allocator hooks (see
    /// [`memalloc_heap_track_invokes_cpython`]).
    #[inline(always)]
    pub(crate) fn should_sample_no_cpython(&mut self, size: usize) -> Option<u64> {
        self.allocated_memory = self.allocated_memory.wrapping_add(size as u64);
        let allocated_memory_val = self.allocated_memory;

        if self.allocated_memory < self.current_sample_size {
            return None;
        }

        // This cap bounds memory use but creates blind spots: once allocs_m
        // is full, new allocations are not sampled.
        if self.allocs_m.len() >= TRACEBACK_ARRAY_MAX_COUNT {
            self.reset_sampling_state_no_cpython();
            return None;
        }

        Some(allocated_memory_val)
    }

    /// Track an allocation that we decided to sample. If an allocation at the
    /// same address is already tracked, the old traceback is dropped (not
    /// pooled).
    pub(crate) fn add_sample_no_cpython(&mut self, ptr: usize, tb: Box<Traceback>) {
        let previous = self.allocs_m.insert(ptr, tb);

        // A new insertion, unless a previous allocation was not untracked: a
        // bug, or a free that a hook let through (see "Stale entries" in the
        // module docs). Release builds keep the new traceback.
        #[cfg(debug_assertions)]
        assert!(
            previous.is_none() || UNTRACKED_FREES.load(Ordering::Relaxed),
            "add_sample: found existing entry for key that should have been removed"
        );
        drop(previous);

        self.reset_sampling_state_no_cpython();
    }

    /// Export the live samples, as heap values, to the memory profile.
    ///
    /// Exporting only locks the profile builder and allocates with the Rust
    /// allocator, so nothing in it can reach the tracker: the map is iterated
    /// inside the critical section.
    pub(crate) fn export_heap_no_cpython(&mut self) {
        // One builder lock for all samples. Their frames are complete (the
        // walk appended any truncation marker), so nothing is interned under
        // it.
        let allocs_m = &self.allocs_m;
        super::with_profile_builder(|pb| {
            for tb in allocs_m.values() {
                tb.sample.export_sample_to(pb);
            }
        });
    }

    /// A traceback from the pool, if any. The caller initialises it (or a new
    /// one) with [`with_alloc_data_invokes_cpython`] outside the critical
    /// section.
    pub(crate) fn pool_get_no_cpython(&mut self) -> Option<Box<Traceback>> {
        self.pool.pop()
    }

    /// Clears the traceback, and keeps it if the pool has room.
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
        // The child must not run Python code, and with it the hooks, on the
        // parent's samples: their frames hold ids of the parent's string
        // table, which the fork handler resets.
        //
        // Freeing here is safe: the tracker is only touched with the GIL held
        // and never releases it mid-update, so the thread that forked (holding
        // the GIL) left it consistent, and libc malloc is usable after fork.
        // (The profile builder is leaked instead: another thread may have
        // held its mutex.)
        self.pool.clear();
        self.allocs_m.clear();
        // The child starts from an empty, unreserved map.
        self.allocs_m.shrink_to(0);
        self.reset_sampling_state_no_cpython();
    }

    /// Stop sampling and count the allocated bytes from 0, until
    /// [`HeapTracker::resume_sampling_no_cpython`]. Returns the sampling
    /// state to resume with.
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

    /// Put back the sampling state that
    /// [`HeapTracker::suspend_sampling_no_cpython`] returned. Returns the bytes
    /// counted since then.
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

/// Draws a sampling target from an exponential distribution with mean
/// `sample_size` (see [`super::random`]).
///
/// The draw calls `log`, which POSIX does not list as async-signal-safe but
/// which takes no lock in practice; [`HeapTracker::postfork_child`] relies on
/// that.
fn next_sample_size_no_cpython(rng: &mut MinstdRand, sample_size: u32) -> u32 {
    // + 1 in f64, so that u32::MAX does not wrap to 0 (an infinite rate).
    let dist = ExponentialDistribution::new(1.0 / (f64::from(sample_size) + 1.0));
    // The distribution is unbounded: large intervals draw targets past
    // u32::MAX.
    let draw = dist.sample(|| rng.next());
    if draw >= f64::from(u32::MAX) {
        return u32::MAX;
    }
    // Truncates toward zero; draws are never negative (-0.0 becomes 0).
    draw as u32
}

/// Initialises the traceback taken from the pool with the new allocation, or
/// creates one if the pool was empty. Both collect the current Python frames.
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
            unsafe { tb.init_sample(size, weighted_size, max_nframe, domain, tstate) };
            tb
        }
        None => {
            Box::new(unsafe { Traceback::new(size, weighted_size, max_nframe, domain, tstate) })
        }
    }
}

/// The heap count of a sampled allocation of `size` bytes, for sampling
/// interval `sample_size`.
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

/// The heap tracker, while the profiler is started.
static HEAP_TRACKER: GilCell<Option<HeapTracker>> = GilCell::new(None);

/// Resets the tracker in a forked child (from an `os.register_at_fork`
/// callback, which holds the GIL).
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

// The heap tracker API. All of it needs the profiled GIL. Start, stop, the
// dump and the fork handler pass its token; the allocator hooks hold it
// without a token (they check that they do), so the two functions they call,
// untrack and track, are unsafe.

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

/// Creates the heap tracker, unless it exists. Returns whether it did.
#[must_use]
pub(crate) fn memalloc_heap_tracker_init_no_cpython(_py: Python<'_>, sample_size: u32) -> bool {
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

/// Deletes the heap tracker, if any.
pub(crate) fn memalloc_heap_tracker_deinit_no_cpython(_py: Python<'_>) {
    // The old tracker is dropped outside the critical section, with the
    // instance already None.
    // SAFETY: the token proves that the GIL is held; take() makes no CPython
    // call.
    let old_instance = unsafe { HEAP_TRACKER.with(Option::take) };
    drop(old_instance);
}

/// Exports the live heap samples.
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

/// Runs `probe` with sampling suspended, and returns the bytes that the
/// allocator hooks counted meanwhile (0 without a tracker). The sampling state
/// is put back afterwards, so the probe changes no sample. Used by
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

/// Stops tracking the allocation at `ptr`, if it is tracked.
///
/// Inlined into the allocator hooks, down to the map lookup, which misses for
/// nearly every free; returning a tracked block's traceback to the pool stays
/// out of line.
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

/// Reports an allocation to the heap tracker, which samples it or not.
///
/// Only the decision is inlined into the allocator hooks. The sampled path,
/// [`memalloc_heap_track_sampled_invokes_cpython`], is out of line, so that an
/// allocation that is not sampled (nearly all of them) does not pay for its
/// prologue and epilogue.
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

/// The sampled path of [`memalloc_heap_track_invokes_cpython`]:
/// `allocated_memory_val` is the weight that `should_sample_no_cpython`
/// returned.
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

    // Skip the sample without an attached thread state. From 3.12 the hooks
    // already pass such a thread through (see super::alloc). On 3.11 they do
    // not check, to keep the call off the hot path, and a caller that breaks
    // the GIL contract while no thread holds the GIL gets here, e.g.
    // PyObject_Malloc through ctypes, which releases the GIL; PyGC_Disable
    // below would dereference the NULL thread state. This does not make such
    // a caller safe (its tracker accesses are unsynchronized); it keeps a
    // usually harmless contract violation from becoming a crash. (3.11's
    // thread state is the GIL holder's, so a caller that runs while another
    // thread holds the GIL is not caught.)
    //
    // SAFETY: reads the current thread state pointer: no lock, no
    // allocation.
    let tstate = unsafe { pyo3::ffi::compat::PyThreadState_GetUnchecked() };
    if tstate.is_null() {
        return;
    }

    // Reentrant tracking would corrupt the tracker. The guard comes after
    // should_sample_no_cpython: a reentrant allocation still counts towards
    // the next sample.
    let Some(_guard) = ReentrantGuard::acquire() else {
        return;
    };

    // Before 3.12 an allocation can run the GC inline (3.12+ only sets a flag
    // for the interpreter's next safe point). A collection while a sample is
    // taken runs Python code, can release the GIL, and can visit a structure
    // whose realloc has not returned yet (a use-after-free). The walk does not
    // allocate through Python, but the GC stays disabled while the sample is
    // taken, as a cheap safeguard: it only toggles a flag. The guard is
    // dropped after the sample is added, before the reentrancy guard.
    #[cfg(not(Py_3_12))]
    // SAFETY: the GIL is held here and where the guard is dropped.
    let _gc_guard = unsafe { super::gc_guard::PyGcTempDisableGuard::new() };

    // The bytes allocated since the last sample, this one included (see the
    // module docs).
    let weighted_size = allocated_memory_val as usize;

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

    // Export allocation sample right away to avoid holding it.
    tb.sample.export_sample();
    // Reset the allocation data, keep heap data for tracking.
    tb.sample.reset_alloc();

    // If the tracker is gone after the traceback collection, the traceback
    // is dropped.
    unsafe {
        HEAP_TRACKER.with(|instance| {
            let Some(tracker) = instance else {
                return;
            };
            // The weighted size, as for tcmalloc and Go's pprof: each sampled
            // live allocation stands for about R bytes of heap.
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
    fn heap_count_matches_the_reference() {
        for (size, sample_size, expected) in HEAP_COUNT {
            assert_eq!(
                heap_count(*size, *sample_size),
                *expected,
                "size {size}, sample size {sample_size}"
            );
        }
    }

    #[test]
    fn alloc_count_matches_the_reference() {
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
        // Debug builds assert that the address was untracked; in release
        // builds the new traceback replaces the old one, which is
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
