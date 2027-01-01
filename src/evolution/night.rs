//! The night: once in each one Kuang cleans up, in small steps that give way to runs.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration as StdDuration;

use jiff::civil::Time;
use serde::{Deserialize, Deserializer};
use time::{Duration, OffsetDateTime};
use tokio::sync::{Mutex, watch};
use tokio::time::Instant;

use super::sweep::Workspace;
use crate::background::when::{clock, local_time};
use crate::dream::{Dreams, Went as Dreamt};
use crate::engine::prompt::zoned;
use crate::error::Error;
use crate::files::Files;
use crate::memory::librarian::{Did, Job, Planned};
use crate::memory::pairs::{Pairs, Went};
use crate::store::{Night, Store};

/// Steps, what a judge was shown, hidden conversations of workers, their notes, files, and what came and went by a
/// messenger.
const KEPT: Duration = Duration::days(90);
const CHECKS_KEPT: Duration = Duration::days(180);
/// After so many months without having been of use, a memory is retired.
const UNUSED: u32 = 6;
/// So long after the last message of a chat it is quiet, and a night that was missed is made up.
const QUIET: Duration = Duration::hours(1);
/// After so long without any run or night the clock may be wrong. Also how long a deleted thing can be brought back, the
/// shortest time after which anything goes.
const GAP: Duration = Duration::days(30);
/// So long after the update the first night of all is not made up.
const FIRST_WAITS: Duration = Duration::days(3);
/// A file is saved before the row that names it.
const NEW_FILE: Duration = Duration::days(1);
/// How long one step goes on.
const STEP: StdDuration = StdDuration::from_secs(1);
/// How long a night that somebody has asked for goes on whatever the clock says, and how long they wait for it.
pub(crate) const LONGEST: StdDuration = StdDuration::from_secs(2 * 60 * 60);

/// From when to when it is night, by the local time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    from: Time,
    to: Time,
}

/// One night as it was or will be.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Span {
    /// The date on which it begins.
    day: String,
    from: OffsetDateTime,
    to: OffsetDateTime,
}

impl Default for Window {
    fn default() -> Self {
        Self { from: Time::constant(1, 0, 0, 0), to: Time::constant(6, 0, 0, 0) }
    }
}

impl<'de> Deserialize<'de> for Window {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let text = String::deserialize(from)?;
        // Without the value, as with every other setting.
        let sentence = "app.evolution.night is not two different times of a day; write it as 01:00-06:00";
        Self::read(&text).ok_or_else(|| serde::de::Error::custom(sentence))
    }
}

impl Window {
    fn read(text: &str) -> Option<Self> {
        let (from, to) = text.split_once('-')?;
        let (from, to) = (clock(from).ok()?, clock(to).ok()?);
        (from != to).then_some(Self { from, to })
    }

    /// When the night that it is now ends. Nothing by day.
    pub(crate) fn end_if_in(self, now: OffsetDateTime, timezone: &str) -> Option<OffsetDateTime> {
        self.last(now, timezone).map(|(night, _)| night.to).filter(|end| now < *end)
    }

    /// When the next night begins.
    pub(crate) fn next(self, now: OffsetDateTime, timezone: &str) -> Option<OffsetDateTime> {
        self.last(now, timezone).map(|(_, next)| next)
    }

    /// The last night that has begun, and when the next one begins.
    ///
    /// Where the clocks go forward in the night, it can be over before it has begun. Then it is made up.
    fn last(self, now: OffsetDateTime, timezone: &str) -> Option<(Span, OffsetDateTime)> {
        let (local, _) = zoned(now, timezone);
        let zone = local.time_zone();
        let mut day = local.date().tomorrow().ok()?;
        let mut next = local_time(day, self.from, zone)?;
        loop {
            let from = local_time(day, self.from, zone)?;
            if from <= now {
                let last = if self.from < self.to { day } else { day.tomorrow().ok()? };
                return Some((Span { day: day.to_string(), from, to: local_time(last, self.to, zone)? }, next));
            }
            next = from;
            day = day.yesterday().ok()?;
        }
    }
}

