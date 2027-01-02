//! How certain some counts of good and bad outcomes make it that a true share lies below a line, or that one is better
//! than another. No model is asked for any of this.

use crate::tools::sha256;

/// How often it went well and how often not. An outcome can count half.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Counts {
    pub good: f64,
    pub bad: f64,
}

/// How often a judge says yes to what is good, and no to what is bad.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rates {
    pub accepts_good: f64,
    pub catches_bad: f64,
}

impl Rates {
    /// Of the owner and of code, whose word is the measure.
    pub const EXACT: Self = Self { accepts_good: 1.0, catches_bad: 1.0 };

    /// Of any other judge, as long as its own were not measured.
    pub const ASSUMED: Self = Self { accepts_good: 0.9, catches_bad: 0.8 };

    /// Otherwise its yes says as little as its no.
    pub fn is_better_than_chance(self) -> bool {
        self.accepts_good + self.catches_bad > 1.0 + 1e-9
    }

    /// Of several judges together, each with how many outcomes it has judged.
    pub fn together(judges: &[(Self, u32)]) -> Self {
        let all: f64 = judges.iter().map(|(_, count)| f64::from(*count)).sum();
        if all == 0.0 {
            return Self::EXACT;
        }
        let mean =
            |of: fn(&Self) -> f64| judges.iter().map(|(rates, count)| of(rates) * f64::from(*count)).sum::<f64>() / all;
        Self { accepts_good: mean(|rates| rates.accepts_good), catches_bad: mean(|rates| rates.catches_bad) }
    }
}

/// P(p < `line`) for p ~ Beta(1 + `good`, 1 + `bad`), so without any count each share is equally likely.
pub fn below(good: f64, bad: f64, line: f64) -> f64 {
    if line <= 0.0 {
        return 0.0;
    }
    if line >= 1.0 {
        return 1.0;
    }
    let (a, b) = (1.0 + good, 1.0 + bad);
    let front = (ln_gamma(a + b) - ln_gamma(a) - ln_gamma(b) + a * line.ln() + b * (-line).ln_1p()).exp();
    // The fraction converges fast only on this side of the mean. On the other one the shares of bad are looked at.
    let chance = if line < (a + 1.0) / (a + b + 2.0) {
        front * fraction(a, b, line) / a
    } else {
        1.0 - front * fraction(b, a, 1.0 - line) / b
    };
    chance.clamp(0.0, 1.0)
}

/// How likely the next ones, so many, would all be bad, if what these counts show is known of them and no more.
pub fn all_fail(next: u32, Counts { good, bad }: Counts) -> f64 {
    let sum = |good: f64, bad: f64| ln_gamma(1.0 + bad) - ln_gamma(2.0 + good + bad);
    (sum(good, bad + f64::from(next)) - sum(good, bad)).exp()
}

/// How likely at least `hits` of so many tries are if each one is a hit with this probability.
pub fn at_least(hits: u32, tries: u32, probability: f64) -> f64 {
    match hits {
        0 => 1.0,
        hits if hits > tries => 0.0,
        // One more hit would lie below the line: the same sum as that of the beta distribution.
        hits => below(f64::from(hits - 1), f64::from(tries - hits), probability),
    }
}

/// Up to which share the true one can lie with this certainty, if so many of the tries were hits. The whole if nothing is
/// known.
pub fn at_most(hits: u32, tries: u32, certainty: f64) -> f64 {
    if hits >= tries {
        return 1.0;
    }
    // At this share so few hits are just as unlikely as the certainty leaves room for.
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..30 {
        let share = f64::midpoint(low, high);
        if at_least(hits + 1, tries, share) < certainty { low = share } else { high = share }
    }
    high
}

/// P(`b` is better than `a`), by the normal approximation of both Beta distributions.
pub fn better(a: Counts, b: Counts) -> f64 {
    let (mean_a, variance_a) = moments(a);
    let (mean_b, variance_b) = moments(b);
    normal((mean_b - mean_a) / (variance_a + variance_b).sqrt())
}

/// The share of yes that a judge with these rates gives to something whose true share is `line`.
pub fn line_seen(line: f64, rates: Rates) -> f64 {
    line * rates.accepts_good + (1.0 - line) * (1.0 - rates.catches_bad)
}

