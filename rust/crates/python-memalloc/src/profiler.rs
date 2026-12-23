//! Profiler state: which allocations were sampled, and what each stack allocated.

use crate::Config;
use crate::frames;
use crate::sampler::Sampler;
use hashbrown::HashMap;
use hashbrown::hash_map::EntryRef;
use pyo3::Python;
use pyroscope_pprof::proto::Profile;
use pyroscope_pprof::{FunctionMirror, MemoryProfile, PProfBuilder, StringTable, TimeRange};
use std::sync::Arc;

/// Bounds the memory used by the profiler. No allocation is sampled beyond it.
const MAX_LIVE: usize = u16::MAX as usize;

/// Innermost frame first. Live allocations with the same stack share it.
type Stack = Arc<[Frame]>;

#[derive(Clone, PartialEq, Eq, Hash)]
struct Frame {
    /// Indexes [`Profiler::strings`].
    function: FunctionMirror,
    line: i32,
}

/// Estimated from the samples: a sample stands for the allocations around it.
#[derive(Clone, Copy, Default)]
struct Usage {
    objects: i64,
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
    /// Reused between samples.
    frames: Vec<Frame>,
}

impl Profiler {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            sampler: Sampler::new(config.interval),
            live: HashMap::new(),
            stacks: HashMap::new(),
            strings: StringTable::new(),
            frames: Vec::new(),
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
        self.frames.clear();
        frames::walk(py, self.config.max_frames.into(), |name, filename, line| {
            self.frames.push(Frame {
                function: FunctionMirror {
                    name: self.strings.add(name),
                    filename: self.strings.add(filename),
                },
                line,
            });
        });
        self.record(address, size, weight);
    }

    /// Accounts for a sample whose stack is in `self.frames`.
    fn record(&mut self, address: usize, size: usize, weight: i64) {
        let size = size.max(1) as i64;
        let mut stack = match self.stacks.entry_ref(self.frames.as_slice()) {
            EntryRef::Occupied(entry) => entry,
            EntryRef::Vacant(entry) => entry
                .insert_entry_with_key(Stack::from(self.frames.as_slice()), StackUsage::default()),
        };
        stack.get_mut().allocated.add(Usage {
            objects: weight / size,
            bytes: weight,
        });
        // One over the chance that a sampled byte falls into an allocation of this size.
        let chance = -(-(size as f64) / self.config.interval as f64).exp_m1();
        self.live.insert(
            address,
            LiveAllocation {
                stack: Arc::clone(stack.key()),
                usage: Usage {
                    objects: (1.0 / chance) as i64,
                    bytes: weight,
                },
            },
        );
    }

    /// Takes what was allocated since the last snapshot and copies what is in use now.
    pub fn snapshot(&mut self) -> Snapshot {
        let mut stacks = std::mem::take(&mut self.stacks);
        for allocation in self.live.values() {
            stacks
                .entry(Arc::clone(&allocation.stack))
                .or_default()
                .in_use
                .add(allocation.usage);
        }
        Snapshot {
            interval: self.config.interval,
            stacks,
            strings: self.strings.clone(),
        }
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
            let frames = stack.iter();
            builder.add_sample(
                frames.map(|frame| (frame.function.clone(), frame.line.into())),
                [
                    allocated.objects,
                    allocated.bytes,
                    in_use.objects,
                    in_use.bytes,
                ],
            );
        }
        Some(builder.into_profile(self.strings))
    }
}