/// What is done in a night, in this order: a file only goes once no row names it any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Questions,
    Runs,
    Checks,
    Stale,
    Memories,
    Skills,
    Tasks,
    Sent,
    Received,
    Files,
    Inbox,
    Contents,
    Notes,
    /// The last ones can fail for long, because they ask a model.
    Pairs,
    /// After the pairs, so that nothing is made of two memories that say the same.
    Dreams,
}

impl Part {
    const ALL: [Self; 15] = [
        Self::Questions,
        Self::Runs,
        Self::Checks,
        Self::Stale,
        Self::Memories,
        Self::Skills,
        Self::Tasks,
        Self::Sent,
        Self::Received,
        Self::Files,
        Self::Inbox,
        Self::Contents,
        Self::Notes,
        Self::Pairs,
        Self::Dreams,
    ];

    /// As it stands in the table `nights`.
    fn name(self) -> &'static str {
        match self {
            Self::Questions => "questions",
            Self::Runs => "runs",
            Self::Checks => "checks",
            Self::Stale => "stale",
            Self::Memories => "memories",
            Self::Skills => "skills",
            Self::Tasks => "tasks",
            Self::Sent => "sent",
            Self::Received => "received",
            Self::Files => "files",
            Self::Inbox => "inbox",
            Self::Contents => "contents",
            Self::Notes => "notes",
            Self::Pairs => "pairs",
            Self::Dreams => "dreams",
        }
    }

    /// Another version may have left a name that is not known here.
    fn named(name: &str) -> Self {
        Self::ALL.into_iter().find(|part| part.name() == name).unwrap_or(Self::Questions)
    }

    fn next(self) -> Option<Self> {
        Self::ALL.into_iter().skip_while(|part| *part != self).nth(1)
    }
}

/// The name of a part of the night for people. A newer server may have others.
pub(crate) fn in_words(name: &str) -> &str {
    match name {
        "questions" => "Questions given up",
        "runs" => "Runs whose steps were deleted",
        "checks" => "Runs whose checks were deleted",
        "stale" => "Memories retired because nothing used them",
        "memories" => "Memories deleted for good",
        "skills" => "Skills deleted for good",
        "tasks" => "Tasks deleted for good",
        "sent" => "Sent messages deleted",
        "received" => "Received messages deleted",
        "files" => "Files deleted from conversations",
        "inbox" => "Copies deleted from the inbox",
        "contents" => "Contents of files deleted",
        "notes" => "Notes of workers deleted",
        "pairs" => "Pairs of memories compared",
        "dreams" => "Dreams",
        other => other,
    }
}

/// What a night has done, by the names of its parts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NightReport {
    /// How much of what. A part that had nothing to do is missing.
    pub done: BTreeMap<&'static str, u64>,
    /// Those that are not done, in their order. None once nothing is due any more.
    pub left: Vec<&'static str>,
    /// Why Kuang has dreamt less than it could have, if it has: sentences.
    pub undreamt: Option<String>,
}

/// The nights that somebody asks for, for the housekeeping, which does them, and for those who wait. The clones are all
/// the same.
#[derive(Clone)]
pub struct Nights(Arc<watch::Sender<Asked>>);

#[derive(Default)]
struct Asked {
    /// Until when a night is wanted at once.
    until: Option<Instant>,
    /// The housekeeping has begun with that one, or was at it already.
    begun: bool,
    at: Option<Part>,
    done: BTreeMap<&'static str, u64>,
    /// How many have ended, and what the last one of them has done.
    ended: u64,
    last: NightReport,
    /// Those of the ones that have asked for this one, and for the last one that had any, with what that has done.
    keys: HashSet<String>,
    answered: (HashSet<String>, NightReport),
    /// Somebody has asked, and the housekeeping has not seen it yet.
    woken: bool,
}

impl Default for Nights {
    fn default() -> Self {
        Self(Arc::new(watch::channel(Asked::default()).0))
    }
}

