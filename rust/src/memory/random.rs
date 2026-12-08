//! The pieces of libstdc++'s `<random>` that dd's heap sampler uses, ported so
//! that the sampling targets are the ones dd draws.
//!
//! dd's `heap_tracker_t` (`_memalloc_heap.cpp`) draws every sampling target
//! with
//!
//! ```c++
//! std::exponential_distribution<double> dist(1.0 / (static_cast<double>(sample_size) + 1.0));
//! double draw = dist(rng); // rng: std::minstd_rand
//! ```
//!
//! This module follows libstdc++'s implementation of those (GCC 13,
//! `bits/random.h` / `bits/random.tcc`), operation for operation:
//! [`MinstdRand`] is `std::minstd_rand`, [`generate_canonical`] is
//! `std::generate_canonical<double, 53>` (which the distribution's
//! `__detail::_Adaptor` calls), and [`ExponentialDistribution`] is
//! `std::exponential_distribution<double>`. The tests compare all three with
//! values printed by `scripts/tests/memalloc_heap_sampling.cpp`, compiled with
//! g++ against libstdc++.
//!
//! Two caveats, both below the resolution of the integer sampling targets the
//! heap tracker uses (the tests check that the targets are the same):
//!  - `ln` is the platform libm's `log`, as `std::log` is. Its last bit can
//!    differ between libm implementations.
//!  - Rust never fuses `a * b + c` into an FMA. GCC does by default for C++
//!    (`-ffp-contract=fast`) when the target has FMA (e.g. aarch64, or x86-64
//!    with `-march=native`), which changes the last bits of
//!    `generate_canonical`. The reference values are from x86-64 without FMA,
//!    like the x86-64 wheel builds.
//!
//! The C++ was built against libc++ on macOS (`rust/build.rs`), a different
//! `<random>` implementation; this port follows libstdc++ on every platform.

/// `std::minstd_rand`: `std::linear_congruential_engine<std::uint_fast32_t,
/// 48271, 0, 2147483647>`.
///
/// `uint_fast32_t` is 64 bits wide on LP64 glibc, so the state is a `u64`; the
/// values never exceed the modulus either way. libstdc++ computes
/// `(a * x + c) % m` in a type wide enough for `a * (m - 1) + c`, so this is
/// plain modular arithmetic.
#[derive(Clone, Debug)]
pub(crate) struct MinstdRand {
    x: u64,
}

impl MinstdRand {
    const MULTIPLIER: u64 = 48271;
    const INCREMENT: u64 = 0;
    const MODULUS: u64 = 2147483647;
    /// `min()`: `c == 0u ? 1u : 0u`.
    pub(crate) const MIN: u64 = if Self::INCREMENT == 0 { 1 } else { 0 };
    /// `max()`: `m - 1u`.
    pub(crate) const MAX: u64 = Self::MODULUS - 1;

    /// `linear_congruential_engine(result_type s)`, i.e. `seed(s)`: the state is
    /// `s mod m`, or 1 if that and `c mod m` are both 0 (a zero state would
    /// only ever produce zeros).
    pub(crate) fn new(seed: u64) -> Self {
        let x = seed % Self::MODULUS;
        if Self::INCREMENT % Self::MODULUS == 0 && x == 0 {
            Self { x: 1 }
        } else {
            Self { x }
        }
    }

    /// `operator()`: advance the state and return it.
    pub(crate) fn next(&mut self) -> u64 {
        self.x = (Self::MULTIPLIER * self.x + Self::INCREMENT) % Self::MODULUS;
        self.x
    }
}

// `a * (m - 1) + c` fits in a u64, as it does in libstdc++'s wide type.
const _: () = assert!(
    MinstdRand::MULTIPLIER
        .checked_mul(MinstdRand::MODULUS - 1)
        .is_some()
);

/// `__b`: the bits of randomness wanted, `min(numeric_limits<double>::digits,
/// 53)`.
const CANONICAL_BITS: u64 = {
    let digits = f64::MANTISSA_DIGITS as u64;
    if digits < 53 { digits } else { 53 }
};

