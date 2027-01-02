//! When a loop acts. The starting values that decide this stand here, as data, so that saved ones can take their place.
//! Those of what is measured, such as how many runs are asked about on a day, stand with what measures it.

use std::ops::RangeInclusive;

use serde::Serialize;

use super::odds::{Counts, Rates, all_fail, at_least, below, better, line_seen};

/// What a loop does, as it is saved too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(rename_all = "snake_case")]
pub enum Act {
    /// Takes a memory out of use.
    Retire,
    /// Puts another version of a skill in use that is there already.
    Replace,
    /// Asks for more certainty before something is saved from a source.
    Stricter,
    /// Takes one step of that back.
    Looser,
    /// Leaves a task or a skill as it is for now.
    Continue,
    /// Gives a task or a skill another text.
    Rewrite,
    Pause,
    /// Takes a skill out of use until there is another version.
    Suspend,
    /// Sets from which probability on a yes of a decision model counts.
    Adjust,
}

/// What a rule was asked with and how certain that makes it, as it is saved with the act.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Measured {
    pub uses: u32,
    pub good: f64,
    pub bad: f64,
    /// Moved by the errors of whoever has judged.
    pub line: f64,
    pub certainty: f64,
}

/// Acts once it is certain enough that the true share of good outcomes is below the line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rule {
    pub line: f64,
    pub certainty: f64,
    /// Fewer uses than this say nothing yet.
    pub fewest: u32,
    pub act: Act,
}

impl Rule {
    /// `uses` is not always the sum of the counts, because an outcome can count half. `rates` are those of whoever
    /// has judged the outcomes.
    pub fn holds(&self, uses: u32, counts: Counts, rates: Rates) -> bool {
        self.is_met(&self.measured(uses, counts, rates))
    }

    /// As for [`Rule::holds`]. Judges that are no better than chance make nothing certain: with their rates the line would lie
    /// where any share is below it.
    pub fn measured(&self, uses: u32, Counts { good, bad }: Counts, rates: Rates) -> Measured {
        let line = line_seen(self.line, rates);
        let certainty = if rates.is_better_than_chance() { below(good, bad, line) } else { 0.0 };
        Measured { uses, good, bad, line, certainty }
    }

    pub fn is_met(&self, measured: &Measured) -> bool {
        measured.uses >= self.fewest && measured.certainty >= self.certainty
    }
}

/// A memory that harms more often than it helps.
pub const MEMORY_HARMS: Rule = Rule { line: 0.5, certainty: 0.95, fewest: 4, act: Act::Retire };

/// How likely it may be that a judge has said only by its errors of so many runs that a memory misled them. With more, that
/// counts for nothing. There are six looks at each window, and all of them in a year are wrong about less than 5% of the
/// memories that mislead nobody (`tests/regulation.rs`).
pub const MISLED_BY_ERROR: f64 = 0.002;

/// So many runs that a judge was asked about are looked at together, and then the next ones by themselves. Otherwise a
/// memory that was true for a year would stay for another one after it went out of date.
pub const MISLED_WINDOW: u32 = 128;

/// How certain it must be that the judge errs no more often than is assumed. It was asked about few examples.
pub const MISLED_CERTAINTY: f64 = 0.9;

/// So many of its newest answers about other memories show how often it errs. Most memories mislead nobody, so it does not
/// do so more often than it says yes there.
pub const MISLED_OTHERS: u32 = 1_000;

/// How many of the runs that a judge was asked about come before those that are looked at, and how many these are. That is
/// after 4 runs of a window, 8, 16 and so on, because looking at each new one would find a streak in nearly every memory in
/// time. The window before is there too: its last look would be missed if the next run is weighed together with its last.
pub fn looks(asked: u32) -> impl Iterator<Item = (u32, u32)> {
    let before = asked.saturating_sub(1) / MISLED_WINDOW * MISLED_WINDOW;
    let whole = (before > 0).then(|| (before - MISLED_WINDOW, MISLED_WINDOW));
    let new = asked - before;
    let begun = (new >= MEMORY_HARMS.fewest).then(|| (before, 1 << new.ilog2()));
    whole.into_iter().chain(begun)
}

