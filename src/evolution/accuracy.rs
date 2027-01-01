//! How often a judge is right, from what it has said where the right answer is known, and from which probability on a yes
//! of a decision model counts.

use super::odds::Rates;
use super::rules::{JUDGE_BUNDLED, JUDGE_GAIN, JUDGE_GOOD_AGAIN, JUDGE_POOR, JUDGE_REAL};

/// An answer of a judge beside the right one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Observation {
    /// Whether it has said yes. Nothing if its answer cannot be used or says nothing.
    pub(crate) said: Option<bool>,
    /// Of the yes, from a decision model.
    pub(crate) probability: Option<f64>,
    /// Whether yes is right.
    pub(crate) truth: bool,
}

/// An observation and how many it counts as.
pub(crate) type Weighed = (Observation, f64);

/// How often it has said yes where that was right, and no where that was.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct Tally {
    pub(crate) good_accepted: f64,
    pub(crate) good: f64,
    pub(crate) bad_caught: f64,
    pub(crate) bad: f64,
}

impl Tally {
    /// `threshold` is the one that counts for this judge. Without one, that is its likeliest answer.
    pub(crate) fn of(observations: &[Weighed], threshold: Option<f64>) -> Self {
        let mut tally = Self::default();
        for (Observation { said, probability, truth }, weight) in observations {
            let said = threshold.zip(*probability).map(|(from, probability)| probability >= from).or(*said);
            let Some(said) = said else { continue };
            let (all, right) = if *truth {
                (&mut tally.good, &mut tally.good_accepted)
            } else {
                (&mut tally.bad, &mut tally.bad_caught)
            };
            *all += weight;
            if said == *truth {
                *right += weight;
            }
        }
        tally
    }

    /// There must be some of each.
    pub(crate) fn rates(&self) -> Rates {
        Rates { accepts_good: self.good_accepted / self.good, catches_bad: self.bad_caught / self.bad }
    }

    /// How often it says yes where no is right, as it has to be expected: a judge that was right about a few examples can err
    /// all the same.
    pub(crate) fn false_alarms(&self) -> f64 {
        (self.bad - self.bad_caught + 1.0) / (self.bad + 2.0)
    }

    /// The mean of both rates, because a judge that always says yes would otherwise seem good wherever most is good. There
    /// must be some of each.
    fn accuracy(&self) -> f64 {
        let Rates { accepts_good, catches_bad } = self.rates();
        f64::midpoint(accepts_good, catches_bad)
    }

    /// `was_poor` says whether it was before.
    pub(crate) fn is_poor(&self, was_poor: bool) -> bool {
        self.accuracy() < if was_poor { JUDGE_GOOD_AGAIN } else { JUDGE_POOR }
    }
}

/// The real observations, and the bundled ones for as long as there are too few real ones of the same right answer.
/// `bundled` is nothing while the judge has not been asked all of them. Nothing if too little is known.
pub(crate) fn weighed(bundled: Option<&[Observation]>, real: &[Weighed]) -> Option<Vec<Weighed>> {
    with_bundled(bundled, real, |real| if real < JUDGE_REAL { JUDGE_BUNDLED } else { 0 })
}

/// As [`weighed`], but the bundled ones only take the place of those that are missing. They have led to what the owner has
/// changed since, so they count as little as they can, and without them one bad case would weigh as much as all good ones.
pub(crate) fn filled_up(bundled: Option<&[Observation]>, real: &[Weighed]) -> Option<Vec<Weighed>> {
    with_bundled(bundled, real, |real| JUDGE_BUNDLED.saturating_sub(real))
}