impl Nights {
    /// Asks for a night, or joins one that is asked for already, and waits until nothing is due any more, but no longer
    /// than that night is wanted. It goes on when the caller is gone. `nudge` wakes the housekeeping.
    ///
    /// Who has lost the answer and asks again with the same key gets what that night has done, also if it has ended.
    pub(crate) async fn done(&self, longest: StdDuration, key: Option<String>, nudge: impl FnOnce()) -> NightReport {
        let (mut until, mut before) = (Instant::now(), 0);
        let mut answered = None;
        // All at once, or the night that has the key could end between looking for it and asking for another one.
        self.0.send_if_modified(|asked| {
            if key.as_ref().is_some_and(|key| asked.answered.0.contains(key)) {
                answered = Some(asked.answered.1.clone());
                return false;
            }
            until = asked.until.filter(|until| *until > Instant::now()).unwrap_or_else(|| {
                asked.begun = false;
                asked.keys.clear();
                Instant::now() + longest
            });
            asked.until = Some(until);
            asked.keys.extend(key);
            asked.woken = true;
            before = asked.ended;
            true
        });
        if let Some(answered) = answered {
            return answered;
        }
        nudge();
        let mut changes = self.0.subscribe();
        let ended = tokio::time::timeout_at(until, changes.wait_for(|asked| asked.ended > before));
        if let Ok(Ok(asked)) = ended.await {
            return asked.last.clone();
        }
        self.so_far()
    }

    /// As the report of a night that ends now.
    pub(crate) fn so_far(&self) -> NightReport {
        let asked = self.0.borrow();
        let at = asked.at.unwrap_or(Part::Questions);
        let left = Part::ALL.into_iter().skip_while(|part| *part != at).map(Part::name).collect();
        NightReport { done: asked.done.clone(), left, undreamt: None }
    }

    /// Whether one is wanted now, and whether it has begun.
    fn wanted(&self) -> Option<bool> {
        let asked = self.0.borrow();
        asked.until.filter(|until| *until > Instant::now()).map(|_| asked.begun)
    }

    fn begin(&self) {
        self.0.send_modify(|asked| asked.begun = true);
    }

    fn note(&self, part: Part, done: u64) {
        self.0.send_modify(|asked| {
            asked.at = Some(part);
            if done > 0 {
                *asked.done.entry(part.name()).or_default() += done;
            }
        });
    }

    /// Whether somebody has asked since this was last called.
    fn is_woken(&self) -> bool {
        self.0.send_if_modified(|asked| std::mem::take(&mut asked.woken))
    }

    fn end(&self, left: Vec<&'static str>, undreamt: Option<String>) {
        self.0.send_modify(|asked| {
            // It was planned before anybody asked, so what they asked for is still to come.
            if !asked.begun && asked.until.is_some_and(|until| until > Instant::now()) {
                return;
            }
            asked.last = NightReport { done: std::mem::take(&mut asked.done), left, undreamt };
            if !asked.keys.is_empty() {
                asked.answered = (std::mem::take(&mut asked.keys), asked.last.clone());
            }
            (asked.until, asked.at) = (None, None);
            asked.ended += 1;
        });
    }
}

pub struct HousekeepingParts {
    pub store: Store,
    pub files: Files,
    pub workspace: PathBuf,
    pub window: Window,
    pub timezone: String,
    /// Whether anything still asks a judge how runs went.
    pub asks: bool,
    /// Whether one is asked if a skill has caused a failure. That needs no checks of answers.
    pub asks_causes: bool,
    pub nights: Nights,
    /// Whether memories that nothing uses are retired.
    pub retires: bool,
    /// Nothing if no memories are merged.
    pub pairs: Option<Pairs>,
    /// Nothing if Kuang does not dream.
    pub dreams: Option<Dreams>,
}

/// Deletes what was kept for long enough, looks through the memories, and dreams. A night in which the server was off is made up
/// once it is quiet, but the first one of all only after some days.
pub struct Housekeeping {
    parts: HousekeepingParts,
    workspace: Workspace,
    planned: Planned<Step>,
    /// What is still to be looked at in the folder of this part.
    names: Mutex<Option<(Part, VecDeque<String>)>>,
    /// Whether some are left for another night.
    pairs_wait: AtomicBool,
    dreams_ended: Mutex<DreamsEnded>,
}