/// Whether a memory has misled more of these runs than the judge would say by its errors, which it makes with this
/// probability.
pub fn misleads(misled: u32, looked_at: u32, false_alarms: f64) -> bool {
    misled > 0 && at_least(misled, looked_at, false_alarms) <= MISLED_BY_ERROR
}

/// A version of a skill that fails more often than it succeeds.
pub const SKILL_FAILS: Rule = Rule { line: 0.5, certainty: 0.95, fewest: 5, act: Act::Replace };

/// How certain it must be that an earlier version of a skill is better before it is used again.
pub const SKILL_EARLIER_CERTAINTY: f64 = 0.8;

/// After so many revisions that did not help, or that were of no use, a skill is suspended.
pub const SKILL_FAILED_REVISIONS: u32 = 2;

/// A revision is written from so many failed runs, drawn by chance.
pub const SKILL_FAILED_SHOWN: usize = 2;

/// How certain it must be that runs with something from a source do worse, or better, than runs from which it was
/// withheld, before the threshold for saving from that source moves. With six looks in a year, chance moves it in at most
/// one year of ten.
pub const SOURCE_CERTAINTY: f64 = 0.99;

/// How far that threshold moves each time.
pub const SOURCE_STEP: f64 = 0.1;

/// It moves so many times at most. After that, nearly nothing would be saved from the source any more, and nothing could
/// show that it has become better.
pub const SOURCE_MOST_STEPS: u32 = 3;

/// With fewer runs on one of the sides there is nothing to compare.
pub const SOURCE_FEWEST: u32 = 4;

/// The runs of so many days are compared, once, and no run a second time. With fewer days there would be more looks, each
/// at less. A step begins a new window too, so that enough is saved by the new threshold to be compared.
pub const SOURCE_DAYS: u32 = 56;

/// With fewer different runs with what was learned, or fewer in which some of it was left out by itself, the owner is shown no
/// comparison: of so many, a share is known to about 20 points.
pub const LEFT_OUT_FEWEST: u32 = 30;

/// How often it is seen whether a window is full.
pub const SOURCE_REST_HOURS: u32 = 24;

/// A task is paused after so many failed runs in a row.
pub const TASK_FAILED_IN_A_ROW: u32 = 5;

/// A judge is asked what becomes of a task after so many runs in a row that missed its aim, and after as many again.
pub const TASK_MISSED_IN_A_ROW: u32 = 3;

/// So often such a task gets another text. If no run has reached the aim after that either, it is paused.
pub const TASK_REWRITES: u32 = 2;

/// The bundled examples count as so many observations each way for the error rates of a judge...
pub const JUDGE_BUNDLED: u32 = 10;

/// ...until there are so many real ones.
pub const JUDGE_REAL: u32 = 30;

/// The thresholds of a judge are set again after so many hours...
pub const JUDGE_REST_HOURS: u32 = 7 * 24;

/// ...from so many of the last observations...
pub const JUDGE_LAST: u32 = 200;

/// ...if there are at least so many.
pub const JUDGE_FEWEST: u32 = 30;

/// A threshold moves only if the mean of both rates gets better by so much. What the judge said before a move no longer
/// counts, and by chance alone another one nearly always seems a little better.
pub const JUDGE_GAIN: f64 = 0.05;

/// A question that a judge answers with less accuracy, which is the mean of its two rates, goes to the other judge...
pub const JUDGE_POOR: f64 = 0.55;

/// ...until it reaches this much. With one line for both, a judge close to it would lose and win the question all the time.
pub const JUDGE_GOOD_AGAIN: f64 = 0.65;

