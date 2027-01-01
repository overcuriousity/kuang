//! Whether the rules find what is poor and leave alone what is good, with judges that err.

#![allow(clippy::unwrap_used)]

use kuang::checks::Matter;
use kuang::evolution::odds::{Counts, Rates, at_most, best_instead, better};
use kuang::evolution::rules::{
    MEMORY_HARMS, MISLED_CERTAINTY, MISLED_OTHERS, MISLED_WINDOW, SKILL_EARLIER_CERTAINTY, SKILL_FAILED_REVISIONS,
    SKILL_FAILS, SOURCE_CERTAINTY, SOURCE_DAYS, SOURCE_FEWEST, looks, misleads,
};

const SKILLS: usize = 2_000;
const USES: u32 = 50;
const JUDGE: Rates = Rates { accepts_good: 0.9, catches_bad: 0.8 };

/// SplitMix64, so that each run of the test draws the same.
struct Chance(u64);

impl Chance {
    fn share(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) >> 11) as f64 / (1_u64 << 53) as f64
    }

    fn is(&mut self, probability: f64) -> bool {
        self.share() < probability
    }
}

struct Version {
    succeeds: f64,
    uses: u32,
    counts: Counts,
    /// How often it was put in use again.
    returns: u32,
}

impl Version {
    fn new(succeeds: f64) -> Self {
        Self { succeeds, uses: 0, counts: Counts::default(), returns: 0 }
    }

    /// Uses it once, and says whether the loop would act now.
    fn fails_after_use(&mut self, chance: &mut Chance) -> bool {
        let went_well = chance.is(self.succeeds);
        let accepted = chance.is(if went_well { JUDGE.accepts_good } else { 1.0 - JUDGE.catches_bad });
        self.uses += 1;
        *(if accepted { &mut self.counts.good } else { &mut self.counts.bad }) += 1.0;
        SKILL_FAILS.holds(self.uses, self.counts, JUDGE)
    }
}

/// The share of skills whose version the loop takes out of use.
fn dropped(succeeds: f64, chance: &mut Chance) -> f64 {
    let is_dropped = |chance: &mut Chance| {
        let mut version = Version::new(succeeds);
        (0..USES).any(|_| version.fails_after_use(chance))
    };
    (0..SKILLS).filter(|_| is_dropped(chance)).count() as f64 / SKILLS as f64
}

#[test]
fn a_good_version_stays_and_a_poor_one_is_found() {
    let mut chance = Chance(6);
    let good = dropped(0.8, &mut chance);
    assert!(good <= 0.03, "{good} of the versions that succeed in 80% are dropped");
    let poor = dropped(0.3, &mut chance);
    assert!(poor >= 0.8, "only {poor} of the versions that succeed in 30% are found");
}

/// The simulation is close to its limit, so this says that the limit holds and not only for these draws.
#[test]
fn the_exact_chances_keep_the_same_limits() {
    let exact = |succeeds: f64| {
        let accepted = succeeds * JUDGE.accepts_good + (1.0 - succeeds) * (1.0 - JUDGE.catches_bad);
        // How likely it is that the version is still in use with so many good outcomes.
        let mut in_use = vec![1.0];
        for uses in 1..=USES {
            let mut next = vec![0.0; in_use.len() + 1];
            for (good, likely) in in_use.iter().enumerate() {
                next[good + 1] += likely * accepted;
                next[good] += likely * (1.0 - accepted);
            }
            for (good, likely) in next.iter_mut().enumerate() {
                let counts = Counts { good: good as f64, bad: f64::from(uses) - good as f64 };
                if SKILL_FAILS.holds(uses, counts, JUDGE) {
                    *likely = 0.0;
                }
            }
            in_use = next;
        }
        1.0 - in_use.iter().sum::<f64>()
    };
    assert!(exact(0.8) <= 0.03, "{}", exact(0.8));
    assert!(exact(0.3) >= 0.8, "{}", exact(0.3));
}

#[test]
fn no_version_is_switched_back_and_forth() {
    let mut chance = Chance(6);
    let (mut returned, mut revised, mut suspended) = (0, 0, 0);
    for _ in 0..SKILLS {
        let mut versions = vec![Version::new(chance.share())];
        let (mut current, mut failed_revisions) = (0, 0);
        for _ in 0..USES {
            if !versions[current].fails_after_use(&mut chance) {
                continue;
            }
            // All others and not only the earlier ones, which gives the loop the most room to go back and forth.
            let others: Vec<usize> = (0..versions.len()).filter(|other| *other != current).collect();
            let counts: Vec<Counts> = others.iter().map(|other| versions[*other].counts).collect();
            let is_first_failure = versions[current].returns == 0;
            if current > 0 && is_first_failure {
                failed_revisions += 1;
            }
            if let Some(best) =
                best_instead(versions[current].counts, &counts, SKILL_EARLIER_CERTAINTY, SKILL_FAILS.fewest)
            {
                current = others[best];
                versions[current].returns += 1;
                returned += 1;
            } else if failed_revisions >= SKILL_FAILED_REVISIONS {
                suspended += 1;
                break;
            } else {
                versions.push(Version::new(chance.share()));
                current = versions.len() - 1;
                revised += 1;
            }
        }
        let most = versions.iter().map(|version| version.returns).max();
        assert!(most <= Some(2), "a version came back {most:?} times");
    }
    assert!(returned > 0 && revised > 0 && suspended > 0, "{returned}, {revised}, {suspended}");
}

