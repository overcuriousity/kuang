//! Predictions after they were made: whether each came true on a day, and whether it does so more often than the same thing
//! happens at other times. Nobody asks a model for that.
//!
//! All of it goes by the clock of the owner. A period belongs to the day on which it begins, also if it ends after midnight, and
//! is from one time on the clock to the other, however long that is when the clocks change. One that they skip as a whole was
//! never there.

use std::collections::HashSet;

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

/// A message of the owner.
#[derive(Debug, Clone, PartialEq)]
pub struct Said {
    /// By the clock of the owner.
    pub(crate) at: DateTime,
    pub(crate) about: Aim,
}

impl Said {
    pub fn new(at: DateTime, content: &str) -> Self {
        let words: String = own_words(content).chars().take(CHARS_READ).collect();
        Self { at, about: Aim::of(&words) }
    }
}

/// From the first time up to the second, without that.
type Period = (DateTime, DateTime);

impl Form {
    /// From 0 to less than a day. None at all if it ends when it begins.
    pub(super) fn minutes(&self) -> i64 {
        let of = |time: Time| i64::from(time.hour()) * 60 + i64::from(time.minute());
        (of(self.to) - of(self.from)).rem_euclid(MINUTES_OF_DAY)
    }

    /// Whether the other one expects the same, in whatever words it says so.
    pub(crate) fn is_same(&self, other: &Self) -> bool {
        let of = |form: &Self| (form.what, form.words.clone(), form.weekdays.clone(), form.from, form.to);
        of(self) == of(other)
    }

    pub(crate) fn applies_on(&self, day: Date) -> bool {
        self.weekdays.iter().any(|name| name == name_of(day.weekday()))
    }

    fn period_on(&self, day: Date) -> Option<Period> {
        let start = day.to_datetime(self.from);
        Some((start, start.checked_add(self.minutes().minutes()).ok()?))
    }

    /// When what it expects has happened, in the order of the messages.
    pub(super) fn events(&self, said: &[Said]) -> Vec<DateTime> {
        let words = Aim::of(&self.words.join(" "));
        let is_event = |said: &&Said| self.what == Event::Message || said.about.has_word_of(&words);
        said.iter().filter(is_event).map(|said| said.at).collect()
    }

    /// Whether this time lies in a period that it is about.
    pub(super) fn covers(&self, at: DateTime) -> bool {
        let days = [Some(at.date()), at.date().yesterday().ok()];
        days.into_iter()
            .flatten()
            .filter(|day| self.applies_on(*day))
            .any(|day| self.period_on(day).is_some_and(|(start, end)| start <= at && at < end))
    }

    /// The day of the period that is under way, or else of the next one that begins on this day or in the coming hours.
    fn coming(&self, now: OffsetDateTime, timezone: &str) -> Option<(Date, OffsetDateTime)> {
        let (local, _) = zoned(now, timezone);
        let (today, zone) = (local.date(), local.time_zone());
        let days = [today.yesterday().ok()?, today, today.tomorrow().ok()?];
        days.into_iter().filter(|day| self.applies_on(*day)).find_map(|day| {
            let (start, end) = moments(self.period_on(day)?, zone)?;
            let is_near = day <= today || start < now + Duration::hours(COMING_HOURS);
            (start < end && now < end && is_near).then_some((day, start))
        })
    }