/// How the dreaming of the last night has ended.
#[derive(Default)]
struct DreamsEnded {
    /// Another try can help.
    waits: bool,
    why: Option<String>,
}

enum Step {
    Do(String, Part),
    /// Nothing may go in this night.
    Leave(String),
    /// Nothing is due before.
    Wait(OffsetDateTime),
}

impl Housekeeping {
    pub fn new(parts: HousekeepingParts) -> Self {
        let workspace = Workspace::new(parts.workspace.clone());
        Self {
            parts,
            workspace,
            planned: Planned::default(),
            names: Mutex::default(),
            pairs_wait: AtomicBool::default(),
            dreams_ended: Mutex::default(),
        }
    }

    async fn plan(&self, now: OffsetDateTime) -> Result<Step, Error> {
        let HousekeepingParts { store, window, timezone, nights, .. } = &self.parts;
        let (night, next) = window.last(now, timezone).ok_or(Error::Impossible)?;
        let wanted = nights.wanted();
        let is_asked = wanted == Some(false);
        let part = match store.night(&night.day).await? {
            _ if is_asked => None,
            Night::Done => return Ok(Step::Wait(next)),
            Night::NotBegun => None,
            Night::At(name) => Some(Part::named(&name)),
        };
        if wanted.is_none() && now >= night.to {
            // What the first one deletes was kept for good until then, and the owner is to have some time to save it. But a
            // server can be off in every night.
            if part.is_none() && store.is_new_to_nights(now - FIRST_WAITS).await? {
                return Ok(Step::Wait(next));
            }
            if let Some(last) = store.last_chatted(now - QUIET).await? {
                return Ok(Step::Wait(next.min(last + QUIET)));
            }
        }
        if part.is_none() && store.has_gap(&night.day, now - GAP, now).await? {
            return Ok(Step::Leave(night.day));
        }
        // It has its day from the clock all the same, so that a stop loses nothing of it.
        if is_asked {
            store.reopen_night(&night.day, Part::Questions.name()).await?;
            // What has come since they were listed is a part of it too.
            *self.names.lock().await = None;
            if let Some(pairs) = &self.parts.pairs {
                pairs.begin_again().await;
            }
            if let Some(dreams) = &self.parts.dreams {
                dreams.begin_again(&night.day).await?;
            }
            nights.begin();
        }
        Ok(Step::Do(night.day, part.unwrap_or(Part::Questions)))
    }

    /// Does a little of it, and says how much that was. Nothing once nothing of it is left.
    async fn go_on(&self, day: &str, part: Part, now: OffsetDateTime) -> Result<Option<u64>, Error> {
        let store = &self.parts.store;
        let (kept, checks_kept) = (now - KEPT, now - CHECKS_KEPT);
        let done = match part {
            Part::Questions => {
                let waits = |asks| if asks { checks_kept } else { kept };
                store.end_old_questions(waits(self.parts.asks), waits(self.parts.asks_causes)).await?
            }
            Part::Runs => store.empty_runs(kept, now).await?,
            Part::Checks => store.delete_checks(checks_kept, now).await?,
            Part::Stale => usize::from(self.parts.retires && store.retire_unused(UNUSED, now).await?),
            Part::Memories => store.purge_memories(now).await?,
            Part::Skills => store.purge_skills(now).await?,
            Part::Tasks => store.purge_tasks(now).await?,
            Part::Sent => store.delete_sent(kept).await?,
            Part::Received => store.delete_received(kept).await?,
            Part::Files => store.delete_files(kept).await?,
            Part::Pairs => {
                let went = match &self.parts.pairs {
                    Some(pairs) => pairs.next(day, now).await?,
                    None => Went::Over,
                };
                self.pairs_wait.store(went == Went::Waits, Ordering::Relaxed);
                // It goes on, and the night does not count it among the compared ones.
                if went == Went::Unanswered {
                    return Ok(Some(0));
                }
                usize::from(went == Went::Asked)
            }
            Part::Dreams => {
                let went = match &self.parts.dreams {
                    Some(dreams) => dreams.next(day, now).await?,
                    None => Dreamt::Over(None),
                };
                let (waits, why) = match went {
                    Dreamt::Dreamt => return Ok(Some(1)),
                    Dreamt::Passed => return Ok(Some(0)),
                    Dreamt::Over(why) => (false, why),
                    Dreamt::Away(why) => (true, Some(why)),
                };
                if let Some(why) = &why {
                    tracing::info!(day, why, "this night has no more dreams");
                }
                *self.dreams_ended.lock().await = DreamsEnded { waits, why };
                return Ok(None);
            }
            Part::Inbox | Part::Contents | Part::Notes => return self.sweep(part, now).await,
        };
        Ok(u64::try_from(done).ok().filter(|done| *done > 0))
    }