/// Which of the others is most likely better than `current`, if one is with at least this certainty. One with fewer outcomes
/// than `fewest` is passed over: without any, it would seem better than whatever has failed, and nobody knows what it does.
pub fn best_instead(current: Counts, others: &[Counts], certainty: f64, fewest: u32) -> Option<usize> {
    let known = others.iter().enumerate().filter(|(_, other)| other.good + other.bad >= f64::from(fewest));
    let chances = known.map(|(place, other)| (place, better(current, *other)));
    chances.filter(|(_, chance)| *chance >= certainty).max_by(|(_, a), (_, b)| a.total_cmp(b)).map(|(place, _)| place)
}

/// Chance that gives the same again for the same seed, so that what was drawn can be looked into, and tests do not depend on
/// luck. Not for secrets.
#[derive(Debug, Clone)]
pub struct Random(u64);

impl Random {
    pub fn seeded(seed: &str) -> Self {
        Self(u64::from_str_radix(&sha256(seed.as_bytes())[..16], 16).unwrap_or_default())
    }

    /// Between 0 and 1, and neither of them. By SplitMix64.
    pub fn share(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mixed = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (((mixed ^ (mixed >> 31)) >> 11) as f64 + 0.5) / (1_u64 << 53) as f64
    }

    /// Puts them in an order in which each can come first.
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a share of a length is a place")]
    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for left in (2..=items.len()).rev() {
            items.swap(left - 1, ((self.share() * left as f64) as usize).min(left - 1));
        }
    }

    /// One draw from Beta(`a`, `b`).
    pub fn beta(&mut self, a: u32, b: u32) -> f64 {
        // A gamma distribution with a whole number is the time until so many events.
        let mut gamma = |events: u32| (0..events).map(|_| -self.share().ln()).sum::<f64>();
        let (good, bad) = (gamma(a), gamma(b));
        good / (good + bad)
    }
}

/// Mean and variance of Beta(1 + good, 1 + bad).
fn moments(counts: Counts) -> (f64, f64) {
    let (a, b) = (1.0 + counts.good, 1.0 + counts.bad);
    let mean = a / (a + b);
    (mean, mean * (1.0 - mean) / (a + b + 1.0))
}

/// The continued fraction of the incomplete beta function, by the method of Lentz (Numerical Recipes, 6.4).
fn fraction(a: f64, b: f64, x: f64) -> f64 {
    // It takes about as many steps as the root of the larger count. The end only keeps odd input from looping.
    const MOST_STEPS: u32 = 10_000;
    const CLOSE: f64 = 1e-15;
    let not_zero = |value: f64| if value.abs() < 1e-300 { 1e-300 } else { value };

    let mut c = 1.0;
    let mut d = 1.0 / not_zero(1.0 - (a + b) * x / (a + 1.0));
    let mut value = d;
    for step in 1..=MOST_STEPS {
        let m = f64::from(step);
        let even = m * (b - m) * x / ((a + 2.0 * m - 1.0) * (a + 2.0 * m));
        let odd = -(a + m) * (a + b + m) * x / ((a + 2.0 * m) * (a + 2.0 * m + 1.0));
        let mut change = 1.0;
        for term in [even, odd] {
            d = 1.0 / not_zero(1.0 + term * d);
            c = not_zero(1.0 + term / c);
            change = c * d;
            value *= change;
        }
        if (change - 1.0).abs() < CLOSE {
            break;
        }
    }
    value
}

/// The logarithm of the gamma function for x >= 1, by the approximation of Lanczos (g = 7, nine terms).
fn ln_gamma(x: f64) -> f64 {
    const FIRST: f64 = 0.999_999_999_999_809_9;
    const TERMS: [f64; 8] = [
        676.520_368_121_885_1,
        -1_259.139_216_722_402_8,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507_343_278_686_905,
        -0.138_571_095_265_720_12,
        9.984_369_578_019_572e-6,
        1.505_632_735_149_311_6e-7,
    ];
    let x = x - 1.0;
    let sum = TERMS.iter().zip(1..).fold(FIRST, |sum, (term, place)| sum + term / (x + f64::from(place)));
    let t = x + 7.5;
    0.5 * std::f64::consts::TAU.ln() + (x + 0.5) * t.ln() - t + sum.ln()
}

