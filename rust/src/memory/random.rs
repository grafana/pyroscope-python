#[derive(Clone, Debug)]
pub(crate) struct MinstdRand {
    x: u64,
}

impl MinstdRand {
    const MULTIPLIER: u64 = 48271;
    const INCREMENT: u64 = 0;
    const MODULUS: u64 = 2147483647;
    pub(crate) const MIN: u64 = if Self::INCREMENT == 0 { 1 } else { 0 };
    pub(crate) const MAX: u64 = Self::MODULUS - 1;

    pub(crate) fn new(seed: u64) -> Self {
        let x = seed % Self::MODULUS;
        if Self::INCREMENT % Self::MODULUS == 0 && x == 0 {
            Self { x: 1 }
        } else {
            Self { x }
        }
    }

    pub(crate) fn next(&mut self) -> u64 {
        self.x = (Self::MULTIPLIER * self.x + Self::INCREMENT) % Self::MODULUS;
        self.x
    }
}

const _: () = assert!(
    MinstdRand::MULTIPLIER
        .checked_mul(MinstdRand::MODULUS - 1)
        .is_some()
);

const CANONICAL_BITS: u64 = {
    let digits = f64::MANTISSA_DIGITS as u64;
    if digits < 53 { digits } else { 53 }
};

const RANGE: u64 = MinstdRand::MAX - MinstdRand::MIN + 1;

const RANGE_F64: f64 = RANGE as f64;
const _: () = assert!(RANGE < 1 << f64::MANTISSA_DIGITS);

const LOG2_RANGE: u64 = RANGE.ilog2() as u64;
const _: () = assert!(!RANGE.is_power_of_two());

const CANONICAL_DRAWS: u64 = {
    let draws = CANONICAL_BITS.div_ceil(LOG2_RANGE);
    if draws > 1 { draws } else { 1 }
};
const _: () = assert!(CANONICAL_DRAWS == 2);

pub(crate) fn generate_canonical(mut draw: impl FnMut() -> u64) -> f64 {
    const _: () = assert!(RANGE.checked_mul(RANGE).is_some());
    let mut sum = 0.0_f64;
    let mut tmp = 1.0_f64;
    for _ in 0..CANONICAL_DRAWS {
        sum += (draw() - MinstdRand::MIN) as f64 * tmp;
        tmp *= RANGE_F64;
    }
    let ret = sum / tmp;
    if ret >= 1.0 {
        return 1.0_f64.next_down();
    }
    ret
}

pub(crate) struct ExponentialDistribution {
    lambda: f64,
}

impl ExponentialDistribution {
    pub(crate) fn new(lambda: f64) -> Self {
        debug_assert!(lambda > 0.0);
        Self { lambda }
    }

    pub(crate) fn sample(&self, draw: impl FnMut() -> u64) -> f64 {
        let u = generate_canonical(draw);
        -(1.0 - u).ln() / self.lambda
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minstd_rand_matches_the_standard() {
        assert_eq!((MinstdRand::MIN, MinstdRand::MAX), (1, 2147483646));
        let first = |seed| MinstdRand::new(seed).next();
        assert_eq!(first(0), MinstdRand::MULTIPLIER);
        assert_eq!(first(2147483647), MinstdRand::MULTIPLIER);
        assert_eq!(first(2 * 2147483647), MinstdRand::MULTIPLIER);
        let mut rng = MinstdRand::new(1);
        let last = (0..10000).map(|_| rng.next()).last();
        assert_eq!(last, Some(399268537));
    }

    #[test]
    fn generate_canonical_replaces_one_with_the_largest_double_below_it() {
        let max = (MinstdRand::MAX - MinstdRand::MIN) as f64;
        assert_eq!((max + max * RANGE_F64) / (RANGE_F64 * RANGE_F64), 1.0);
        let got = generate_canonical(|| MinstdRand::MAX);
        assert_eq!(got, 1.0_f64.next_down());
        assert_eq!(got.to_bits(), 0x3fefffffffffffff);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri perturbs the results of ln()")]
    fn exponential_distribution_at_the_ends_of_the_canonical_range() {
        let dist = ExponentialDistribution::new(1.0);
        let draw = dist.sample(|| MinstdRand::MIN);
        assert_eq!(draw, 0.0);
        assert!(draw.is_sign_negative());
        let draw = dist.sample(|| MinstdRand::MAX);
        assert!((draw - 53.0 * std::f64::consts::LN_2).abs() < 1e-12);
        let dist = ExponentialDistribution::new(1.0 / 1024.0);
        assert_eq!(dist.sample(|| MinstdRand::MAX), draw * 1024.0);
    }
}