    /// Looks at one name of the folder.
    async fn sweep(&self, part: Part, now: OffsetDateTime) -> Result<Option<u64>, Error> {
        let HousekeepingParts { store, files, .. } = &self.parts;
        let mut names = self.names.lock().await;
        if !matches!(&*names, Some((of, _)) if *of == part) {
            let found = match part {
                Part::Inbox => self.workspace.inbox().await,
                Part::Notes => self.workspace.notes().await,
                _ => files.names().await,
            };
            *names = Some((part, found.into()));
        }
        let Some((_, left)) = &mut *names else { return Ok(None) };
        let Some(name) = left.front() else {
            *names = None;
            return Ok(None);
        };
        let new = now - NEW_FILE;
        let is_gone = match part {
            Part::Inbox => self.workspace.sweep_inbox(store, files, name, new).await?,
            Part::Notes => self.workspace.sweep_notes(store, name, now - KEPT).await?,
            _ => files.sweep(store, name, new).await?,
        };
        left.pop_front();
        Ok(Some(u64::from(is_gone)))
    }
}

impl Job for Housekeeping {
    fn name(&self) -> &'static str {
        "housekeeping"
    }

    fn is_asked_for(&self) -> bool {
        self.parts.nights.is_woken()
    }

    /// Most of it asks none, but nobody waits for it, and it writes a lot.
    async fn wants_model(&self, now: OffsetDateTime) -> Result<bool, Error> {
        let step = self.plan(now).await?;
        let is_due = !matches!(step, Step::Wait(_));
        self.planned.keep(now, Some(step));
        Ok(is_due)
    }

    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        let step = match self.planned.take(now).flatten() {
            Some(step) => step,
            None => self.plan(now).await?,
        };
        let (day, mut part) = match step {
            Step::Do(day, part) => (day, part),
            Step::Leave(day) => {
                let HousekeepingParts { store, nights, .. } = &self.parts;
                // The next one finds it, and goes on.
                store.night_at(&day, Part::Questions.name()).await?;
                store.end_night(&day, now).await?;
                nights.begin();
                nights.end(Part::ALL.into_iter().map(Part::name).collect(), None);
                tracing::warn!(
                    day,
                    "nothing is known of the last 30 days, so the clock may be wrong: nothing is deleted until the next night"
                );
                return Ok(Did::Something);
            }
            Step::Wait(until) => return Ok(Did::NotBefore(until)),
        };
        let HousekeepingParts { store, nights, .. } = &self.parts;
        if part == Part::Questions {
            // From now on it is made up if it is not done in time.
            store.night_at(&day, part.name()).await?;
        }
        let started = Instant::now();
        while started.elapsed() < STEP {
            nights.note(part, 0);
            if let Some(done) = self.go_on(&day, part, now).await? {
                nights.note(part, done);
                store.note_night(&day, part.name(), done).await?;
                continue;
            }
            match part.next() {
                Some(next) => {
                    store.night_at(&day, next.name()).await?;
                    part = next;
                }
                None => {
                    store.end_night(&day, now).await?;
                    let DreamsEnded { waits, why } = std::mem::take(&mut *self.dreams_ended.lock().await);
                    let left = [(Part::Pairs, self.pairs_wait.load(Ordering::Relaxed)), (Part::Dreams, waits)];
                    nights
                        .end(left.into_iter().filter(|(_, waits)| *waits).map(|(part, _)| part.name()).collect(), why);
                    tracing::info!(day, "the housekeeping of this night is done");
                    return Ok(Did::Something);
                }
            }
        }
        Ok(Did::Something)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use time::macros::datetime;

    use super::*;

    fn span(window: &str, now: OffsetDateTime, zone: &str) -> (String, OffsetDateTime, OffsetDateTime, OffsetDateTime) {
        let (Span { day, from, to }, next) = Window::read(window).unwrap().last(now, zone).unwrap();
        (day, from, to, next)
    }

    #[test]
    fn a_night_begins_and_ends_by_the_local_clock() {
        let now = datetime!(2026-12-31 00:00 UTC);
        let of_31 = ("2026-12-31".into(), now, datetime!(2026-12-31 05:00 UTC), datetime!(2027-01-01 00:00 UTC));
        assert_eq!(span("01:00-06:00", now, "Europe/Berlin"), of_31);
        let before = now - Duration::seconds(1);
        let of_30 = ("2026-12-30".into(), datetime!(2026-12-30 00:00 UTC), datetime!(2026-12-30 05:00 UTC), now);
        assert_eq!(span("01:00-06:00", before, "Europe/Berlin"), of_30);
    }

    #[test]
    fn a_night_can_go_past_midnight() {
        let (from, to) = (datetime!(2026-12-30 22:00 UTC), datetime!(2026-12-31 04:00 UTC));
        let expected = ("2026-12-30".into(), from, to, datetime!(2026-12-31 22:00 UTC));
        assert_eq!(span("22:00-04:00", datetime!(2026-12-31 03:00 UTC), "UTC"), expected);
    }

    #[test]
    fn a_night_is_an_hour_shorter_or_longer_when_the_clocks_change() {
        let (_, from, to, _) = span("01:00-06:00", datetime!(2026-03-29 12:00 UTC), "Europe/Berlin");
        assert_eq!((from, to - from), (datetime!(2026-03-29 00:00 UTC), Duration::hours(4)));
        let (_, from, to, _) = span("01:00-06:00", datetime!(2026-10-25 12:00 UTC), "Europe/Berlin");
        assert_eq!((from, to - from), (datetime!(2026-10-24 23:00 UTC), Duration::hours(6)));
    }

    #[test]
    fn a_night_begins_once_when_its_first_hour_is_skipped_or_comes_twice() {
        let zone = "Europe/Berlin";
        // 02:30 is not there, and moves on to 03:30.
        let (day, from, to, next) = span("02:30-06:00", datetime!(2026-03-29 01:30 UTC), zone);
        assert_eq!(
            (day.as_str(), from, to),
            ("2026-03-29", datetime!(2026-03-29 01:30 UTC), datetime!(2026-03-29 04:00 UTC))
        );
        assert_eq!(next, datetime!(2026-03-30 00:30 UTC));
        // It would be over before, so it is made up.
        let (_, from, to, _) = span("02:30-03:15", datetime!(2026-03-29 02:00 UTC), zone);
        assert!(to < from);
        for now in [datetime!(2026-10-25 00:30 UTC), datetime!(2026-10-25 01:30 UTC)] {
            let (day, from, ..) = span("02:30-06:00", now, zone);
            assert_eq!((day.as_str(), from), ("2026-10-25", datetime!(2026-10-25 00:30 UTC)));
        }
    }

    #[test]
    fn only_two_different_times_are_a_night() {
        for text in ["", "01:00", "01:00-", "01:00-01:00", "25:00-06:00", "1-6", "01:00-06:00-07:00"] {
            assert_eq!(Window::read(text), None, "{text}");
        }
        assert_eq!(Window::read("01:00 - 06:00"), Some(Window::default()));
    }
}