/// The standard normal distribution up to z, with an error under 1e-7 (Abramowitz and Stegun, 26.2.17).
fn normal(z: f64) -> f64 {
    const TERMS: [f64; 5] = [0.319_381_530, -0.356_563_782, 1.781_477_937, -1.821_255_978, 1.330_274_429];
    let t = 1.0 / (1.0 + 0.231_641_9 * z.abs());
    let sum = TERMS.iter().rev().fold(0.0, |sum, term| (sum + term) * t);
    let above = (-z * z / 2.0).exp() / std::f64::consts::TAU.sqrt() * sum;
    if z < 0.0 { above } else { 1.0 - above }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P(p < line) for whole counts, as the chance of more than `good` hits in `good + bad + 1` tries.
    fn binomial(good: u32, bad: u32, line: f64) -> f64 {
        let tries = good + bad + 1;
        let mut term = (1.0 - line).powi(tries as i32);
        let mut sum = 0.0;
        for hits in 0..=tries {
            if hits > good {
                sum += term;
            }
            term *= f64::from(tries - hits) / f64::from(hits + 1) * line / (1.0 - line);
        }
        sum
    }

    #[test]
    fn a_few_failures_are_enough_to_be_certain() {
        for (good, bad) in [(0.0, 5.0), (1.0, 6.0), (2.0, 8.0)] {
            assert!(below(good, bad, 0.5) >= 0.95, "{good} of {}", good + bad);
        }
        assert!(below(1.0, 5.0, 0.5) < 0.95);
        assert!((below(0.0, 5.0, 0.5) - 63.0 / 64.0).abs() < 1e-12);
    }

    #[test]
    fn whole_counts_give_the_exact_binomial_sum() {
        for good in 0..=40 {
            for bad in 0..=40 {
                for line in [0.05, 0.3, 0.5, 0.55, 0.8, 0.95] {
                    let (found, exact) = (below(good.into(), bad.into(), line), binomial(good, bad, line));
                    assert!((found - exact).abs() < 1e-9, "{good}, {bad}, {line}: {found}, not {exact}");
                }
            }
        }
    }

    #[test]
    fn many_hits_are_as_unlikely_as_the_binomial_sum_says() {
        assert_eq!((at_least(0, 7, 0.2), at_least(8, 7, 0.2), at_least(1, 7, 0.0)), (1.0, 0.0, 0.0));
        assert!((at_least(4, 4, 0.2) - 0.0016).abs() < 1e-12);
        assert!((at_least(1, 10, 0.1) - (1.0 - 0.9_f64.powi(10))).abs() < 1e-12);
        assert!((at_least(2, 3, 0.5) - 0.5).abs() < 1e-12);
    }

    #[test]
    fn without_any_hit_the_share_can_still_be_high() {
        assert_eq!((at_most(0, 0, 0.9), at_most(3, 3, 0.9)), (1.0, 1.0));
        for tries in [1, 8, 1_000] {
            let share = at_most(0, tries, 0.9);
            assert!((share - (1.0 - 0.1_f64.powf(1.0 / f64::from(tries)))).abs() < 1e-8, "{tries}: {share}");
        }
        assert!(at_most(1, 8, 0.9) > at_most(0, 8, 0.9));
    }

    #[test]
    fn more_success_lowers_the_chance_and_more_failure_or_a_higher_line_raises_it() {
        // What rounding may do where the chance is next to 0 or 1.
        const ROUNDING: f64 = 1e-12;
        let halves = || (0..=60).map(|half| f64::from(half) / 2.0);
        for good in halves() {
            for bad in halves() {
                for step in 1..20 {
                    let line = f64::from(step) / 20.0;
                    let chance = below(good, bad, line);
                    assert!((0.0..=1.0).contains(&chance), "{good}, {bad}, {line}: {chance}");
                    assert!(below(good + 0.5, bad, line) <= chance + ROUNDING, "{good}, {bad}, {line}");
                    assert!(below(good, bad + 0.5, line) >= chance - ROUNDING, "{good}, {bad}, {line}");
                    assert!(below(good, bad, line + 0.05) >= chance - ROUNDING, "{good}, {bad}, {line}");
                }
            }
        }
    }

    #[test]
    fn many_counts_and_lines_at_the_ends_are_no_trouble() {
        assert_eq!((below(3.0, 4.0, 0.0), below(3.0, 4.0, 1.0)), (0.0, 1.0));
        assert!((below(50_000.0, 50_000.0, 0.5) - 0.5).abs() < 1e-9);
        assert!(below(50_000.0, 50_000.0, 0.51) > 0.999);
        assert!(below(50_000.0, 50_000.0, 0.49) < 0.001);
    }

    #[test]
    fn a_judge_that_errs_moves_the_line() {
        assert!((line_seen(0.5, Rates { accepts_good: 0.9, catches_bad: 0.8 }) - 0.55).abs() < 1e-12);
        assert!((line_seen(0.3, Rates::EXACT) - 0.3).abs() < 1e-12);
    }

    #[test]
    fn several_judges_weigh_as_much_as_they_have_judged() {
        let rates = Rates::together(&[(Rates::EXACT, 1), (Rates::ASSUMED, 3)]);
        assert!((rates.accepts_good - 0.925).abs() < 1e-12 && (rates.catches_bad - 0.85).abs() < 1e-12, "{rates:?}");
        assert_eq!(Rates::together(&[(Rates::EXACT, 2), (Rates::ASSUMED, 0)]), Rates::EXACT);
        assert_eq!(Rates::together(&[]), Rates::EXACT);
    }

    #[test]
    fn the_better_one_is_found() {
        let counts = |good, bad| Counts { good, bad };
        for same in [counts(0.0, 0.0), counts(3.0, 7.5), counts(400.0, 20.0)] {
            assert!((better(same, same) - 0.5).abs() < 1e-6);
        }
        let (poor, fine) = (counts(0.0, 5.0), counts(9.0, 1.0));
        assert!(better(poor, fine) > 0.99);
        assert!((better(poor, fine) + better(fine, poor) - 1.0).abs() < 1e-12);
        // Means of 1/3 and 2/3, each with a variance of 1/18, are one deviation apart.
        assert!((better(counts(0.0, 1.0), counts(1.0, 0.0)) - 0.841_344_7).abs() < 1e-6);
    }

    #[test]
    fn what_is_drawn_has_the_mean_and_the_spread_of_its_counts() {
        let mut random = Random::seeded("a");
        for (a, b) in [(1, 1), (1, 3), (9, 5), (2, 12)] {
            let drawn: Vec<f64> = (0..20_000).map(|_| random.beta(a, b)).collect();
            assert!(drawn.iter().all(|share| (0.0..=1.0).contains(share)));
            let (mean, variance) = moments(Counts { good: f64::from(a - 1), bad: f64::from(b - 1) });
            let found = drawn.iter().sum::<f64>() / 20_000.0;
            let spread = drawn.iter().map(|share| (share - found).powi(2)).sum::<f64>() / 20_000.0;
            assert!(
                (found - mean).abs() < 0.01 && (spread / variance - 1.0).abs() < 0.05,
                "{a}, {b}: {found}, {spread}"
            );
        }
    }

    #[test]
    fn only_one_that_is_certainly_better_takes_the_place() {
        let counts = |good, bad| Counts { good, bad };
        let current = counts(1.0, 6.0);
        assert_eq!(best_instead(current, &[counts(5.0, 5.0), counts(9.0, 1.0), counts(0.0, 5.0)], 0.8, 5), Some(1));
        assert_eq!(best_instead(current, &[counts(1.0, 6.0), counts(0.0, 5.0)], 0.8, 5), None);
        let untried = [counts(0.0, 0.0), counts(4.0, 0.0)];
        assert!(better(current, untried[0]) >= 0.8, "it would win otherwise");
        assert_eq!(best_instead(current, &untried, 0.8, 5), None);
        assert_eq!(best_instead(current, &[], 0.8, 5), None);
    }
}
