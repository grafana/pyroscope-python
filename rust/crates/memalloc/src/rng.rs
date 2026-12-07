//! The heap tracker's sampling-interval draws.
//!
//! Upstream draws with libstdc++'s `std::minstd_rand` and
//! `std::exponential_distribution<double>`. This is a bit-exact port of both, so a build with the
//! same seed samples the same allocations as the C++ implementation did on Linux.

/// `std::minstd_rand`: `x = x * 48271 mod (2^31 - 1)`. All state lives in the object, so it is
/// fork-safe, unlike `rand()`.
pub(crate) struct MinstdRand {
    state: u32,
}

const MULTIPLIER: u64 = 48271;
const MODULUS: u64 = (1 << 31) - 1;
const MIN: u32 = 1;
const MAX: u32 = MODULUS as u32 - 1;

impl MinstdRand {
    /// `linear_congruential_engine::seed`: a seed congruent to zero becomes 1.
    pub(crate) fn new(seed: u32) -> Self {
        let state = (u64::from(seed) % MODULUS) as u32;
        Self {
            state: if state == 0 { 1 } else { state },
        }
    }

    fn next(&mut self) -> u32 {
        self.state = ((u64::from(self.state) * MULTIPLIER) % MODULUS) as u32;
        self.state
    }

    /// libstdc++'s `std::generate_canonical<double, 53>`: `ceil(53 / floor(log2(R)))` = 2 draws
    /// for the engine's range `R = 2^31 - 2`, combined in base `R`, clamped below 1.
    fn canonical(&mut self) -> f64 {
        const RANGE: f64 = (MAX - MIN) as f64 + 1.0;
        let mut sum = 0.0f64;
        let mut scale = 1.0f64;
        for _ in 0..2 {
            sum += f64::from(self.next() - MIN) * scale;
            scale *= RANGE;
        }
        let value = sum / scale;
        if value >= 1.0 {
            1.0f64.next_down()
        } else {
            value
        }
    }

    /// `std::exponential_distribution<double>(lambda)(*this)`: `-log(1 - u) / lambda`.
    pub(crate) fn exponential(&mut self, lambda: f64) -> f64 {
        -(1.0 - self.canonical()).ln() / lambda
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bits printed by `std::minstd_rand rng(seed); std::exponential_distribution<double>
    /// dist(1.0 / (sample_size + 1.0));` compiled with g++ 13 (libstdc++), six draws each,
    /// seeded the way `HeapTracker::new` seeds. Not under Miri, which perturbs `ln` results.
    #[cfg(not(miri))]
    #[test]
    fn matches_libstdcxx_draws() {
        let cases: [(u32, [u64; 6]); 4] = [
            (
                524288,
                [
                    0x4115b77a5b0a8c16,
                    0x40e90e2adde90f7c,
                    0x40e2e0f1f6acfd33,
                    0x40c698d83d993784,
                    0x41211523323877b2,
                    0x412411cb1b82ed6e,
                ],
            ),
            (
                0,
                [
                    0x3fe84ead5bd5eb08,
                    0x40037c1d1869c28e,
                    0x3fdb78e59464e0d7,
                    0x400ad7bc47925bce,
                    0x3fa2df42128b4b01,
                    0x3fd771eff802f246,
                ],
            ),
            (
                u32::MAX,
                [
                    0x41b6bff771332e2f,
                    0x4201c6b84f2d6b4c,
                    0x41caec5bed4d9fdd,
                    0x41e03d8951814ce0,
                    0x41f5c55350eaebfc,
                    0x41ea4cbc53da359a,
                ],
            ),
            (
                1,
                [
                    0x3fc6bff771332e2f,
                    0x4011c6b84f2d6b4c,
                    0x3fdaec5bed4d9fdd,
                    0x3ff03d8951814ce0,
                    0x4005c55350eaebfc,
                    0x3ffa4cbc53da359a,
                ],
            ),
        ];
        for (sample_size, expected) in cases {
            let mut rng = MinstdRand::new(crate::heap::seed(sample_size));
            let lambda = 1.0 / (f64::from(sample_size) + 1.0);
            for (i, bits) in expected.into_iter().enumerate() {
                let draw = rng.exponential(lambda);
                assert_eq!(
                    draw.to_bits(),
                    bits,
                    "sample_size {sample_size}, draw {i}: {draw} != {}",
                    f64::from_bits(bits)
                );
            }
        }
    }

    #[test]
    fn seeds_congruent_to_zero_become_one() {
        assert_eq!(MinstdRand::new(0).state, 1);
        assert_eq!(MinstdRand::new(MODULUS as u32).state, 1);
        assert_eq!(
            MinstdRand::new(u32::MAX).state,
            (u32::MAX as u64 % MODULUS) as u32
        );
    }

    #[test]
    fn canonical_stays_in_unit_interval() {
        let mut rng = MinstdRand::new(12345);
        for _ in 0..if cfg!(miri) { 1_000 } else { 100_000 } {
            let u = rng.canonical();
            assert!((0.0..1.0).contains(&u), "{u}");
        }
    }
}