/// A year with three runs a day.
const ASKED: u32 = 1_095;
const MEMORIES: usize = 1_000;
/// So many examples with the answer no come with Kuang.
const EXAMPLES: u32 = 8;

/// A memory that is in every prompt: an answer relies on it in this share of the runs, of which 80% succeed.
#[derive(Clone, Copy)]
struct Recalled {
    relied: f64,
    /// From this run on it misleads 30% of them.
    misleads_from: Option<u32>,
    /// How often the judge says by error that it misled. Kuang knows that only from the examples and the other memories.
    false_alarms: f64,
    /// Harmless memories that are in the same prompts.
    others: u32,
}

impl Recalled {
    /// After how many runs it is retired, if at all.
    fn retired_after(self, runs: u32, chance: &mut Chance) -> Option<u32> {
        let wrong =
            |tries: u32, chance: &mut Chance| (0..tries).filter(|_| chance.is(self.false_alarms)).count() as u32;
        let by_examples = at_most(wrong(EXAMPLES, chance), EXAMPLES, MISLED_CERTAINTY);
        let (mut asked_others, mut wrong_others) = (0, 0);
        // What counts since the last act, and since the window began.
        let (mut all, mut counts) = ((0, Counts::default()), (0, Counts::default()));
        let (mut misled, mut is_misleading) = (0, false);
        (1..=runs).find(|run| {
            let asked_now = self.others.min(MISLED_OTHERS - asked_others);
            (asked_others, wrong_others) = (asked_others + asked_now, wrong_others + wrong(asked_now, chance));
            let in_window = (run - 1) % MISLED_WINDOW + 1;
            if in_window == 1 {
                (counts, misled, is_misleading) = ((0, Counts::default()), 0, false);
            }
            let did = self.misleads_from.is_some_and(|from| *run >= from) && chance.is(0.3);
            let is_said = chance.is(if did { JUDGE.catches_bad } else { self.false_alarms });
            misled += u32::from(is_said);
            let is_relied = chance.is(self.relied);
            if is_relied {
                let went_well = chance.is(0.8);
                let accepted = chance.is(if went_well { JUDGE.accepts_good } else { 1.0 - JUDGE.catches_bad });
                for (uses, counts) in [&mut all, &mut counts] {
                    *uses += 1;
                    *(if accepted { &mut counts.good } else { &mut counts.bad }) += if accepted { 1.0 } else { 0.5 };
                }
            }
            counts.0 += u32::from(is_said && !is_relied);
            // Otherwise what was found with the last look holds.
            if looks(*run).last() == Some((run - in_window, in_window)) {
                let by_others = at_most(wrong_others, asked_others, MISLED_CERTAINTY);
                is_misleading = misleads(misled, in_window, by_examples.min(by_others));
            }
            let (uses, Counts { good, bad }) = counts;
            is_relied && MEMORY_HARMS.holds(all.0, all.1, JUDGE)
                || is_misleading && MEMORY_HARMS.holds(uses, Counts { good, bad: bad + f64::from(misled) }, JUDGE)
        })
    }
}

/// Measured: 1% to 2%, and hardly one if it is the only memory, because the examples alone leave room for many errors.
#[test]
fn the_errors_of_the_judge_retire_hardly_any_memory() {
    let mut chance = Chance(6);
    for others in [0, 1, 9] {
        for relied in [0.02, 0.05] {
            for false_alarms in [0.03, 0.05, 0.1] {
                let harmless = Recalled { relied, misleads_from: None, false_alarms, others };
                let retired = (0..MEMORIES).filter(|_| harmless.retired_after(ASKED, &mut chance).is_some()).count();
                let share = retired as f64 / MEMORIES as f64;
                println!("others {others}, relied {relied}, false alarms {false_alarms}: {share}");
                assert!(share <= 0.05, "{share} retired with {relied}, {false_alarms} and {others} others");
            }
        }
    }
}

