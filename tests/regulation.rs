//! Whether the rules find what is poor and leave alone what is good, with judges that err.

use kuang::evolution::odds::{Counts, Rates, best_instead, better};
use kuang::evolution::rules::{
    MEMORY_HARMS, SKILL_EARLIER_CERTAINTY, SKILL_FAILED_REVISIONS, SKILL_FAILS, SOURCE_CERTAINTY, SOURCE_DAYS,
    SOURCE_FEWEST, looked_at, misleads,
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

/// A memory that is in every prompt: an answer relies on it in this share of the runs, of which 80% succeed, and it
/// misleads this share of them.
#[derive(Clone, Copy)]
struct Recalled {
    relied: f64,
    misleads: f64,
    /// How often the judge says by error that it misled.
    false_alarms: f64,
}

impl Recalled {
    /// After how many runs it is retired, if at all.
    fn retired_after(self, chance: &mut Chance) -> Option<u32> {
        let (mut misled, mut others, mut uses, mut is_misleading) = (0, Counts::default(), 0, false);
        (1..=ASKED).find(|asked| {
            let did = chance.is(self.misleads);
            let is_said = chance.is(if did { JUDGE.catches_bad } else { self.false_alarms });
            misled += u32::from(is_said);
            let is_relied = chance.is(self.relied);
            if is_relied {
                let went_well = chance.is(0.8);
                let accepted = chance.is(if went_well { JUDGE.accepts_good } else { 1.0 - JUDGE.catches_bad });
                *(if accepted { &mut others.good } else { &mut others.bad }) += if accepted { 1.0 } else { 0.5 };
            }
            uses += u32::from(is_relied || is_said);
            // Otherwise what was found with the last look holds.
            if looked_at(*asked) == *asked {
                is_misleading = misleads(misled, *asked, self.false_alarms);
            }
            is_misleading && MEMORY_HARMS.holds(uses, Counts { bad: others.bad + f64::from(misled), ..others }, JUDGE)
        })
    }
}

#[test]
fn the_errors_of_the_judge_retire_hardly_any_memory() {
    let mut chance = Chance(6);
    for relied in [0.02, 0.05] {
        for false_alarms in [0.03, 0.05] {
            let harmless = Recalled { relied, misleads: 0.0, false_alarms };
            let retired = (0..SKILLS).filter(|_| harmless.retired_after(&mut chance).is_some()).count();
            let share = retired as f64 / SKILLS as f64;
            println!("relied {relied}, false alarms {false_alarms}: {share}");
            assert!(share <= 0.05, "{share} retired with {relied} and {false_alarms}");
        }
    }
}

/// Measured: 95 of 100 within 64 runs, and half of them within 16 if the judge errs in 3% of the runs, or 32 with 5%.
#[test]
fn a_memory_that_misleads_is_retired_soon() {
    let mut chance = Chance(6);
    for false_alarms in [0.03, 0.05] {
        let harmful = Recalled { relied: 0.05, misleads: 0.3, false_alarms };
        let mut after: Vec<_> = (0..SKILLS).map(|_| harmful.retired_after(&mut chance).unwrap_or(u32::MAX)).collect();
        after.sort_unstable();
        let [half, most] = [SKILLS / 2, SKILLS * 95 / 100].map(|place| after[place]);
        println!("false alarms {false_alarms}: half after {half}, 95% after {most}");
        assert!(half <= 32 && most <= 64, "{half}, {most}");
    }
}

/// On which day a source first takes a step, with ten runs a day, from 5% of which it is left out.
fn stepped_after(with: f64, without: f64, days: u32, chance: &mut Chance) -> Option<u32> {
    let mut counts = [Counts::default(); 2];
    let mut since = 0;
    for day in 1..=days {
        for _ in 0..10 {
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

#[test]
fn a_source_of_no_effect_takes_a_step_in_at_most_one_year_of_ten() {
    const YEARS: usize = 8_000;
    let mut chance = Chance(6);
    for succeeds in [0.5, 0.7, 0.8, 0.9] {
        let stepped = (0..YEARS).filter(|_| stepped_after(succeeds, succeeds, 365, &mut chance).is_some()).count();
        let share = stepped as f64 / YEARS as f64;
        println!("succeeds {succeeds}: {share}");
        assert!(share <= 0.1, "{share} of the years with {succeeds}");
    }
}

/// Measured: where 80% succeed without the source and 40% with it, nine of ten are found with the first look after 56 days.
/// With 50% it takes the second one, and with 60% the fourth after 224 days; half are found with the first all the same.
#[test]
fn a_source_that_harms_is_found() {
    let mut chance = Chance(6);
    for (with, most) in [(0.4, 1), (0.5, 2), (0.6, 4)] {
        let mut after: Vec<_> =
            (0..SKILLS).map(|_| stepped_after(with, 0.8, 1_460, &mut chance).unwrap_or(u32::MAX)).collect();
        after.sort_unstable();
        let [half, nine_of_ten] = [SKILLS / 2, SKILLS * 9 / 10].map(|place| after[place]);
        println!("{with} with it: half after {half}, 90% after {nine_of_ten}");
        assert!(half <= SOURCE_DAYS && nine_of_ten <= most * SOURCE_DAYS, "{with}: {half}, {nine_of_ten}");
    }
}
