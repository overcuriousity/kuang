//! When a task is due.

use jiff::ToSpan;
use jiff::civil::{Date, Time, Weekday};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::when::local_time;
use crate::engine::prompt::zoned;

const SHORTEST_INTERVAL: u32 = 60;

/// Saved as JSON in the database, so a change of its form needs a migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Schedule {
    Once {
        #[serde(with = "time::serde::rfc3339")]
        at: OffsetDateTime,
    },
    Daily {
        at: Time,
    },
    Weekly {
        #[serde(with = "WeekdayName")]
        day: Weekday,
        at: Time,
    },
    /// In a month without this day, the last one.
    Monthly {
        day: u8,
        at: Time,
    },
    /// Less than 60 seconds count as 60. The window includes both ends and may go over midnight.
    Interval {
        seconds: u32,
        window: Option<(Time, Time)>,
    },
}

// jiff has no serde for its `Weekday`.
#[derive(Serialize, Deserialize)]
#[serde(remote = "Weekday", rename_all = "snake_case")]
enum WeekdayName {
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
    Sunday,
}

impl Schedule {
    /// The first time strictly after `after`; None for a `Once` that is past. `start` anchors an interval, which is
    /// first due one length later. One that is due outside its window waits until the window opens.
    pub fn next(&self, after: OffsetDateTime, start: OffsetDateTime, timezone: &str) -> Option<OffsetDateTime> {
        match *self {
            Self::Once { at } => Some(at).filter(|at| *at > after),
            Self::Daily { at } => next_day(after, timezone, at, |_| true),
            Self::Weekly { day, at } => next_day(after, timezone, at, |date| date.weekday() == day),
            Self::Monthly { day, at } => next_day(after, timezone, at, |date| {
                let last = date.days_in_month().unsigned_abs();
                date.day().unsigned_abs() == day.clamp(1, last)
            }),
            Self::Interval { seconds, window } => {
                let length = i64::from(seconds.max(SHORTEST_INTERVAL));
                let start = start.unix_timestamp();
                let passed = (after.unix_timestamp() - start).div_euclid(length);
                let due = OffsetDateTime::from_unix_timestamp(start + (passed + 1).max(1) * length).ok()?;
                match window {
                    Some((from, to)) if !within(zoned(due, timezone).0.time(), from, to) => {
                        next_day(due, timezone, from, |_| true)
                    }
                    _ => Some(due),
                }
            }
        }
    }

    pub fn describe(&self, timezone: &str) -> String {
        match *self {
            Self::Once { at } => zoned(at, timezone).0.strftime("once on %Y-%m-%d at %H:%M").to_string(),
            Self::Daily { at } => format!("daily at {}", short(at)),
            Self::Weekly { day, at } => format!("weekly on {day:?} at {}", short(at)),
            Self::Monthly { day, at } => format!("monthly on day {day} at {}", short(at)),
            Self::Interval { seconds, window } => {
                let every = length(seconds.max(SHORTEST_INTERVAL));
                match window {
                    Some((from, to)) => format!("every {every} from {} to {}", short(from), short(to)),
                    None => format!("every {every}"),
                }
            }
        }
    }
}

fn next_day(after: OffsetDateTime, timezone: &str, at: Time, fits: impl Fn(Date) -> bool) -> Option<OffsetDateTime> {
    let (local, _) = zoned(after, timezone);
    // Where the clocks skip midnight, a time late yesterday comes today. 40 days hold every day of a month.
    let first = local.date().yesterday().ok()?;
    first
        .series(1.day())
        .take(40)
        .filter(|date| fits(*date))
        .filter_map(|date| local_time(date, at, local.time_zone()))
        .find(|time| *time > after)
}

fn within(time: Time, from: Time, to: Time) -> bool {
    if from <= to { from <= time && time <= to } else { from <= time || time <= to }
}

fn short(time: Time) -> String {
    time.strftime("%H:%M").to_string()
}

fn length(seconds: u32) -> String {
    let (count, unit) = match seconds {
        s if s % 3600 == 0 => (s / 3600, "hour"),
        s if s % 60 == 0 => (s / 60, "minute"),
        s => (s, "second"),
    };
    if count == 1 { unit.into() } else { format!("{count} {unit}s") }
}
