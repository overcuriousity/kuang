//! Whether the rule for skills finds what is poor and leaves alone what is good, with a judge that errs.

use kuang::evolution::odds::{Counts, Rates, best_instead};
use kuang::evolution::rules::{SKILL_EARLIER_CERTAINTY, SKILL_FAILED_REVISIONS, SKILL_FAILS};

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
