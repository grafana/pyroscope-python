//! Profiler state: which allocations were sampled, and what each stack allocated.

use crate::Config;
use crate::sampler::Sampler;
use hashbrown::HashMap;
use hashbrown::hash_map::{Entry, EntryRef};
use pyo3::Python;
use pyo3::ffi::compat::PyThreadState_GetUnchecked;
use pyroscope_pprof::proto::Profile;
use pyroscope_pprof::{MemoryProfile, PProfBuilder, ResolvedFrame, StringTable, TimeRange};
use pyroscope_python_resolve::{Lines, PYO3Types, Resolver};
use pyroscope_python_unwind::memory::Direct;
use pyroscope_python_unwind::{Error, Frame, walk};
use std::sync::Arc;

/// The most samples to keep. While there are that many, no allocation is sampled.
const MAX_LIVE: usize = u16::MAX as usize;

const UNKNOWN: &str = "<unknown>";

/// Innermost frame first, with indices into [`Profiler::strings`]. Live allocations with the
/// same stack share it.
type Stack = Arc<[ResolvedFrame]>;

/// Estimated from the samples: a sample stands for the allocations around it, which need not be
/// a whole number.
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
    stack: Vec<ResolvedFrame>,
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
                    let frame = self
                        .resolver
                        .resolve_frame(memory, frame, &mut self.strings);
                    self.stack.push(frame.unwrap_or_else(|_| {
                        ResolvedFrame::new(&mut self.strings, UNKNOWN, UNKNOWN, 0)
                    }));
                }
                if !walked.truncated {
                    return;
                }
                ("<truncated>", "<truncated>")
            }
            Err(Error::NoThreadState) => ("<no thread state>", UNKNOWN),
            Err(Error::EmptyStack) => ("<no Python frames>", UNKNOWN),
            Err(_) => (UNKNOWN, UNKNOWN),
        };
        let marker = ResolvedFrame::new(&mut self.strings, name, filename, 0);
        self.stack.push(marker);
    }

    /// Accounts for a sample whose stack is in `self.stack`.
    fn record(&mut self, address: usize, size: usize, weight: i64) {
        // An empty allocation takes memory too.
        let size = size.max(1) as f64;
        let mut stack = match self.stacks.entry_ref(self.stack.as_slice()) {
            EntryRef::Occupied(entry) => entry,
            EntryRef::Vacant(entry) => entry
                .insert_entry_with_key(Stack::from(self.stack.as_slice()), StackUsage::default()),
        };
        stack.get_mut().allocated.add(Usage {
            objects: weight as f64 / size,
            bytes: weight,
        });
        // The chance that an allocation of this size is sampled. A sampled one stands for one over
        // that many live allocations. A division by 0 would give 1 too, but set the thread's
        // floating-point error flag, which numpy reports as an error of its caller.
        let chance = match self.config.interval {
            0 => 1.0,
            interval => -(-size / interval as f64).exp_m1(),
        };
        self.live.insert(
            address,
            LiveAllocation {
                stack: Arc::clone(stack.key()),
                usage: Usage {
                    objects: 1.0 / chance,
                    bytes: weight,
                },
            },
        );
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
            builder.add_sample(
                stack.iter().cloned(),
                [
                    allocated.objects.round() as i64,
                    allocated.bytes,
                    in_use.objects.round() as i64,
                    in_use.bytes,
                ],
            );
        }
        Some(builder.into_profile(self.strings))
    }
}