/// The engine's range, `max() - min() + 1`.
const RANGE: u64 = MinstdRand::MAX - MinstdRand::MIN + 1;

/// `__r`, the range as a floating-point number. libstdc++ holds it in a `long
/// double`; it is exact in a double too.
const RANGE_F64: f64 = RANGE as f64;
const _: () = assert!(RANGE < 1 << f64::MANTISSA_DIGITS);

/// `__log2r`: libstdc++ computes `size_t(std::log(__r) / std::log(2.0L))` in
/// `long double`, i.e. `floor(log2(r))`. That is `ilog2(r)` here: `r` is not a
/// power of two, and log2(2147483646) = 30.9999999987 is much further from 31
/// than the error of the `long double` quotient.
const LOG2_RANGE: u64 = RANGE.ilog2() as u64;
const _: () = assert!(!RANGE.is_power_of_two());

/// `__m`: the number of engine draws per canonical number,
/// `max(1, (b + log2r - 1) / log2r)`, i.e. `max(1, ceil(b / log2r))`.
const CANONICAL_DRAWS: u64 = {
    let draws = CANONICAL_BITS.div_ceil(LOG2_RANGE);
    if draws > 1 { draws } else { 1 }
};
const _: () = assert!(CANONICAL_DRAWS == 2);

/// `std::generate_canonical<double, 53>`, for an engine with
/// [`MinstdRand`]'s range: `draw` returns the engine's next value, in
/// `MinstdRand::MIN..=MinstdRand::MAX`.
///
/// A uniform number in `[0, 1)`: [`CANONICAL_DRAWS`] engine values as the
/// digits of a base-`r` fraction, the first draw the least significant. The
/// sum is rounded to a double and can round up to 1, which libstdc++ replaces
/// with the largest double below 1.
///
/// libstdc++ multiplies the weight `__tmp` (a double) by `__r` (a `long
/// double`) in `long double`. Both products, `r` and `r * r` (62 bits), are
/// exact there (64-bit significand on x86-64, 113-bit on aarch64), so
/// rounding them to double once gives what the double multiplication below
/// gives.
pub(crate) fn generate_canonical(mut draw: impl FnMut() -> u64) -> f64 {
    // r * r < 2^64, so it fits in a 64-bit significand.
    const _: () = assert!(RANGE.checked_mul(RANGE).is_some());
    let mut sum = 0.0_f64;
    let mut tmp = 1.0_f64;
    for _ in 0..CANONICAL_DRAWS {
        sum += (draw() - MinstdRand::MIN) as f64 * tmp;
        tmp *= RANGE_F64;
    }
    let ret = sum / tmp;
    if ret >= 1.0 {
        // std::nextafter(1.0, 0.0)
        return 1.0_f64.next_down();
    }
    ret
}

/// `std::exponential_distribution<double>`. It keeps no state between draws,
/// so dd constructing one for every draw changes nothing.
pub(crate) struct ExponentialDistribution {
    lambda: f64,
}

impl ExponentialDistribution {
    /// `exponential_distribution(lambda)`; libstdc++ asserts `lambda > 0` in
    /// debug mode.
    pub(crate) fn new(lambda: f64) -> Self {
        debug_assert!(lambda > 0.0);
        Self { lambda }
    }

    /// `operator()(urng)`: `-log(1 - u) / lambda` for a canonical `u` from
    /// `draw` (see [`generate_canonical`]).
    pub(crate) fn sample(&self, draw: impl FnMut() -> u64) -> f64 {
        let u = generate_canonical(draw);
        -(1.0 - u).ln() / self.lambda
    }
}

#[cfg(test)]
mod tests {
    use super::super::sampling_reference::{CANONICAL, CANONICAL_FIXED, EXPONENTIAL, MINSTD};
    use super::*;

    /// dd's seed for a heap tracker's engine (`heap_tracker_t` constructor).
    fn dd_seed(sample_size: u32) -> u64 {
        (if sample_size != 0 {
            sample_size
        } else {
            0x9e3779b9
        })
        .into()
    }