/// `share` says as how many the bundled ones count beside so many real ones of the same right answer.
fn with_bundled(bundled: Option<&[Observation]>, real: &[Weighed], share: impl Fn(u32) -> u32) -> Option<Vec<Weighed>> {
    let mut all = Vec::new();
    for truth in [true, false] {
        let is_of = |one: &Observation| one.truth == truth && one.said.is_some();
        let real: Vec<Weighed> = real.iter().copied().filter(|(one, _)| is_of(one)).collect();
        let share = share(u32::try_from(real.len()).unwrap_or(u32::MAX));
        if share > 0 {
            let mut bundled: Vec<Observation> = bundled?.iter().copied().filter(|one| one.truth == truth).collect();
            if bundled.iter().any(is_of) {
                bundled.retain(is_of);
            } else {
                // A judge without any answer of use is as good as one that is always wrong. If it were left open, whatever
                // waits until it is measured would wait for ever.
                for one in &mut bundled {
                    one.said = Some(!truth);
                }
            }
            if bundled.is_empty() {
                return None;
            }
            let weight = f64::from(share) / bundled.len() as f64;
            all.extend(bundled.into_iter().map(|one| (one, weight)));
        }
        all.extend(real);
    }
    Some(all)
}

/// The threshold with which it would have been right most often, by the mean of both rates: by the share of right yes alone,
/// it would let nearly all pass where most is good. It lies in the middle between two neighbours, so that not each new
/// answer moves it. Nothing if it is not better than `present` by [`JUDGE_GAIN`], or if all is good or all is bad.
pub(crate) fn better_threshold(observations: &[Weighed], present: Option<f64>) -> Option<f64> {
    let is_known = |truth: bool| observations.iter().any(|(one, _)| one.truth == truth && one.said.is_some());
    if !is_known(true) || !is_known(false) {
        return None;
    }
    let mut given: Vec<f64> = observations.iter().filter_map(|(one, _)| one.probability).collect();
    given.sort_by(f64::total_cmp);
    given.dedup();
    let accuracy = |threshold: Option<f64>| Tally::of(observations, threshold).accuracy();
    let least = accuracy(present) + JUDGE_GAIN - 1e-9;
    let mut best: Option<(f64, f64, f64)> = None;
    for (below, above) in given.iter().zip(given.iter().skip(1)) {
        let between = f64::midpoint(*below, *above);
        let (accuracy, gap) = (accuracy(Some(between)), above - below);
        // Of equal ones the one that is the furthest from both neighbours.
        let is_better = best.is_none_or(
            |(most, widest, _)| {
                if (accuracy - most).abs() < 1e-9 { gap > widest } else { accuracy > most }
            },
        );
        if accuracy >= least && is_better {
            best = Some((accuracy, gap, between));
        }
    }
    best.map(|(.., value)| value)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn one(probability: f64, truth: bool) -> Observation {
        Observation { said: Some(probability >= 0.5), probability: Some(probability), truth }
    }

    fn many(probability: f64, truth: bool, count: usize) -> Vec<Observation> {
        vec![one(probability, truth); count]
    }

    fn rates(bundled: Option<&[Observation]>, real: &[Observation]) -> Option<(f64, f64)> {
        let Rates { accepts_good, catches_bad } = Tally::of(&weighed(bundled, &alike(real))?, None).rates();
        Some((accepts_good, catches_bad))
    }

    #[test]
    fn bundled_examples_count_as_ten_each_way_until_there_are_thirty_real_ones() {
        // All right, of 15 and 5 examples.
        let bundled = [many(0.9, true, 15), many(0.1, false, 5)].concat();
        assert_eq!(rates(Some(&bundled), &[]), Some((1.0, 1.0)));
        // Ten real ones that it got wrong weigh as much as all of them.
        let (accepts, catches) = rates(Some(&bundled), &many(0.1, true, 10)).unwrap();
        assert!((accepts - 0.5).abs() < 1e-9 && catches == 1.0, "{accepts}");
        let (accepts, _) = rates(Some(&bundled), &many(0.1, true, 29)).unwrap();
        assert!((accepts - 10.0 / 39.0).abs() < 1e-9, "{accepts}");
        // The other way has no real ones yet.
        assert_eq!(rates(Some(&bundled), &many(0.1, true, 30)), Some((0.0, 1.0)));
    }

    #[test]
    fn nothing_is_known_before_all_examples_were_asked_unless_there_are_enough_real_ones_each_way() {
        assert_eq!(rates(None, &many(0.9, true, 200)), None);
        assert_eq!(rates(None, &[many(0.9, true, 30), many(0.9, false, 30)].concat()), Some((1.0, 0.0)));
        assert_eq!(rates(Some(&[one(0.1, false)]), &[]), None, "there are none of the other kind");
    }

    /// Or whatever waits until it is measured would wait for ever.
    #[test]
    fn a_judge_without_any_answer_of_use_to_one_kind_is_poor_until_it_has_some() {
        let unusable = |truth, count| vec![Observation { said: None, probability: None, truth }; count];
        let tally = |bundled: &[Observation], real: &[Observation]| {
            Tally::of(&weighed(Some(bundled), &alike(real)).unwrap(), None)
        };
        let none_of_good = [unusable(true, 5), many(0.1, false, 5)].concat();
        for bundled in [
            &none_of_good,
            &[many(0.9, true, 5), unusable(false, 5)].concat(),
            &[unusable(true, 5), unusable(false, 5)].concat(),
        ] {
            assert!(tally(bundled, &[]).is_poor(false));
        }
        assert!(!tally(&none_of_good, &many(0.9, true, 25)).is_poor(true));
        // One is enough to go by the others.
        let some = [unusable(true, 4), many(0.9, true, 1), many(0.1, false, 5)].concat();
        assert_eq!(rates(Some(&some), &[]), Some((1.0, 1.0)));
    }

    #[test]
    fn a_judge_that_always_says_yes_is_poor_also_where_most_is_good() {
        let tally = |observations: &[Observation]| Tally::of(&weighed(None, &alike(observations)).unwrap(), None);
        assert!(tally(&[many(0.9, true, 160), many(0.9, false, 40)].concat()).is_poor(false));
        assert!(!tally(&[many(0.9, true, 160), many(0.1, false, 30)].concat()).is_poor(false));
    }

    #[test]
    fn a_threshold_moves_what_counts_as_yes() {
        let observations: Vec<_> =
            [many(0.8, true, 2), many(0.6, false, 2)].concat().into_iter().map(|o| (o, 1.0)).collect();
        let caught = |threshold| Tally::of(&observations, threshold).bad_caught;
        assert_eq!((caught(None), caught(Some(0.7))), (0.0, 2.0));
    }

    fn alike(observations: &[Observation]) -> Vec<Weighed> {
        observations.iter().map(|one| (*one, 1.0)).collect()
    }

    fn is_near(threshold: Option<f64>, expected: f64) -> bool {
        threshold.is_some_and(|threshold| (threshold - expected).abs() < 1e-9)
    }

    #[test]
    fn a_threshold_lies_between_two_neighbours_and_moves_only_if_it_is_better() {
        let of = |parts: &[Vec<Observation>], present| better_threshold(&alike(&parts.concat()), present);
        let too_sure = [many(0.9, true, 10), many(0.8, true, 5), many(0.6, false, 15)];
        assert!(is_near(of(&too_sure, None), 0.7));
        // As good as any other between 0.6 and 0.8.
        assert_eq!(of(&too_sure, Some(0.61)), None);
        assert!(is_near(of(&too_sure, Some(0.85)), 0.7));
        // Its likeliest answer is right already.
        assert_eq!(of(&[many(0.9, true, 10), many(0.1, false, 10)], None), None);
        assert_eq!(of(&[many(0.9, true, 15), many(0.9, false, 15)], None), None, "it separates nothing");
        assert_eq!(of(&[many(0.9, true, 10), many(0.6, true, 10)], None), None, "all is good");
    }

    /// Of 200 answers with 15 that are bad, so many of the yes are right anyhow that nearly all could pass.
    #[test]
    fn where_most_is_good_the_bad_still_count_as_much() {
        let all = alike(&[many(0.9, true, 185), many(0.3, false, 10), many(0.1, false, 5)].concat());
        let threshold = better_threshold(&all, None);
        assert_eq!(Tally::of(&all, threshold).rates().catches_bad, 1.0);
    }

    /// Numbers from 0 to 1 that are the same in each run (the generator of Park and Miller).
    struct Chance(u64);

    impl Chance {
        fn next(&mut self) -> f64 {
            self.0 = self.0 * 48_271 % 0x7fff_ffff;
            self.0 as f64 / f64::from(0x7fff_ffff)
        }

        /// What a judge gives that knows the good from the bad so well, but not always.
        fn answers(&mut self, truth: bool, count: usize) -> Vec<Observation> {
            let mut answer = || {
                // About normal, with a deviation of one.
                let noise = (0..12).map(|_| self.next()).sum::<f64>() - 6.0;
                let strength = if truth { 1.0 } else { -1.0 } + noise;
                one(1.0 / (1.0 + (-strength).exp()), truth)
            };
            (0..count).map(|_| answer()).collect()
        }
    }

    #[test]
    fn a_threshold_that_is_hardly_better_stays_away() {
        // Two bad ones more are caught of twenty, which is 0.05 of the mean.
        let of = |good| {
            alike(&[many(0.9, true, 19), many(good, true, 1), many(0.7, false, 2), many(0.1, false, 18)].concat())
        };
        assert!(is_near(better_threshold(&of(0.9), None), 0.8), "just enough");
        assert_eq!(better_threshold(&of(0.6), None), None, "a good one is lost for it");
    }

    /// Each move makes what the judge has said before doubtful.
    #[test]
    fn the_threshold_of_a_steady_judge_moves_in_one_of_ten_weeks_at_most() {
        let mut chance = Chance(20_270_104);
        for (good, bad) in [(30, 10), (15, 15), (28, 2), (90, 10)] {
            let (mut moves, mut weeks) = (0, 0);
            for _ in 0..40 {
                let bundled = [chance.answers(true, 15), chance.answers(false, 15)].concat();
                let (mut real, mut present) = (Vec::new(), None);
                for _ in 0..30 {
                    real.extend(alike(&[chance.answers(true, good), chance.answers(false, bad)].concat()));
                    let last = &real[real.len().saturating_sub(200)..];
                    if let Some(better) = better_threshold(&weighed(Some(&bundled), last).unwrap(), present) {
                        (present, moves) = (Some(better), moves + 1);
                    }
                    weeks += 1;
                }
            }
            println!("{good} and {bad}: {moves} of {weeks}");
            assert!(moves * 10 <= weeks, "{good} and {bad}: {moves} of {weeks}");
        }
    }

    #[test]
    fn no_threshold_makes_a_good_judge_a_poor_one() {
        let mut chance = Chance(20_270_104);
        let whole = [chance.answers(true, 5_000), chance.answers(false, 5_000)].concat();
        let whole = alike(&whole);
        let without = Tally::of(&whole, None).accuracy();
        assert!(without > 0.8, "{without}");
        for (good, bad) in [(150, 50), (185, 15), (192, 8)] {
            let (mut worst, mut sum) = (1.0_f64, 0.0);
            for _ in 0..100 {
                let bundled = [chance.answers(true, 15), chance.answers(false, 15)].concat();
                let real = alike(&[chance.answers(true, good), chance.answers(false, bad)].concat());
                let seen = weighed(Some(&bundled), &real).unwrap();
                let threshold = better_threshold(&seen, None);
                assert!(!Tally::of(&seen, threshold).is_poor(false), "{good} and {bad}: {threshold:?}");
                // By all that it could ever be asked, and not only by what has led to the threshold.
                let accuracy = Tally::of(&whole, threshold).accuracy();
                (worst, sum) = (worst.min(accuracy), sum + accuracy);
            }
            println!("{good} and {bad}: {worst} at worst, {} on average, {without} without", sum / 100.0);
            assert!(worst > JUDGE_GOOD_AGAIN, "{good} and {bad}: {worst}");
            assert!(sum / 100.0 > without - 0.05, "{good} and {bad}: {}", sum / 100.0);
        }
    }
}
