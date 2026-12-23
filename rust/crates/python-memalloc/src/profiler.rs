//! Profiler state: which allocations were sampled, and what each stack allocated.

use crate::Config;
use crate::sampler::Sampler;
use hashbrown::HashMap;
use hashbrown::hash_map::{Entry, EntryRef};
use pyo3::Python;
use pyo3::ffi::compat::PyThreadState_GetUnchecked;
use pyroscope_pprof::ffi::{FFIFrame, FFISampleValues};
use pyroscope_pprof::proto::Profile;
use pyroscope_pprof::{MemoryProfile, PProfBuilder, StringTable, TimeRange};
use pyroscope_python_resolve::{Lines, PYO3Types, Resolver};
use pyroscope_python_unwind::memory::Direct;
use pyroscope_python_unwind::{Error, Frame, walk};
use std::sync::Arc;

/// The most samples to keep. While there are that many, no allocation is sampled.
const MAX_LIVE: usize = u16::MAX as usize;

const UNKNOWN: &str = "<unknown>";

/// Innermost frame first, with indices into [`Profiler::strings`]. Live allocations with the
/// same stack share it.
type Stack = Arc<[FFIFrame]>;

/// Estimated from the samples. The number of objects that a sample stands for need not be whole.
#[derive(Clone, Copy, Default)]
struct Usage {
    objects: f64,
    bytes: i64,
}

impl Usage {
    fn add(&mut self, other: Usage) {
        self.objects += other.objects;
        self.bytes += other.bytes;
    }
}

struct LiveAllocation {
    stack: Stack,
    usage: Usage,
}

#[derive(Default)]
struct StackUsage {
    allocated: Usage,
    in_use: Usage,
}

pub struct Profiler {
    config: Config,
    sampler: Sampler,
    /// The sampled allocations that are not freed yet, by address.
    live: HashMap<usize, LiveAllocation>,
    /// What was allocated since the last snapshot. `in_use` is filled in by the snapshot.
    stacks: HashMap<Stack, StackUsage>,
    /// Grows until the profiler stops: live allocations keep indices into it.
    strings: StringTable,
    resolver: Resolver<PYO3Types>,
    /// Storage for the unwinder, as long as the frame limit.
    frames: Vec<Frame>,
    /// The stack of the sample that is being recorded.
    stack: Vec<FFIFrame>,
}

impl Profiler {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            sampler: Sampler::new(config.interval),
            live: HashMap::new(),
            stacks: HashMap::new(),
            strings: StringTable::new(),
            resolver: Resolver::new(Lines::LastInstruction),
            frames: vec![Frame::default(); config.max_frames.into()],
            stack: Vec::new(),
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    #[inline]
    pub fn allocated(&mut self, py: Python<'_>, address: usize, size: usize) {
        if let Some(weight) = self.sampler.allocated(size) {
            self.sample(py, address, size, weight);
        }
    }

    #[inline]
    pub fn freed(&mut self, address: usize) {
        // Few allocations are sampled. This keeps their removal out of the hooks.
        if self.live.contains_key(&address) {
            self.forget(address);
        }
    }

    #[cold]
    fn forget(&mut self, address: usize) {
        self.live.remove(&address);
    }

    #[cold]
    fn sample(&mut self, py: Python<'_>, address: usize, size: usize, weight: i64) {
        if self.live.len() == MAX_LIVE {
            return;
        }
        self.capture(py);
        self.record(address, size, weight);
    }

