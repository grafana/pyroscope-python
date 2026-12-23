//! Decides which allocations to sample.
//!
//! Every allocated byte has the same chance of being sampled, one in `interval` on average. The
//! gaps between sampled bytes then follow an exponential distribution with that mean. The
//! sampler draws a gap, counts allocated bytes against it, and samples the allocation that uses
//! it up.
//!
//! The weight of a sample is the number of bytes allocated since the previous one, itself
//! included. Weights add up to the bytes allocated, and an allocation much larger than the
//! interval is sampled every time with about its own size.
//!
//! TCMalloc draws samples in the same way, but its weights are more precise:
//! https://github.com/google/tcmalloc/blob/master/docs/sampling.md. Here, as in the C++ profiler
//! this is derived from, the weight of a large allocation also includes small ones made before
//! it, possibly by other stacks. Only the sum over everything that was allocated is exact. If the
//! small ones are freed, the bytes in use of allocations about as large as the interval come out
//! up to 30% too high.

pub struct Sampler {
    /// Mean gap between samples, in bytes.
    mean: f64,
    random: SplitMix64,
    /// The gap drawn after the last sample.
    gap: i64,
    /// What is left of it.
    remaining: i64,
}

impl Sampler {
    pub fn new(interval: u64) -> Self {
        let mut sampler = Self {
            // An interval of 0 samples every allocation but the smallest.
            mean: interval as f64 + 1.0,
            // Every process has the same seed, as in the C++ profiler.
            random: SplitMix64(interval),
            gap: 0,
            remaining: 0,
        };
        sampler.draw();
        sampler
    }

    /// Counts an allocation. Returns the sample's weight in bytes if it has to be sampled.
    #[inline]
    pub fn allocated(&mut self, size: usize) -> Option<i64> {
        // CPython refuses sizes above isize::MAX, and `remaining` is not negative here.
        self.remaining -= size as i64;
        if self.remaining > 0 {
            return None;
        }
        let weight = self.gap - self.remaining;
        self.draw();
        Some(weight)
    }

    #[cold]
    fn draw(&mut self) {
        // Inverse transform sampling. The cast saturates.
        let gap = -(1.0 - self.random.unit()).ln() * self.mean;
        self.gap = gap as i64;
        self.remaining = self.gap;
    }
}

/// https://prng.di.unimi.it/splitmix64.c
struct SplitMix64(u64);

impl SplitMix64 {
    /// A number in [0, 1).
    fn unit(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        (z >> 11) as f64 / (1u64 << 53) as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weights_add_up_to_the_allocated_bytes() {
        let mut sampler = Sampler::new(1000);
        let sizes = [16, 0, 48, 5000, 512, 1, 100_000];
        let mut allocated = 0;
        let mut weights = 0;
        for size in sizes.into_iter().cycle().take(7000) {
            allocated += size as i64;
            weights += sampler.allocated(size).unwrap_or(0);
            assert_eq!(weights + sampler.gap - sampler.remaining, allocated);
        }
        assert!(weights > allocated / 2);
    }

    #[test]
    fn small_allocations_are_sampled_once_per_interval_on_average() {
        let mut sampler = Sampler::new(1024);
        let samples = (0..100_000)
            .filter(|_| sampler.allocated(16).is_some())
            .count();
        // 1.6 MB at one sample per KiB. Rounding a gap up to whole allocations adds half of one.
        // The standard deviation is about 39.
        let expected = 1_600_000 / (1024 + 8);
        assert!(samples.abs_diff(expected) < 200, "{samples} of {expected}");
    }

    #[test]
    fn gaps_are_exponential() {
        let mut sampler = Sampler::new(10_000);
        let mut gaps = Vec::new();
        for _ in 0..5_000 {
            sampler.draw();
            gaps.push(sampler.gap);
        }
        // The share of gaps longer than x is exp(-x / mean), within 5 standard deviations.
        for (x, share) in [(1_000, 0.905), (10_000, 0.368), (30_000, 0.050)] {
            let longer = gaps.iter().filter(|gap| **gap > x).count() as f64 / 5_000.0;
            assert!((longer - share).abs() < 0.035, "{x}: {longer} of {share}");
        }
    }

    #[test]
    fn extreme_intervals_and_sizes_do_not_overflow() {
        let mut sampler = Sampler::new(0);
        assert!((0..1000).all(|_| sampler.allocated(64).is_some()));
        for interval in [0, 1 << 20, u64::MAX] {
            let mut sampler = Sampler::new(interval);
            for _ in 0..1000 {
                assert!(sampler.gap >= 0);
                assert_eq!(sampler.allocated(isize::MAX as usize), Some(i64::MAX));
            }
        }
    }
}
