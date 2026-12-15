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

pub(crate) const MAX_HEAP_SAMPLE_SIZE: u32 = u32::MAX;

const ZERO_SAMPLE_SIZE_SEED: u32 = 0x9e3779b9;

const POOL_CAPACITY: usize = 128;

const INITIAL_ALLOC_MAP_CAPACITY: usize = 512;

pub(crate) struct HeapTracker {
    sample_size: u64,
    rng: MinstdRand,
    current_sample_size: u64,
    allocs_m: HashMap<usize, Box<Traceback>>,
    allocated_memory: u64,
    #[allow(clippy::vec_box, reason = "the boxes move to and from allocs_m")]
    pool: Vec<Box<Traceback>>,
}

impl HeapTracker {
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
            allocs_m: HashMap::with_capacity(INITIAL_ALLOC_MAP_CAPACITY),
            allocated_memory: 0,
            pool: Vec::with_capacity(POOL_CAPACITY),
        }
    }

    pub(crate) fn get_sample_size(&self) -> u64 {
        self.sample_size
    }

    #[inline(always)]
    pub(crate) fn untrack_no_cpython(&mut self, ptr: usize) {
        if let Some(tb) = self.allocs_m.remove(&ptr) {
            self.pool_put_no_cpython(tb);
        }
    }

    #[inline(always)]
    pub(crate) fn should_sample_no_cpython(&mut self, size: usize) -> Option<u64> {
        self.allocated_memory = self.allocated_memory.wrapping_add(size as u64);
        let allocated_memory_val = self.allocated_memory;

        if self.allocated_memory < self.current_sample_size {
            return None;
        }

        if self.allocs_m.len() >= TRACEBACK_ARRAY_MAX_COUNT {
            self.reset_sampling_state_no_cpython();
            return None;
        }

        Some(allocated_memory_val)
    }

    pub(crate) fn add_sample_no_cpython(&mut self, ptr: usize, tb: Box<Traceback>) {
        let previous = self.allocs_m.insert(ptr, tb);

        #[cfg(debug_assertions)]
        assert!(
            previous.is_none() || UNTRACKED_FREES.load(Ordering::Relaxed),
            "add_sample: found existing entry for key that should have been removed"
        );
        drop(previous);

        self.reset_sampling_state_no_cpython();
    }

    pub(crate) fn export_heap_no_cpython(&mut self) {
        let allocs_m = &self.allocs_m;
        super::with_profile_builder(|pb| {
            for tb in allocs_m.values() {
                tb.sample.export_sample_to(pb);
            }
        });
    }

    pub(crate) fn pool_get_no_cpython(&mut self) -> Option<Box<Traceback>> {
        self.pool.pop()
    }

    #[inline(never)]
    pub(crate) fn pool_put_no_cpython(&mut self, mut tb: Box<Traceback>) {
        tb.sample.clear();
        if self.pool.len() < POOL_CAPACITY {
            self.pool.push(tb);
        }
    }

    pub(crate) fn postfork_child(&mut self) {
        self.pool.clear();
        self.allocs_m.clear();
        self.allocs_m.shrink_to(0);
        self.reset_sampling_state_no_cpython();
    }

    fn suspend_sampling_no_cpython(&mut self) -> SamplingState {
        let state = SamplingState {
            allocated_memory: self.allocated_memory,
            current_sample_size: self.current_sample_size,
        };
        self.allocated_memory = 0;
        self.current_sample_size = u64::MAX;
        state
    }

    fn resume_sampling_no_cpython(&mut self, state: SamplingState) -> u64 {
        let counted = self.allocated_memory;
        self.allocated_memory = state.allocated_memory;
        self.current_sample_size = state.current_sample_size;
        counted
    }

    fn next_sample_size_no_cpython(&mut self, sample_size: u32) -> u32 {
        next_sample_size_no_cpython(&mut self.rng, sample_size)
    }

    #[inline(never)]
    fn reset_sampling_state_no_cpython(&mut self) {
        self.allocated_memory = 0;
        let sample_size = self.sample_size as u32;
        self.current_sample_size = self.next_sample_size_no_cpython(sample_size).into();
    }

    #[cfg(test)]
    fn tracked(&self, ptr: usize) -> Option<&Traceback> {
        self.allocs_m.get(&ptr).map(|tb| &**tb)
    }
}

struct SamplingState {
    allocated_memory: u64,
    current_sample_size: u64,
}

fn next_sample_size_no_cpython(rng: &mut MinstdRand, sample_size: u32) -> u32 {
    let dist = ExponentialDistribution::new(1.0 / (f64::from(sample_size) + 1.0));
    let draw = dist.sample(|| rng.next());
    if draw >= f64::from(u32::MAX) {
        return u32::MAX;
    }
    draw as u32
}