/// The owner has to mark so many of the checks with a yes, and as many of the others, or the marks say nothing of how good
/// a judge is.
pub const JUDGE_MARKED_EACH: u32 = 5;

/// A night has at most so many requests for dreams, whatever the settings say.
pub const MOST_DREAM_REQUESTS: u32 = 50;

/// A recipe is drawn as if it had written so much that was of use and so much that was not before its first dream, because
/// most dreams are of none.
pub const DREAM_BEFORE: (u32, u32) = (1, 3);

/// A phase without a request for so many nights goes first.
pub const DREAM_NIGHTS: i32 = 7;

/// After so many tries in a row in which no model was there, a night has no more dreams...
pub const DREAM_AWAY: u32 = 3;

/// ...nor after so many dreams in a row that failed, for whatever reason: a model that is too slow would be busy for an hour.
pub const DREAM_FAILED: u32 = 3;

/// A day is compared with what the owner did at the other times of so many days before it. Also how long nothing is expected
/// again that was dropped.
pub const FORECAST_DAYS: u32 = 60;

/// With fewer other times there is nothing to compare.
pub const FORECAST_OTHERS: u32 = 4;

/// After fewer checks nothing is decided about a prediction.
pub const FORECAST_FEWEST: u32 = 10;

/// How certain it must be that a prediction does better than its base rate before it gets into prompts. The plan asks for 95%,
/// but with that more than one in ten about every day would be kept although it is worth nothing, if the owner writes little...
pub const FORECAST_KEPT: f64 = 0.97;

/// ...and that it may, or it is dropped.
pub const FORECAST_DROPPED: f64 = 0.8;

/// What is still undecided after so many checks is dropped...
pub const FORECAST_UNDECIDED: u32 = 80;

/// ...and after so many days, however few of them counted.
pub const FORECAST_OLDEST: i32 = 180;

/// How many predictions are checked at most before they are kept or dropped. Each more is one more chance for one without any
/// worth.
pub const FORECAST_OPEN: usize = 10;

/// So many of these at most are about one weekday. It takes ten weeks until the first is decided, and the others would wait for
/// it.
pub const FORECAST_WEEKLY: usize = 5;

/// So many of its newest checks decide whether one that is kept stays. With 20, every second one that is only somewhat better
/// than its base rate would be lost within a year (`tests/forecasts.rs`).
pub const FORECAST_NEWEST: u32 = 30;

/// So many of its newest checks say after each one whether one that is kept has ended...
pub const FORECAST_ENDING: usize = 12;

/// ...if it is less certain by these alone that it does better than its base rate. Otherwise a weekly one would stay for most of
/// a year. With a higher line, one that is still true would often be lost (`tests/forecasts.rs`).
pub const FORECAST_ENDED: f64 = 0.35;

/// How many of its newest checks are looked at after this one, if it is time for that. One that is not kept yet is looked at
/// after 10 checks, 20, 40 and so on: after each check, more than one in ten without any worth would be kept within a year. One
/// that is kept is looked at after each 10.
pub fn forecast_look(checks: u32, is_kept: bool) -> Option<u32> {
    let times = checks / FORECAST_FEWEST;
    let is_time = times > 0 && checks.is_multiple_of(FORECAST_FEWEST) && (is_kept || times.is_power_of_two());
    is_time.then(|| if is_kept { checks.min(FORECAST_NEWEST) } else { checks })
}

/// One day for which a prediction was checked, with what the owner did at the other times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checked {
    pub hit: bool,
    pub others_hit: u32,
    pub others: u32,
}

/// What becomes of a prediction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Outlook {
    pub certainty: f64,
    pub is_kept: bool,
    pub is_dropped: bool,
}

