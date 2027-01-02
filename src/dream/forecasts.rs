//! Predictions after they were made: whether each came true on a day, and whether it does so more often than the same thing
//! happens at other times. Nobody asks a model for that.
//!
//! All of it goes by the clock of the owner. A period belongs to the day on which it begins, also if it ends after midnight, and
//! is from one time on the clock to the other, however long that is when the clocks change. One that they skip as a whole was
//! never there.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use jiff::ToSpan;
use jiff::civil::{Date, DateTime, Time, Weekday};
use jiff::tz::TimeZone;
use oc_kit::OcError;
use time::{Duration, OffsetDateTime};

use super::{Event, Form};
use crate::background::when::local_time;
use crate::engine::prompt::zoned;
use crate::error::Error;
use crate::evolution::rules::{Checked, FORECAST_DAYS, FORECAST_OTHERS};
use crate::memory::alike::Aim;
use crate::memory::librarian::{Did, Job};
use crate::memory::valid::own_words;
use crate::store::{Forecast, Store, Wrote};

/// So long after the start nothing is checked, because the messengers bring then what came while the server was off.
pub(crate) const AFTER_START: Duration = Duration::minutes(5);
/// A prompt has what begins within so many hours, besides what is for the same day.
const COMING_HOURS: i64 = 12;
/// What a message is about stands at its start, and somebody can have pasted a whole book.
const CHARS_READ: usize = 4_000;
const MINUTES_OF_DAY: i64 = 24 * 60;

const WEEKDAYS: [(&str, Weekday); 7] = [
    ("mon", Weekday::Monday),
    ("tue", Weekday::Tuesday),
    ("wed", Weekday::Wednesday),
    ("thu", Weekday::Thursday),
    ("fri", Weekday::Friday),
    ("sat", Weekday::Saturday),
    ("sun", Weekday::Sunday),
];

pub(super) fn names_of_weekdays() -> impl Iterator<Item = &'static str> {
    WEEKDAYS.iter().map(|(name, _)| *name)
}

pub(super) fn name_of(weekday: Weekday) -> &'static str {
    WEEKDAYS.iter().find(|(_, of)| *of == weekday).map_or("", |(name, _)| name)
}

/// So long a check waits for a messenger that is away, counted from the end of the day.
const LONGEST_AWAY: Duration = Duration::days(3);

/// A message of the owner.
#[derive(Debug, Clone, PartialEq)]
pub struct Said {
    /// By the clock of the owner.
    pub(crate) at: DateTime,
    pub(crate) about: Aim,
    thread: i64,
    run: i64,
    /// Most likely an answer to something that Kuang has said by itself, so it shows nothing of what the owner does.
    pub(crate) is_answer: bool,
}

/// The prompt of a run has named a prediction for this day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
    pub thread: i64,
    pub run: i64,
    pub day: Date,
}

impl Said {
    pub fn new(at: DateTime, content: &str) -> Self {
        let words: String = own_words(content).chars().take(CHARS_READ).collect();
        Self { at, about: Aim::of(&words), thread: 0, run: 0, is_answer: false }
    }

    /// By the clock of the owner.
    pub fn at(&self) -> DateTime {
        self.at
    }

    /// Where it was written.
    #[must_use]
    pub fn inside(self, thread: i64, run: i64) -> Self {
        Self { thread, run, ..self }
    }
}

/// From the first time up to the second, without that.
type Period = (DateTime, DateTime);
/// The same in minutes.
type Span = (i64, i64);

impl Form {
    /// From 0 to less than a day. None at all if it ends when it begins.
    pub(super) fn minutes(&self) -> i64 {
        (minute_of(self.to) - minute_of(self.from)).rem_euclid(MINUTES_OF_DAY)
    }

    /// Whether both are about the owner writing, or about it with a word in common.
    fn has_event_of(&self, other: &Self) -> bool {
        let words = |form: &Self| Aim::of(&form.words.join(" "));
        self.what == other.what && (self.what == Event::Message || words(self).has_word_of(&words(other)))
    }