    /// Writes the calling thread's stack to `self.stack`. A marker replaces what is missing, so
    /// there is always at least one frame.
    fn capture(&mut self, _attached: Python<'_>) {
        self.stack.clear();
        // SAFETY: the thread is attached.
        let thread = unsafe { PyThreadState_GetUnchecked() };
        // SAFETY: only for this thread's state and frames, and the objects they refer to. The
        // thread is inside of a call made by its innermost frame, so they stay alive and
        // unchanged until this function returns.
        let memory = unsafe { Direct::new() };
        let (name, filename) = match walk(memory, thread as usize, &mut self.frames) {
            Ok(walked) => {
                for frame in walked.frames {
                    let mut frame = self
                        .resolver
                        .resolve_frame(memory, frame, &mut self.strings)
                        .unwrap_or_else(|_| marker(&mut self.strings, UNKNOWN, UNKNOWN));
                    // An unknown line is -1.
                    frame.line = frame.line.max(0);
                    self.stack.push(frame);
                }
                if !walked.truncated {
                    return;
                }
                ("<truncated>", "<truncated>")
            }
            Err(Error::EmptyStack) => ("<no Python frames>", UNKNOWN),
            Err(_) => (UNKNOWN, UNKNOWN),
        };
        self.stack.push(marker(&mut self.strings, name, filename));
    }

    /// Accounts for a sample whose stack is in `self.stack`.
    fn record(&mut self, address: usize, size: usize, weight: i64) {
        // The chance that an allocation of this size is sampled. An empty one takes memory too. A
        // division by 0 would give 1 too, but set the thread's floating-point error flag, which
        // numpy reports as an error of its caller.
        let chance = match self.config.interval {
            0 => 1.0,
            interval => -(-(size.max(1) as f64) / interval as f64).exp_m1(),
        };
        // A sampled allocation stands for one over that many of its size.
        let usage = Usage {
            objects: 1.0 / chance,
            bytes: weight,
        };
        let mut stack = match self.stacks.entry_ref(self.stack.as_slice()) {
            EntryRef::Occupied(entry) => entry,
            EntryRef::Vacant(entry) => entry
                .insert_entry_with_key(Stack::from(self.stack.as_slice()), StackUsage::default()),
        };
        stack.get_mut().allocated.add(usage);
        let stack = Arc::clone(stack.key());
        self.live.insert(address, LiveAllocation { stack, usage });
    }

    /// Takes what was allocated since the last snapshot and copies what is in use now.
    pub fn snapshot(&mut self) -> Snapshot {
        let mut stacks = std::mem::take(&mut self.stacks);
        for allocation in self.live.values_mut() {
            let mut stack = match stacks.entry(Arc::clone(&allocation.stack)) {
                Entry::Occupied(entry) => entry,
                Entry::Vacant(entry) => entry.insert_entry(StackUsage::default()),
            };
            stack.get_mut().in_use.add(allocation.usage);
            // Allocations from before and after the last snapshot start to share their stack.
            allocation.stack = Arc::clone(stack.key());
        }
        Snapshot {
            interval: self.config.interval,
            stacks,
            strings: self.strings.clone(),
        }
    }
}

/// A frame that stands for what is missing.
fn marker(strings: &mut StringTable, name: &str, filename: &str) -> FFIFrame {
    FFIFrame {
        function_name: (&strings.add(name)).into(),
        file_name: (&strings.add(filename)).into(),
        line: 0,
    }
}

/// One profile's data. Building the profile needs no access to Python.
pub struct Snapshot {
    interval: u64,
    stacks: HashMap<Stack, StackUsage>,
    strings: StringTable,
}

impl Snapshot {
    /// Returns `None` if there are no samples.
    pub fn into_profile(mut self, time_range: &TimeRange) -> Option<Profile> {
        if self.stacks.is_empty() {
            return None;
        }
        let mut builder = PProfBuilder::<MemoryProfile>::new();
        builder.set_time_range(time_range);
        builder.set_profile_type(&mut self.strings, self.interval);
        for (stack, StackUsage { allocated, in_use }) in self.stacks {
            builder.add_ffi_sample(
                &stack,
                &FFISampleValues {
                    alloc_count: allocated.objects.round() as usize,
                    alloc_space: allocated.bytes as usize,
                    heap_count: in_use.objects.round() as usize,
                    heap_space: in_use.bytes as usize,
                },
            );
        }
        Some(builder.into_profile(self.strings))
    }
}