unsafe fn with_alloc_data(
    pooled: Option<Box<Traceback>>,
    size: usize,
    weighted_size: usize,
    max_nframe: u16,
    domain: PyMemAllocatorDomain,
    tstate: *mut PyThreadState,
) -> Box<Traceback> {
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

fn heap_count(size: usize, sample_size: u64) -> i64 {
    let s = (if size > 0 { size } else { 1 }) as f64;
    let r = sample_size as f64;
    let p = 1.0 - (-s / r).exp();
    (1.0 / p) as i64
}

static HEAP_TRACKER: GilCell<Option<HeapTracker>> = GilCell::new(None);

pub(crate) fn memalloc_heap_postfork_child(_py: Python<'_>) {
    unsafe {
        HEAP_TRACKER.with(|instance| {
            if let Some(tracker) = instance {
                tracker.postfork_child();
            }
        });
    }
}

#[cfg(debug_assertions)]
static UNTRACKED_FREES: AtomicBool = AtomicBool::new(false);

#[cfg(debug_assertions)]
pub(crate) fn note_untracked_free() {
    UNTRACKED_FREES.store(true, Ordering::Relaxed);
}

#[must_use]
pub(crate) fn memalloc_heap_tracker_init_no_cpython(_py: Python<'_>, sample_size: u32) -> bool {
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

pub(crate) fn memalloc_heap_tracker_deinit_no_cpython(_py: Python<'_>) {
    let old_instance = unsafe { HEAP_TRACKER.with(Option::take) };
    drop(old_instance);
}

pub(crate) fn memalloc_heap_no_cpython(_py: Python<'_>) {
    unsafe {
        HEAP_TRACKER.with(|instance| {
            if let Some(tracker) = instance {
                tracker.export_heap_no_cpython();
            }
        });
    }
}

pub(crate) fn memalloc_heap_count_bytes_no_sampling(_py: Python<'_>, probe: impl FnOnce()) -> u64 {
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

#[cfg(all(test, Py_3_12, not(miri)))]
pub(crate) fn memalloc_heap_is_tracked(_py: Python<'_>, ptr: *mut c_void) -> bool {
    unsafe {
        HEAP_TRACKER.with(|instance| {
            instance
                .as_ref()
                .is_some_and(|tracker| tracker.tracked(ptr as usize).is_some())
        })
    }
}

#[inline(always)]
pub(crate) unsafe fn memalloc_heap_untrack_no_cpython(ptr: *mut c_void) {
    unsafe {
        HEAP_TRACKER.with(|instance| {
            if let Some(tracker) = instance {
                tracker.untrack_no_cpython(ptr as usize);
            }
        });
    }
}

#[inline(always)]
pub(crate) unsafe fn memalloc_heap_track(
    max_nframe: u16,
    ptr: *mut c_void,
    size: usize,
    domain: PyMemAllocatorDomain,
) {
    let Some(allocated_memory_val) = (unsafe {
        HEAP_TRACKER.with(|instance| instance.as_mut()?.should_sample_no_cpython(size))
    }) else {
        return;
    };

    unsafe {
        memalloc_heap_track_sampled(max_nframe, ptr, size, domain, allocated_memory_val);
    }
}

#[cold]
#[inline(never)]
unsafe fn memalloc_heap_track_sampled(
    max_nframe: u16,
    ptr: *mut c_void,
    size: usize,
    domain: PyMemAllocatorDomain,
    allocated_memory_val: u64,
) {
    let tstate = unsafe { pyo3::ffi::compat::PyThreadState_GetUnchecked() };
    if tstate.is_null() {
        return;
    }

    let Some(_guard) = ReentrantGuard::acquire() else {
        return;
    };

    let weighted_size = allocated_memory_val as usize;

    let Some(pooled) =
        (unsafe { HEAP_TRACKER.with(|instance| Some(instance.as_mut()?.pool_get_no_cpython())) })
    else {
        return;
    };

    let mut tb =
        unsafe { with_alloc_data(pooled, size, weighted_size, max_nframe, domain, tstate) };

    tb.sample.export_sample();
    tb.sample.reset_alloc();

    unsafe {
        HEAP_TRACKER.with(|instance| {
            let Some(tracker) = instance else {
                return;
            };
            let heap_count = heap_count(size, tracker.get_sample_size());
            tb.sample.push_heap(weighted_size, heap_count as usize);
            tracker.add_sample_no_cpython(ptr as usize, tb);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::traceback::SampleValues;
    use super::*;

    fn traceback(id: usize) -> Box<Traceback> {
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

    #[test]
    #[cfg_attr(miri, ignore = "Miri perturbs the results of ln()")]
    fn samples_once_the_allocated_bytes_reach_the_target() {
        let mut tracker = HeapTracker::new(1024);
        for round in 0..6 {
            let threshold = tracker.current_sample_size;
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
            assert_eq!(tracker.should_sample_no_cpython(0), Some(allocated));
            let mut rng = tracker.rng.clone();
            tracker.add_sample_no_cpython(round, traceback(round));
            assert_eq!(tracker.allocated_memory, 0);
            assert_eq!(
                tracker.current_sample_size,
                u64::from(next_sample_size_no_cpython(&mut rng, 1024))
            );
        }
        assert_eq!(tracker.allocs_m.len(), 6);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri perturbs the results of ln()")]
    fn sample_size_zero_samples_almost_everything() {
        let mut tracker = HeapTracker::new(0);
        for index in 1..12 {
            assert_eq!(tracker.should_sample_no_cpython(8), Some(8));
            let mut rng = tracker.rng.clone();
            tracker.add_sample_no_cpython(index, traceback(index));
            assert_eq!(
                tracker.current_sample_size,
                u64::from(next_sample_size_no_cpython(&mut rng, 0))
            );
        }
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
        tracker.allocated_memory = 5;
        assert_eq!(tracker.should_sample_no_cpython(usize::MAX >> 1), None);
        assert_eq!(tracker.allocated_memory, 0);
        assert_eq!(
            tracker.current_sample_size,
            u64::from(next_sample_size_no_cpython(&mut rng, 1))
        );
        tracker.current_sample_size = 100;
        assert_eq!(tracker.should_sample_no_cpython(1), None);
        assert_eq!(
            (tracker.allocated_memory, tracker.current_sample_size),
            (1, 100)
        );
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
        tracker.untrack_no_cpython(8);
        assert!(tracker.pool.is_empty());
        assert_eq!(tracker.allocs_m.len(), count);

        tracker.untrack_no_cpython(16);
        assert!(tracker.tracked(16).is_none());
        assert_eq!(tracker.pool.len(), 1);
        assert_eq!(values(&tracker.pool[0]), (0, 0, 0, 0));
        tracker.untrack_no_cpython(16);
        assert_eq!(tracker.pool.len(), 1);

        for ptr in 0..count {
            tracker.untrack_no_cpython(ptr * 16);
        }
        assert!(tracker.allocs_m.is_empty());
        assert_eq!(tracker.pool.len(), POOL_CAPACITY);

        let last: *const Traceback = &*tracker.pool[POOL_CAPACITY - 1];
        let tb = tracker.pool_get_no_cpython().unwrap();
        assert!(std::ptr::eq(&*tb, last));
        assert_eq!(tracker.pool.len(), POOL_CAPACITY - 1);
    }

    #[test]
    fn retracking_an_address_replaces_its_traceback() {
        let mut tracker = HeapTracker::new(1);
        tracker.add_sample_no_cpython(0x1000, traceback(1));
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
        let mut tracker = HeapTracker::new(1024);
        assert_eq!(tracker.should_sample_no_cpython(10), None);
        let state = tracker.suspend_sampling_no_cpython();
        assert_eq!(tracker.should_sample_no_cpython(usize::MAX >> 1), None);
        assert_eq!(tracker.should_sample_no_cpython(64), None);
        assert_eq!(
            tracker.resume_sampling_no_cpython(state),
            (usize::MAX >> 1) as u64 + 64
        );
        assert_eq!(tracker.current_sample_size, 77);
        assert_eq!(tracker.should_sample_no_cpython(66), None);
        assert_eq!(tracker.should_sample_no_cpython(1), Some(77));
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri perturbs the results of ln()")]
    fn postfork_child_clears_the_state_and_keeps_drawing() {
        let mut tracker = HeapTracker::new(1024);
        for ptr in 0..5 {
            tracker.add_sample_no_cpython(ptr, traceback(ptr));
        }
        for ptr in 0..2 {
            tracker.untrack_no_cpython(ptr);
        }
        tracker.allocated_memory = 17;
        assert_eq!((tracker.allocs_m.len(), tracker.pool.len()), (3, 2));

        let mut rng = tracker.rng.clone();
        tracker.postfork_child();
        assert!(tracker.allocs_m.is_empty());
        assert_eq!(tracker.allocs_m.capacity(), 0);
        assert!(tracker.pool.is_empty());
        assert_eq!(tracker.allocated_memory, 0);
        assert_eq!(
            tracker.current_sample_size,
            u64::from(next_sample_size_no_cpython(&mut rng, 1024))
        );
        assert_eq!(tracker.get_sample_size(), 1024);
    }
}