    /// Whether the other one expects nearly the same: the same event, on most of the weekdays of both, and there at least half of
    /// the longer period. A wide one must not stand in the way of a narrow one, which says more.
    pub(crate) fn is_near(&self, other: &Self) -> bool {
        let days = |form: &Self| -> Vec<i64> {
            let is_on = |name: &str| form.weekdays.iter().any(|of| of == name);
            (0..).zip(names_of_weekdays()).filter(|(_, name)| is_on(name)).map(|(day, _)| day).collect()
        };
        let start = |form: &Self, day: i64| day * MINUTES_OF_DAY + minute_of(form.from);
        let longer = self.minutes().max(other.minutes());
        let (own, others) = (days(self), days(other));
        let is_shared = |one: &&i64| {
            // One can begin after midnight within the other one of the day before.
            [**one - 1, **one, **one + 1].into_iter().filter(|day| others.contains(&day.rem_euclid(7))).any(|day| {
                let (one, of) = (start(self, **one), start(other, day));
                let common = (one + self.minutes()).min(of + other.minutes()) - one.max(of);
                common * 2 >= longer
            })
        };
        self.has_event_of(other) && own.iter().filter(is_shared).count() * 2 > own.len().max(others.len())
    }

    pub(crate) fn is_weekly(&self) -> bool {
        self.weekdays.len() == 1
    }

    pub(crate) fn applies_on(&self, day: Date) -> bool {
        self.weekdays.iter().any(|name| name == name_of(day.weekday()))
    }

    fn period_on(&self, day: Date) -> Option<Period> {
        let start = day.to_datetime(self.from);
        Some((start, start.checked_add(self.minutes().minutes()).ok()?))
    }

    /// When what it expects has happened, in the order of the messages, and when a topic came up in messages that do not count:
    /// answers to what Kuang has said by itself, and what comes after the prompt of the same thread has named the topic for that
    /// day. It can have come up for that reason.
    pub(super) fn events(&self, said: &[Said], named: &[Named]) -> (Vec<DateTime>, Vec<DateTime>) {
        let words = Aim::of(&self.words.join(" "));
        let is_prompted = |said: &Said| {
            named.iter().filter(|named| named.thread == said.thread && named.run < said.run).any(|named| {
                let is_in_period = |(start, end): Period| start <= said.at && said.at < end;
                said.at.date() == named.day || self.period_on(named.day).is_some_and(is_in_period)
            })
        };
        let (mut events, mut left_out) = (Vec::new(), Vec::new());
        for said in said {
            match self.what {
                Event::Message if !said.is_answer => events.push(said.at),
                Event::Topic if said.about.has_word_of(&words) => {
                    let of = if said.is_answer || is_prompted(said) { &mut left_out } else { &mut events };
                    of.push(said.at);
                }
                _ => {}
            }
        }
        (events, left_out)
    }

    /// Whether this time lies in a period that it is about.
    pub(super) fn covers(&self, at: DateTime) -> bool {
        let days = [Some(at.date()), at.date().yesterday().ok()];
        days.into_iter()
            .flatten()
            .filter(|day| self.applies_on(*day))
            .any(|day| self.period_on(day).is_some_and(|(start, end)| start <= at && at < end))
    }

    /// The hours of its period in which the owner writes, and the other ones of the same date in parts that are each as long as
    /// these. In minutes since the beginning of the day.
    ///
    /// The others are of one date, because a day is looked at only if something was written on it, and nobody knows that of the
    /// next one. Of a period in which the owner hardly ever writes all hours count, or one that is no longer true would never be
    /// found out.
    fn times(&self, hours: &[bool; 24]) -> (Vec<Span>, Vec<Vec<Span>>) {
        let is_awake = |minute: &i64| usize::try_from(minute / 60 % 24).is_ok_and(|hour| hours[hour]);
        let together = |part: &[i64]| -> Vec<Span> {
            part.chunk_by(|one, next| one + 1 == *next).map(|of| (of[0], of[of.len() - 1] + 1)).collect()
        };
        let (start, end) = (minute_of(self.from), minute_of(self.from) + self.minutes());
        let awake: Vec<i64> = (start..end).filter(is_awake).collect();
        let own = if awake.is_empty() { (start..end).collect() } else { awake };
        let after = end.min(MINUTES_OF_DAY)..MINUTES_OF_DAY;
        let others: Vec<i64> = after.chain((end - MINUTES_OF_DAY).max(0)..start).filter(is_awake).collect();
        (together(&own), others.chunks_exact(own.len().max(1)).map(together).collect())
    }

    /// The period that is under way, or else the next one that begins on this day or in the coming hours.
    fn coming(&self, now: OffsetDateTime, timezone: &str) -> Option<Coming> {
        let (local, _) = zoned(now, timezone);
        let (today, zone) = (local.date(), local.time_zone());
        let days = [today.yesterday().ok()?, today, today.tomorrow().ok()?];
        days.into_iter().filter(|day| self.applies_on(*day)).find_map(|day| {
            let (start, end) = moments(self.period_on(day)?, zone)?;
            let is_near = day <= today || start < now + Duration::hours(COMING_HOURS);
            (start < end && now < end && is_near).then_some(Coming { day, start, end })
        })
    }