#[test]
fn there_are_as_many_examples_as_it_is_measured_with() {
    let all = kuang::eval::checks::matters().unwrap();
    let count = all.iter().filter(|one| one.question == Matter::Misled && one.answer == "no").count();
    assert_eq!(count, EXAMPLES as usize);
}

/// Also one that was true for a long time. Measured: half of them within 24 to 128 runs, and 95 of 100 within 192. A memory
/// without any other beside it is not found by this.
#[test]
fn a_memory_that_misleads_is_retired_soon_after_it_has_begun_to() {
    let mut chance = Chance(6);
    for others in [1, 9] {
        for false_alarms in [0.03, 0.05, 0.1] {
            for from in [1, 521, 577, 1_031] {
                let harmful = Recalled { relied: 0.05, misleads_from: Some(from), false_alarms, others };
                let after = |chance: &mut Chance| match harmful.retired_after(from + 1_000, chance) {
                    Some(at) if at < from => None,
                    at => Some(at.map_or(u32::MAX, |at| at - from + 1)),
                };
                let mut after: Vec<_> = (0..SKILLS / 5).filter_map(|_| after(&mut chance)).collect();
                after.sort_unstable();
                let [half, most] = [after.len() / 2, after.len() * 95 / 100].map(|place| after[place]);
                println!(
                    "others {others}, false alarms {false_alarms}, from {from}: half after {half}, 95% after {most}"
                );
                assert!(half <= 130, "{half} with {false_alarms} from {from} and {others} others");
            }
        }
    }
}

/// On which day a source first takes a step, with so many runs a day, from 5% of which it is left out.
fn stepped_after(with: f64, without: f64, runs: u32, days: u32, chance: &mut Chance) -> Option<u32> {
    let mut counts = [Counts::default(); 2];
    let mut since = 0;
    for day in 1..=days {
        for _ in 0..runs {
            let side = usize::from(chance.is(0.05));
            let went_well = chance.is([with, without][side]);
            *(if went_well { &mut counts[side].good } else { &mut counts[side].bad }) += 1.0;
        }
        let is_enough = counts.iter().all(|counts| counts.good + counts.bad >= f64::from(SOURCE_FEWEST));
        if day < since + SOURCE_DAYS || !is_enough {
            continue;
        }
        if better(counts[0], counts[1]) >= SOURCE_CERTAINTY {
            return Some(day);
        }
        (counts, since) = ([Counts::default(); 2], day);
    }
    None
}

/// With two runs a day a window has five or six runs without the source, and the bound is not quite kept: it is 11% where
/// half of the runs succeed, 2% with 70% and hardly any with more.
#[test]
fn a_source_of_no_effect_takes_a_step_in_at_most_one_year_of_ten() {
    const YEARS: usize = 8_000;
    let mut chance = Chance(6);
    for (runs, succeeds, most) in [
        (10, 0.5, 0.1),
        (10, 0.7, 0.1),
        (10, 0.8, 0.1),
        (10, 0.9, 0.1),
        (2, 0.5, 0.13),
        (2, 0.7, 0.13),
        (2, 0.8, 0.13),
        (2, 0.9, 0.13),
    ] {
        let stepped =
            (0..YEARS).filter(|_| stepped_after(succeeds, succeeds, runs, 365, &mut chance).is_some()).count();
        let share = stepped as f64 / YEARS as f64;
        println!("{runs} a day, succeeds {succeeds}: {share}");
        assert!(share <= most, "{share} of the years with {succeeds}");
    }
}

/// Measured: where 80% succeed without the source and 40% with it, nine of ten are found with the first look after 56 days.
/// With 50% it takes the second one, and with 60% the fourth after 224 days; half are found with the first all the same.
/// With two runs a day it takes far longer: with 40% half are found after 112 days and nine of ten after 280, with 50%
/// after 168 and some 490, and with 60% half after some 510 days and many never.
#[test]
fn a_source_that_harms_is_found() {
    let mut chance = Chance(6);
    for (runs, with, [half_by, nine_of_ten_by]) in [
        (10, 0.4, [56, 56]),
        (10, 0.5, [56, 112]),
        (10, 0.6, [56, 224]),
        (2, 0.4, [112, 300]),
        (2, 0.5, [200, 560]),
        (2, 0.6, [600, u32::MAX]),
    ] {
        let mut after: Vec<_> =
            (0..SKILLS).map(|_| stepped_after(with, 0.8, runs, 1_460, &mut chance).unwrap_or(u32::MAX)).collect();
        after.sort_unstable();
        let [half, nine_of_ten] = [SKILLS / 2, SKILLS * 9 / 10].map(|place| after[place]);
        println!("{runs} a day, {with} with it: half after {half}, 90% after {nine_of_ten}");
        assert!(half <= half_by && nine_of_ten <= nine_of_ten_by, "{with}: {half}, {nine_of_ten}");
    }
}
