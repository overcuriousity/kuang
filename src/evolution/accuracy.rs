//! How often a judge is right, from what it has said where the right answer is known, and from which probability on a yes
//! of a decision model counts.

use super::odds::Rates;
use super::rules::{JUDGE_ACCURACY, JUDGE_BUNDLED, JUDGE_REAL, JUDGE_RIGHT};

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

    /// The mean of both rates, because a judge that always says yes would otherwise seem good wherever most is good.
    pub(crate) fn is_poor(&self) -> bool {
        let Rates { accepts_good, catches_bad } = self.rates();
        f64::midpoint(accepts_good, catches_bad) < JUDGE_ACCURACY
    }
}

/// The real observations, and the bundled ones for as long as there are too few real ones of the same right answer.
/// `bundled` is nothing while the judge has not been asked all of them. Nothing if too little is known.
pub(crate) fn weighed(bundled: Option<&[Observation]>, real: &[Observation]) -> Option<Vec<Weighed>> {
    let mut all = Vec::new();
    for truth in [true, false] {
        let of = |observations: &[Observation]| -> Vec<Observation> {
            observations.iter().copied().filter(|one| one.truth == truth && one.said.is_some()).collect()
        };
        let real = of(real);
        if real.len() < JUDGE_REAL as usize {
            let bundled = of(bundled?);
            if bundled.is_empty() {
                return None;
            }
            let weight = f64::from(JUDGE_BUNDLED) / bundled.len() as f64;
            all.extend(bundled.into_iter().map(|one| (one, weight)));
        }
        all.extend(real.into_iter().map(|one| (one, 1.0)));
    }
    Some(all)
}

/// The lowest probability from which on enough of the yes are right, as `kuang eval checks` proposes it, but without marks
/// of the owner. At least half of what is a yes has to reach it, and something has to lie below. `both_ways` is for the
/// objective, where enough of the no have to be right too.
pub(crate) fn best_threshold(observations: &[Weighed], both_ways: bool) -> Option<f64> {
    let mut rated: Vec<(f64, bool, f64)> =
        observations.iter().filter_map(|(one, weight)| Some((one.probability?, one.truth, *weight))).collect();
    rated.sort_by(|(one, ..), (other, ..)| other.total_cmp(one));
    let sum = |rated: &[(f64, bool, f64)], truth: bool| -> f64 {
        rated.iter().filter(|(_, of, _)| *of == truth).map(|(.., weight)| weight).sum()
    };
    let all = sum(&rated, true);
    let is_enough = |right: f64, wrong: f64| right >= (right + wrong) * JUDGE_RIGHT;
    let mut lowest = None;
    let mut reached = 0;
    // Equal ones reach a threshold together.
    for equal in rated.chunk_by(|one, next| one.0 == next.0) {
        reached += equal.len();
        let (above, below) = rated.split_at(reached);
        let right = sum(above, true);
        if !below.is_empty()
            && is_enough(right, sum(above, false))
            && right * 2.0 >= all
            && (!both_ways || is_enough(sum(below, false), sum(below, true)))
        {
            lowest = Some(equal[0].0);
        }
    }
    lowest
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
        let Rates { accepts_good, catches_bad } = Tally::of(&weighed(bundled, real)?, None).rates();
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
        // It gave no answer of use to any.
        let unusable = Observation { said: None, probability: None, truth: true };
        assert_eq!(rates(Some(&[unusable, one(0.1, false)]), &[]), None);
    }

    #[test]
    fn a_judge_that_always_says_yes_is_poor_also_where_most_is_good() {
        let tally = |observations: &[Observation]| Tally::of(&weighed(None, observations).unwrap(), None);
        assert!(tally(&[many(0.9, true, 160), many(0.9, false, 40)].concat()).is_poor());
        assert!(!tally(&[many(0.9, true, 160), many(0.1, false, 30)].concat()).is_poor());
    }

    #[test]
    fn a_threshold_moves_what_counts_as_yes() {
        let observations: Vec<_> =
            [many(0.8, true, 2), many(0.6, false, 2)].concat().into_iter().map(|o| (o, 1.0)).collect();
        let caught = |threshold| Tally::of(&observations, threshold).bad_caught;
        assert_eq!((caught(None), caught(Some(0.7))), (0.0, 2.0));
    }

    #[test]
    fn the_threshold_is_the_lowest_at_which_nine_of_ten_yes_are_right() {
        let of = |parts: &[Vec<Observation>], both_ways| {
            let all: Vec<_> = parts.concat().into_iter().map(|one| (one, 1.0)).collect();
            best_threshold(&all, both_ways)
        };
        let clear = [many(0.9, true, 10), many(0.7, true, 5), many(0.6, false, 15)];
        assert_eq!(of(&clear, false), Some(0.7));
        assert_eq!(
            of(&[many(0.9, true, 3), many(0.6, false, 15), many(0.5, true, 12)], false),
            None,
            "too few reach it"
        );
        assert_eq!(of(&[many(0.9, true, 15), many(0.9, false, 15)], false), None, "it separates nothing");
        assert_eq!(of(&[many(0.9, true, 15)], false), None, "nothing lies below");
        // Of 14 below it, 4 are wrong.
        let missed = [many(0.9, true, 10), many(0.4, true, 4), many(0.4, false, 10)];
        assert_eq!((of(&missed, false), of(&missed, true)), (Some(0.9), None));
    }
}