    /// The first day after this one that it is about, if that is over, with its period. Before that the owner can still write
    /// on it, and then it counts.
    fn next_day(&self, after: Date, now: OffsetDateTime, zone: &TimeZone) -> Option<Date> {
        let days = after
            .series(1.day())
            .skip(1)
            .take_while(|day| local_time(*day, self.from, zone).is_some_and(|at| at < now));
        let day = days.into_iter().find(|day| self.applies_on(*day))?;
        let (_, end) = moments(self.period_on(day)?, zone)?;
        (end.max(local_time(day.tomorrow().ok()?, Time::midnight(), zone)?) <= now).then_some(day)
    }
}

#[derive(Debug, Clone, Copy)]
struct Coming {
    /// On which the period begins.
    day: Date,
    start: OffsetDateTime,
    end: OffsetDateTime,
}

fn minute_of(time: Time) -> i64 {
    i64::from(time.hour()) * 60 + i64::from(time.minute())
}

/// Those in which the owner writes, from the hours and days in which they have. Without the rarest, as far as these hold one in
/// ten of all together: after one sleepless night in two months the other nights would speak for whatever is about the daytime.
fn waking_hours(written: &HashSet<(i8, Date)>) -> [bool; 24] {
    let mut counts = [0; 24];
    for (hour, _) in written {
        counts[usize::try_from(*hour).unwrap_or_default()] += 1;
    }
    let up_to = |most: usize| counts.iter().filter(|count| **count <= most).sum::<usize>();
    counts.map(|count| count > 0 && up_to(count) * 10 > written.len())
}

/// What the clocks skip between these days.
fn skipped(from: Date, until: Date, zone: &TimeZone) -> Vec<Period> {
    let Ok(start) = zone.to_zoned_datetime(from.to_datetime(Time::midnight())) else { return Vec::new() };
    let mut before = start.offset();
    let changes = zone.following(start.timestamp()).map(|change| {
        let skipped = (before.to_datetime(change.timestamp()), change.offset().to_datetime(change.timestamp()));
        before = change.offset();
        skipped
    });
    changes.take_while(|(start, _)| start.date() <= until).filter(|(start, end)| start < end).collect()
}

fn moments((start, end): Period, zone: &TimeZone) -> Option<(OffsetDateTime, OffsetDateTime)> {
    Some((local_time(start.date(), start.time(), zone)?, local_time(end.date(), end.time(), zone)?))
}

/// Periods in which something has happened, among all.
#[derive(Debug, Clone, Copy, Default)]
struct Side {
    hit: u32,
    all: u32,
}

impl Side {
    fn add(&mut self, hit: Option<bool>) {
        self.all += u32::from(hit.is_some());
        self.hit += u32::from(hit == Some(true));
    }

    fn rate(self) -> f64 {
        f64::from(self.hit) / f64::from(self.all.max(1))
    }
}

/// What a prediction is checked with on a day: what the owner has written in the 60 days before it and on it. In minutes since
/// the first midnight, because there are many periods to look at.
struct Days<'a> {
    form: &'a Form,
    first: Date,
    /// On which the owner has written.
    written: HashSet<Date>,
    events: Vec<i64>,
    /// When a topic came up in messages that do not count.
    left_out: Vec<i64>,
    /// What the clocks have skipped.
    gaps: Vec<Span>,
    own: Vec<Span>,
    others: Vec<Vec<Span>>,
}

impl<'a> Days<'a> {
    /// `said` is in order.
    fn new(form: &'a Form, said: &[Said], named: &[Named], day: Date, zone: &TimeZone) -> Option<Self> {
        let first = day.checked_sub(i64::from(FORECAST_DAYS).days()).ok()?;
        let (mut written, mut in_hours) = (HashSet::new(), HashSet::new());
        let counting = said.iter().filter(|said| !said.is_answer).map(|said| said.at);
        for at in counting.filter(|at| (first..=day).contains(&at.date())) {
            written.insert(at.date());
            if at.date() < day {
                in_hours.insert((at.hour(), at.date()));
            }
        }
        let place = |at: DateTime| {
            Some(i64::from(at.date().since(first).ok()?.get_days()) * MINUTES_OF_DAY + minute_of(at.time()))
        };
        let (events, left_out) = form.events(said, named);
        let [events, left_out] = [events, left_out].map(|of| of.into_iter().filter_map(place).collect::<Vec<i64>>());
        let gaps = skipped(first, day.tomorrow().ok()?, zone);
        let gaps = gaps.into_iter().filter_map(|(from, to)| Some((place(from)?, place(to)?))).collect();
        let (own, others) = form.times(&waking_hours(&in_hours));
        Some(Self { form, first, written, events, left_out, gaps, own, others })
    }