/// What these checks, the oldest first, say of a prediction. Nothing if it is not time to look, or there are too few.
pub fn outlook(checks: &[Checked], is_kept: bool) -> Option<Outlook> {
    if is_kept && checks.len() >= FORECAST_ENDING {
        let certainty = certainty(&checks[checks.len() - FORECAST_ENDING..]);
        if certainty < FORECAST_ENDED {
            return Some(Outlook { certainty, is_kept: false, is_dropped: true });
        }
    }
    let look = forecast_look(u32::try_from(checks.len()).ok()?, is_kept)?;
    let certainty = certainty(&checks[checks.len().saturating_sub(look as usize)..]);
    let stays = certainty >= FORECAST_KEPT || is_kept && certainty >= FORECAST_DROPPED;
    let is_over = checks.len() >= FORECAST_UNDECIDED as usize;
    Some(Outlook { certainty, is_kept: stays, is_dropped: certainty < FORECAST_DROPPED || !stays && is_over })
}

/// That a prediction does better than its base rate, by these checks.
fn certainty(checks: &[Checked]) -> f64 {
    let count = |all: usize| f64::from(u32::try_from(all).unwrap_or(u32::MAX));
    let (all, hits) = (count(checks.len()), count(checks.iter().filter(|check| check.hit).count()));
    // The other times of one day are mostly those of the day before, so they count once and not for each.
    let mean = |of: fn(&Checked) -> f64| checks.iter().map(of).sum::<f64>() / all;
    let rate = mean(|check| f64::from(check.others_hit) / f64::from(check.others.max(1)));
    let others = mean(|check| f64::from(check.others));
    let base = Counts { good: rate * others, bad: (1.0 - rate) * others };
    // `better` begins with one good and one bad one on each side. For ten checks that is much, and speaks for what seldom
    // happens. To begin with two that went as the others did speaks for what happens most of the time. So both have to say it.
    let misses = all - hits;
    let as_others = Counts { good: hits + 2.0 * rate - 1.0, bad: misses + 2.0 * (1.0 - rate) - 1.0 };
    better(base, Counts { good: hits, bad: misses }).min(better(base, as_others))
}

/// The weakest recipe of a phase is replaced once so many more results of the phase are known than at the last time...
pub const DREAM_JUDGED: u32 = 20;

/// ...if it and the best one have so many each...
pub const DREAM_FEWEST: u32 = 5;

/// ...and if it is so certain that the best one is better. Three recipes that are equally good are looked at after each new
/// result, and with this about one of them is replaced in a year (`tests/loop_dreams.rs`).
pub const DREAM_CERTAINTY: f64 = 0.98;

/// A recipe is replaced at once if nothing could be used of at least so many answers in a row. One that says that there is
/// nothing does not count: that is often right, and recipes that are equally good would take turns...
pub const DREAM_UNUSABLE: u32 = 10;

/// ...and if so many would be as unlikely as this, were it no worse than the others. They are looked at all the time. With this,
/// one of three equal recipes goes at most twice in a year, also with a model whose answers can hardly ever be used, and one
/// that is broken soon does (`tests/loop_dreams.rs`).
pub const DREAM_UNUSABLE_BY_CHANCE: f64 = 0.002;

/// Two good answers prove a dream if they ended so many hours apart. They can be of one conversation, because with a messenger
/// there is only one.
pub const DREAM_APART: i64 = 12;

/// After so many days without use, a memory that was dreamt is retired.
pub const DREAM_UNUSED: u32 = 28;

/// So long the results of later dreams wait until it is known of a dream whether it was of use.
pub const DREAM_OPEN: i64 = 180;

/// A recipe that is to be replaced by a copy of the best one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Weakest {
    pub place: usize,
    pub best: usize,
    /// That the best one is better.
    pub certainty: f64,
}

/// Which share of what a recipe writes is of use, as it is assumed before anything is known, and moved by what is.
pub fn dream_mean(Counts { good, bad }: Counts) -> f64 {
    let (useful, useless) = (f64::from(DREAM_BEFORE.0), f64::from(DREAM_BEFORE.1));
    (useful + good) / (useful + useless + good + bad)
}