    #[test]
    fn minstd_rand_matches_libstdcxx() {
        assert_eq!((MinstdRand::MIN, MinstdRand::MAX), (1, 2147483646));
        for (seed, expected) in MINSTD {
            let mut rng = MinstdRand::new(*seed);
            let got: Vec<u64> = (0..expected.len()).map(|_| rng.next()).collect();
            assert_eq!(got, expected, "seed {seed}");
        }
        // A seed that is 0 modulo m gives state 1, like seed 1 (and seed 0).
        let first = |seed| MinstdRand::new(seed).next();
        assert_eq!(first(0), MinstdRand::MULTIPLIER);
        assert_eq!(first(2147483647), MinstdRand::MULTIPLIER);
        assert_eq!(first(2 * 2147483647), MinstdRand::MULTIPLIER);
        // The 10000th output of a default-seeded (seed 1) minstd_rand, as
        // required by the C++ standard.
        let mut rng = MinstdRand::new(1);
        let last = (0..10000).map(|_| rng.next()).last();
        assert_eq!(last, Some(399268537));
    }

    #[test]
    fn generate_canonical_matches_libstdcxx() {
        assert_eq!(LOG2_RANGE, 30);
        for (seed, expected) in CANONICAL {
            let mut rng = MinstdRand::new(*seed);
            let got: Vec<u64> = (0..expected.len())
                .map(|_| generate_canonical(|| rng.next()).to_bits())
                .collect();
            assert_eq!(got, expected, "seed {seed}");
        }
        for (draws, expected) in CANONICAL_FIXED {
            let mut draws = draws.iter().copied();
            let got = generate_canonical(|| draws.next().unwrap());
            assert_eq!(draws.next(), None, "two draws per number");
            assert_eq!(got.to_bits(), *expected, "{got}");
            assert!((0.0..1.0).contains(&got));
        }
    }

    #[test]
    fn generate_canonical_replaces_one_with_the_largest_double_below_it() {
        // Two maximal draws make a sum that rounds to r * r, the weight, so
        // the quotient is exactly 1 before libstdc++'s fix-up.
        let max = (MinstdRand::MAX - MinstdRand::MIN) as f64;
        assert_eq!((max + max * RANGE_F64) / (RANGE_F64 * RANGE_F64), 1.0);
        let got = generate_canonical(|| MinstdRand::MAX);
        assert_eq!(got, 1.0_f64.next_down());
        assert_eq!(got.to_bits(), 0x3fefffffffffffff);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri perturbs the results of ln()")]
    fn exponential_distribution_matches_libstdcxx() {
        for (sample_size, expected) in EXPONENTIAL {
            let mut rng = MinstdRand::new(dd_seed(*sample_size));
            let dist = ExponentialDistribution::new(1.0 / (f64::from(*sample_size) + 1.0));
            for (index, expected) in expected.iter().enumerate() {
                let got = dist.sample(|| rng.next());
                let expected = f64::from_bits(*expected);
                // The same arithmetic; only libm's log() may differ in its
                // last bits from the one the reference ran with.
                assert!(
                    (got - expected).abs() <= expected * 4.0 * f64::EPSILON,
                    "sample size {sample_size}, draw {index}: {got} != {expected}"
                );
            }
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri perturbs the results of ln()")]
    fn exponential_distribution_at_the_ends_of_the_canonical_range() {
        let dist = ExponentialDistribution::new(1.0);
        // u = 0: -log(1) is -0.0, which dd's cast turns into a 0 target.
        let draw = dist.sample(|| MinstdRand::MIN);
        assert_eq!(draw, 0.0);
        assert!(draw.is_sign_negative());
        // The largest canonical number: -log(2^-53) = 53 ln 2, finite.
        let draw = dist.sample(|| MinstdRand::MAX);
        assert!((draw - 53.0 * std::f64::consts::LN_2).abs() < 1e-12);
        // The draw scales with 1 / lambda.
        let dist = ExponentialDistribution::new(1.0 / 1024.0);
        assert_eq!(dist.sample(|| MinstdRand::MAX), draw * 1024.0);
    }
}