    /// Whether something has happened in any of these times of the day. Nothing if the clocks have skipped all of them.
    fn hit(&self, midnight: i64, times: &[Span]) -> Option<bool> {
        let there = times.iter().map(|(from, to)| (midnight + from, midnight + to));
        let there = there.filter(|(start, end)| !self.gaps.iter().any(|(from, to)| from <= start && end <= to));
        there.map(|(start, end)| is_among(&self.events, start, end)).reduce(|one, other| one || other)
    }

    /// Whether nothing can be said of this day, also of what is after midnight of its period.
    fn says_nothing(&self, midnight: i64, day: Date) -> bool {
        let end = midnight + MINUTES_OF_DAY.max(minute_of(self.form.from) + self.form.minutes());
        !self.written.contains(&day)
            || is_among(&self.left_out, midnight, end) && !is_among(&self.events, midnight, end)
    }

    /// How often it has happened at other times. Nothing if there are too few of them.
    fn base(&self) -> Option<Side> {
        let (mut same_hours, mut same_days) = (Side::default(), Side::default());
        let days = self.first.series(1.day()).take(FORECAST_DAYS as usize);
        for (midnight, day) in (0..).step_by(24 * 60).zip(days) {
            if self.says_nothing(midnight, day) {
                continue;
            }
            if self.form.applies_on(day) {
                self.others.iter().for_each(|times| same_days.add(self.hit(midnight, times)));
            } else {
                same_hours.add(self.hit(midnight, &self.own));
            }
        }
        let sides = [same_hours, same_days].into_iter().filter(|side| side.all >= FORECAST_OTHERS);
        sides.max_by(|one, other| one.rate().total_cmp(&other.rate()))
    }
}

fn is_among(of: &[i64], start: i64, end: i64) -> bool {
    of.get(of.partition_point(|at| *at < start)).is_some_and(|at| *at < end)
}

/// Whether it came true on this day, beside how often the same happened at other times of the same length in the 60 days
/// before. Nothing if the day does not count: the owner has written nothing on it, a topic came up on it only in messages that
/// do not count, or there is too little to compare with. None of such days is among the other times either.
///
/// The other times are of two kinds: the same hours on the weekdays that it is not about, and the other hours of those that it
/// is about. Of both, and of the period itself, only the hours count in which the owner writes at all. It has to do better than
/// both, so the one counts in which more happened. Otherwise "on Monday mornings" would do well for somebody who writes every
/// morning, and "in the daytime" for everybody who sleeps at night.
///
/// `said` is in order.
pub fn checked(form: &Form, said: &[Said], named: &[Named], day: Date, zone: &TimeZone) -> Option<Checked> {
    let days = Days::new(form, said, named, day, zone)?;
    let today = i64::from(FORECAST_DAYS) * MINUTES_OF_DAY;
    if days.says_nothing(today, day) {
        return None;
    }
    let hit = days.hit(today, &days.own)?;
    let base = days.base()?;
    Some(Checked { hit, others_hit: base.hit, others: base.all })
}

/// Whether there is anything to compare it with on this day. Who is awake for 14 hours has no other 12.
pub(super) fn can_be_checked(form: &Form, said: &[Said], day: Date, zone: &TimeZone) -> bool {
    Days::new(form, said, &[], day, zone).is_some_and(|days| days.base().is_some())
}

/// What the owner has written from the beginning of this day on, in the order of the times. Without what it is about unless
/// that is wanted.
pub(super) async fn said_since(
    store: &Store,
    owner: &str,
    since: Date,
    zone: &TimeZone,
    with_words: bool,
) -> Result<Vec<Said>, Error> {
    let from = local_time(since, Time::midnight(), zone).ok_or(Error::Impossible)?;
    let wrote = store.wrote_since(owner, from, with_words).await?;
    let zone = zone.clone();
    let read = move || {
        let local = |at: OffsetDateTime| {
            let at = jiff::Timestamp::from_second(at.unix_timestamp()).unwrap_or_default();
            at.to_zoned_datetime(zone.clone()).datetime()
        };
        let of = |Wrote { at, content, thread, run, is_answer }: Wrote| {
            let said = Said::new(local(at), &content.unwrap_or_default()).inside(thread, run);
            Said { is_answer, ..said }
        };
        let mut said: Vec<Said> = wrote.into_iter().map(of).collect();
        said.sort_by_key(|said| said.at);
        said
    };
    // A chat must not wait for it.
    let read = tokio::task::spawn_blocking(read).await;
    Ok(read.map_err(|error| OcError::internal(format!("reading what was written has failed: {error}")))?)
}

