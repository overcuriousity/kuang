//! Reading times that a model or a person wrote.

use jiff::civil::{Date, DateTime, Time};
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp, ToSpan, ZonedDateTime};
use time::OffsetDateTime;

use crate::engine::prompt::{shown, zoned};

const FORMS: &str = "Give the time as `in 10 minutes` (or hours, or days), `16:20`, `today 18:00`, `tomorrow 09:00` or \
                     `2026-12-28T09:00`, which may end with an offset such as `+01:00`.";
const TOO_FAR: &str = "That time is more than ten years ahead; give an earlier one.";

/// The sentence of an `Err` is for whoever wrote the time.
pub fn moment(text: &str, now: OffsetDateTime, timezone: &str) -> Result<OffsetDateTime, String> {
    let (local, _) = zoned(now, timezone);
    let at = read(text.trim(), now, &local)?;
    if at <= now {
        return Err(format!("That time has passed; give one after {}.", shown(now, timezone, "%Y-%m-%d %H:%M")));
    }
    let limit = local.checked_add(10.years()).ok().and_then(|limit| utc(limit.timestamp()));
    if limit.is_none_or(|limit| at > limit) {
        return Err(TOO_FAR.into());
    }
    Ok(at)
}

/// Takes HH:MM only.
pub fn clock(text: &str) -> Result<Time, String> {
    hours_and_minutes(text.trim()).ok_or_else(|| "Give the time as HH:MM, from 00:00 to 23:59.".into())
}

/// A time that the clocks skip is moved on by the length of the gap; of one that comes twice, this is the first.
pub(crate) fn local_time(date: Date, time: Time, zone: &TimeZone) -> Option<OffsetDateTime> {
    utc(zone.to_zoned_datetime(date.to_datetime(time)).ok()?.timestamp())
}

pub(super) fn utc(time: Timestamp) -> Option<OffsetDateTime> {
    OffsetDateTime::from_unix_timestamp(time.as_second()).ok()
}

fn read(text: &str, now: OffsetDateTime, local: &ZonedDateTime) -> Result<OffsetDateTime, String> {
    let lower = text.to_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    let on = |date: Date, time: &str| local_time(date, hours_and_minutes(time)?, local.time_zone());
    let at = match words[..] {
        ["in", count, unit] => {
            let span = distance(count, unit).ok_or(FORMS)?;
            return span
                .and_then(|span| local.checked_add(span))
                .ok()
                .and_then(|at| utc(at.timestamp()))
                .ok_or_else(|| TOO_FAR.into());
        }
        ["today", time] => on(local.date(), time),
        ["tomorrow", time] => local.date().tomorrow().ok().and_then(|date| on(date, time)),
        [time] if hours_and_minutes(time).is_some() => on(local.date(), time)
            .filter(|at| *at > now)
            .or_else(|| local.date().tomorrow().ok().and_then(|date| on(date, time))),
        _ => iso(text, local.time_zone()),
    };
    at.ok_or_else(|| FORMS.into())
}

/// `None` when the words are wrong, an error when the number is too large for a `Span`.
fn distance(count: &str, unit: &str) -> Option<Result<Span, jiff::Error>> {
    if !count.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // Only a number that is too large fails here, and no `Span` holds the largest one either.
    let count = count.parse().unwrap_or(i64::MAX);
    let span = Span::new();
    Some(match unit {
        "minute" | "minutes" => span.try_minutes(count),
        "hour" | "hours" => span.try_hours(count),
        "day" | "days" => span.try_days(count),
        _ => return None,
    })
}

fn iso(text: &str, zone: &TimeZone) -> Option<OffsetDateTime> {
    // `Timestamp` takes a zone in brackets and goes by the offset alone, even when the two disagree.
    if text.contains('[') {
        return None;
    }
    if let Ok(time) = text.parse::<Timestamp>() {
        return utc(time);
    }
    // `DateTime::from_str` would make midnight of a missing time.
    let text = text.replacen(['T', 't'], " ", 1);
    let local =
        ["%Y-%m-%d %H:%M", "%Y-%m-%d %H:%M:%S%.f"].iter().find_map(|form| DateTime::strptime(form, &text).ok())?;
    local_time(local.date(), local.time(), zone)
}

fn hours_and_minutes(text: &str) -> Option<Time> {
    let [a @ b'0'..=b'9', b @ b'0'..=b'9', b':', c @ b'0'..=b'9', d @ b'0'..=b'9'] = *text.as_bytes() else {
        return None;
    };
    let number = |tens: u8, ones: u8| ((tens - b'0') * 10 + (ones - b'0')) as i8;
    Time::new(number(a, b), number(c, d), 0, 0).ok()
}