/// Whether it is the recipe that nothing could be used of so many of its last answers, and not what is the same for all: the
/// model and the memories. `others` are the answers of the other ones in that time, good if something could be used.
pub fn is_unusable(in_a_row: u32, others: Counts) -> bool {
    in_a_row >= DREAM_UNUSABLE && all_fail(in_a_row, others) <= DREAM_UNUSABLE_BY_CHANCE
}

/// By the results of the recipes of a phase, of which so many are `new` since the last replacement. Nothing if they do not say
/// enough.
pub fn weakest(recipes: &[Counts], new: u32) -> Option<Weakest> {
    if new < DREAM_JUDGED {
        return None;
    }
    let known = recipes.iter().enumerate().filter(|(_, of)| of.good + of.bad >= f64::from(DREAM_FEWEST));
    let by_mean = |(_, a): &(usize, &Counts), (_, b): &(usize, &Counts)| dream_mean(**a).total_cmp(&dream_mean(**b));
    let (best, of_best) = known.clone().max_by(by_mean)?;
    let (place, of_weakest) = known.min_by(by_mean)?;
    let certainty = better(*of_weakest, *of_best);
    (place != best && certainty >= DREAM_CERTAINTY).then_some(Weakest { place, best, certainty })
}

/// Between these the numbers of a recipe lie.
pub const DREAM_SEEDS: RangeInclusive<u32> = 4..=12;
pub const DREAM_LOW: RangeInclusive<f64> = 0.0..=0.9;
pub const DREAM_HIGH: RangeInclusive<f64> = 0.1..=1.0;
pub const DREAM_MOST: RangeInclusive<u32> = 1..=5;
pub const DREAM_DAYS_BACK: RangeInclusive<u32> = 7..=90;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rule_waits_for_enough_uses_and_enough_certainty() {
        let holds = |uses, good, bad| SKILL_FAILS.holds(uses, Counts { good, bad }, Rates::EXACT);
        assert!(!holds(4, 0.0, 4.0), "certain at 97%, but after too few uses");
        assert!(holds(5, 0.0, 5.0));
        assert!(!holds(6, 1.0, 5.0), "only 94% certain");
        assert!(holds(7, 1.0, 6.0));
    }

    #[test]
    fn outcomes_that_count_half_are_whole_uses() {
        // Four times relied on without success is no more than two times misled.
        assert!(!MEMORY_HARMS.holds(4, Counts { good: 0.0, bad: 2.0 }, Rates::EXACT));
        assert!(MEMORY_HARMS.holds(4, Counts { good: 0.0, bad: 4.0 }, Rates::EXACT));
        assert!(MEMORY_HARMS.holds(8, Counts { good: 0.0, bad: 4.0 }, Rates::EXACT));
    }

    /// One that is always wrong says nothing that the arithmetic could use either.
    #[test]
    fn no_rule_holds_with_judges_that_are_no_better_than_chance() {
        let counts = Counts { good: 0.0, bad: 50.0 };
        for (accepts_good, catches_bad) in [(1.0, 0.0), (0.0, 1.0), (0.5, 0.5), (0.2, 0.3), (0.0, 0.0)] {
            assert!(
                !SKILL_FAILS.holds(50, counts, Rates { accepts_good, catches_bad }),
                "{accepts_good} {catches_bad}"
            );
        }
        assert!(SKILL_FAILS.holds(50, counts, Rates { accepts_good: 0.6, catches_bad: 0.5 }));
    }

    #[test]
    fn a_lenient_judge_moves_the_line() {
        let counts = Counts { good: 4.0, bad: 10.0 };
        assert!(!SKILL_FAILS.holds(14, counts, Rates::EXACT));
        assert!(SKILL_FAILS.holds(14, counts, Rates { accepts_good: 1.0, catches_bad: 0.5 }));
    }
}