    /// The first day after this one on which its period is over.
    fn next_day(&self, after: Date, now: OffsetDateTime, zone: &TimeZone) -> Option<Date> {
        let days = after
            .series(1.day())
            .skip(1)
            .take_while(|day| local_time(*day, self.from, zone).is_some_and(|at| at < now));
        let day = days.into_iter().find(|day| self.applies_on(*day))?;
        let (_, end) = moments(self.period_on(day)?, zone)?;
        (end <= now).then_some(day)
    }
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

/// Whether it came true on this day, beside how often the same happened at other times of the same length in the 60 days
/// before. Nothing if the day does not count: the owner has written nothing on it, or there is too little to compare with.
///
/// The other times are of two kinds: the same hours on the weekdays that it is not about, and the other hours of those that it
/// is about. It has to do better than both, so the one counts in which more happened. Otherwise "on Monday mornings" would do
/// well for somebody who writes every morning, because nobody writes at night.
///
/// `said` is in order.
pub fn checked(form: &Form, said: &[Said], day: Date, zone: &TimeZone) -> Option<Checked> {
    let written: HashSet<Date> = said.iter().map(|said| said.at.date()).collect();
    let events = form.events(said);
    // Nothing for a period that the clocks have skipped.
    let has_event = |period: Period| {
        let (start, end) = moments(period, zone)?;
        (start < end).then(|| {
            let next = events.partition_point(|at| *at < period.0);
            events.get(next).is_some_and(|at| *at < period.1)
        })
    };
    if !written.contains(&day) {
        return None;
    }
    let hit = has_event(form.period_on(day)?)?;
    let (mut same_hours, mut same_days) = (Side::default(), Side::default());
    let length = form.minutes().max(1);
    for before in 1..=i64::from(FORECAST_DAYS) {
        let other = day.checked_sub(before.days()).ok()?;
        if !written.contains(&other) {
            continue;
        }
        let (start, end) = form.period_on(other)?;
        if !form.applies_on(other) {
            same_hours.add(has_event((start, end)));
            continue;
        }
        for place in 1..MINUTES_OF_DAY / length {
            let later = (place * length).minutes();
            same_days.add(has_event((start.checked_add(later).ok()?, end.checked_add(later).ok()?)));
        }
    }
    let sides = [same_hours, same_days].into_iter().filter(|side| side.all >= FORECAST_OTHERS);
    let harder = sides.max_by(|one, other| one.rate().total_cmp(&other.rate()))?;
    Some(Checked { hit, others_hit: harder.hit, others: harder.all })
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
        let of = |Wrote { at, content }: Wrote| Said::new(local(at), &content.unwrap_or_default());
        let mut said: Vec<Said> = wrote.into_iter().map(of).collect();
        said.sort_by_key(|said| said.at);
        said
    };
    // A chat must not wait for it.
    let read = tokio::task::spawn_blocking(read).await;
    Ok(read.map_err(|error| OcError::internal(format!("reading what was written has failed: {error}")))?)
}

/// Those of the kept ones that a prompt of this time has, each with the day on which its period begins, the next one first.
pub(crate) fn coming(kept: Vec<Forecast>, now: OffsetDateTime, timezone: &str, most: usize) -> Vec<(Forecast, Date)> {
    let near = kept.into_iter().filter_map(|of| of.form.coming(now, timezone).map(|(day, start)| (start, of, day)));
    let mut near: Vec<_> = near.collect();
    near.sort_by_key(|(start, of, _)| (*start, of.id));
    near.into_iter().take(most).map(|(_, of, day)| (of, day)).collect()
}

pub struct ForecastParts {
    pub store: Store,
    /// The username in `app.owner`.
    pub owner: String,
    pub timezone: String,
    /// How long after its start it begins.
    pub after_start: Duration,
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
        let ForecastParts { store, owner, timezone, .. } = &self.parts;
        let zone = zoned(now, timezone).0.time_zone().clone();
        let mut due = Vec::new();
        for forecast in store.open_forecasts().await? {
            // On the day on which it was made, its period can have been over already.
            let after = forecast.checked_until.unwrap_or_else(|| zoned(forecast.created_at, timezone).0.date());
            due.extend(forecast.form.next_day(after, now, &zone).map(|day| (day, forecast)));
        }
        let Some(day) = due.iter().map(|(day, _)| *day).min() else { return Ok(Did::Nothing) };
        due.retain(|(of, _)| *of == day);
        let since = day.checked_sub(i64::from(FORECAST_DAYS).days()).map_err(|_| Error::Impossible)?;
        let has_topics = due.iter().any(|(_, forecast)| forecast.form.what == Event::Topic);
        let said = said_since(store, owner, since, &zone, has_topics).await?;
        let check = move || -> Vec<(i64, Option<Checked>)> {
            due.iter().map(|(_, forecast)| (forecast.id, checked(&forecast.form, &said, day, &zone))).collect()
        };
        let checks = tokio::task::spawn_blocking(check).await;
        let checks = checks.map_err(|error| OcError::internal(format!("checking predictions has failed: {error}")))?;
        store.save_checks(day, &checks, now, timezone).await?;
        Ok(Did::Something)
    }
}