/// Those of the kept ones that a prompt of this time has, each with the day on which its period begins, the next one first. Of
/// those that expect the same event at overlapping times only the most certain one is there, and the most certain ones if there
/// are too many. `wrote` is when the owner has written of late: what has happened already is not to come.
pub(crate) fn coming(
    kept: Vec<Forecast>,
    wrote: &[OffsetDateTime],
    now: OffsetDateTime,
    timezone: &str,
    most: usize,
) -> Vec<(Forecast, Date)> {
    let near = kept.into_iter().filter_map(|of| Some((of.certainty?, of.form.coming(now, timezone)?, of)));
    let has_happened = |Coming { start, .. }: &Coming| wrote.iter().any(|at| start <= at && *at <= now);
    let mut near: Vec<_> = near.filter(|(_, at, of)| of.form.what != Event::Message || !has_happened(at)).collect();
    near.sort_by(|(one, _, a), (other, _, b)| other.total_cmp(one).then(a.id.cmp(&b.id)));
    let mut chosen: Vec<(Coming, Forecast)> = Vec::new();
    for (_, at, of) in near {
        let overlaps = |(other, form): &(Coming, Forecast)| {
            at.start < other.end && other.start < at.end && of.form.has_event_of(&form.form)
        };
        if chosen.len() < most && !chosen.iter().any(overlaps) {
            chosen.push((at, of));
        }
    }
    chosen.sort_by_key(|(at, of)| (at.start, of.id));
    chosen.into_iter().map(|(at, of)| (of, at.day)).collect()
}

/// Whether a messenger is away or has only just come back, so that messages can be missing.
pub type IsBehind = Arc<dyn Fn(OffsetDateTime) -> bool + Send + Sync>;

pub struct ForecastParts {
    pub store: Store,
    /// The username in `app.owner`.
    pub owner: String,
    pub timezone: String,
    /// How long after its start it begins.
    pub after_start: Duration,
    pub is_behind: IsBehind,
}

/// Checks each prediction once for each day that it is about, in the order of the days, also for those while the server was off.
pub struct Forecasts {
    parts: ForecastParts,
    starts: OffsetDateTime,
}

impl Forecasts {
    pub fn new(parts: ForecastParts, now: OffsetDateTime) -> Self {
        Self { starts: now + parts.after_start, parts }
    }
}

impl Job for Forecasts {
    fn name(&self) -> &'static str {
        "forecasts"
    }

    /// All that are about the earliest day that is still to be checked.
    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        if now < self.starts {
            return Ok(Did::NotBefore(self.starts));
        }
        let ForecastParts { store, owner, timezone, is_behind, .. } = &self.parts;
        let (local, _) = zoned(now, timezone);
        let zone = local.time_zone().clone();
        store.check_by_clock_of(timezone, local.date()).await?;
        // A messenger that is broken for good must not hold up all days.
        let until = if is_behind(now) { now - LONGEST_AWAY } else { now };
        let mut due = Vec::new();
        for forecast in store.open_forecasts().await? {
            // On the day on which it was made, its period can have been over already.
            let after = forecast.checked_until.unwrap_or_else(|| zoned(forecast.created_at, timezone).0.date());
            due.extend(forecast.form.next_day(after, until, &zone).map(|day| (day, forecast)));
        }
        let Some(day) = due.iter().map(|(day, _)| *day).min() else { return Ok(Did::Nothing) };
        due.retain(|(of, _)| *of == day);
        let since = day.checked_sub(i64::from(FORECAST_DAYS).days()).map_err(|_| Error::Impossible)?;
        let has_topics = due.iter().any(|(_, forecast)| forecast.form.what == Event::Topic);
        let said = said_since(store, owner, since, &zone, has_topics).await?;
        let mut named = HashMap::new();
        for (_, forecast) in due.iter().filter(|(_, forecast)| forecast.form.what == Event::Topic) {
            named.insert(forecast.id, store.named_since(forecast.id, since).await?);
        }
        let check = move || -> Vec<(i64, Option<Checked>)> {
            let named = |forecast: i64| named.get(&forecast).map_or(&[][..], Vec::as_slice);
            let of = |forecast: &Forecast| checked(&forecast.form, &said, named(forecast.id), day, &zone);
            due.iter().map(|(_, forecast)| (forecast.id, of(forecast))).collect()
        };
        let checks = tokio::task::spawn_blocking(check).await;
        let checks = checks.map_err(|error| OcError::internal(format!("checking predictions has failed: {error}")))?;
        store.save_checks(day, &checks, now, timezone).await?;
        Ok(Did::Something)
    }
}
