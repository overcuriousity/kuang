#![allow(clippy::unwrap_used)]

use jiff::civil::{Time, Weekday, time};
use kuang::background::schedule::Schedule;
use serde_json::json;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

const ZONE: &str = "Europe/Berlin";

fn at(text: &str) -> OffsetDateTime {
    OffsetDateTime::parse(text, &Rfc3339).unwrap()
}

fn hm(hour: i8, minute: i8) -> Time {
    time(hour, minute, 0, 0)
}

fn assert_fires(schedule: &Schedule, start: &str, expected: &[&str]) {
    let start = at(start);
    let mut after = start;
    for expected in expected {
        after = schedule.next(after, start, ZONE).unwrap();
        assert_eq!(after, at(expected));
    }
}

#[test]
fn a_single_time_fires_only_while_it_is_ahead() {
    let due = at("2026-12-28T09:00:00+01:00");
    let once = Schedule::Once { at: due };
    let next = |after| once.next(after, after, ZONE);
    assert_eq!(next(due - Duration::seconds(1)), Some(due));
    assert_eq!(next(due), None);
    assert_eq!(next(due + Duration::seconds(1)), None);
}

#[test]
fn a_daily_time_in_the_missing_hour_fires_once_that_day() {
    assert_fires(
        &Schedule::Daily { at: hm(2, 30) },
        "2027-03-27T12:00:00+01:00",
        &["2027-03-28T03:30:00+02:00", "2027-03-29T02:30:00+02:00"],
    );
}

#[test]
fn a_daily_time_in_the_repeated_hour_fires_once_that_day() {
    let daily = Schedule::Daily { at: hm(2, 30) };
    assert_fires(&daily, "2027-10-30T12:00:00+02:00", &["2027-10-31T02:30:00+02:00", "2027-11-01T02:30:00+01:00"]);
    let between = at("2027-10-31T02:10:00+01:00");
    assert_eq!(daily.next(between, between, ZONE), Some(at("2027-11-01T02:30:00+01:00")));
}

#[test]
fn a_daily_time_before_a_midnight_that_is_skipped_still_fires() {
    // In Nuuk the clocks went from 23:00 to midnight that evening.
    let daily = Schedule::Daily { at: hm(23, 30) };
    let after = at("2024-03-31T00:10:00-01:00");
    assert_eq!(daily.next(after, after, "America/Nuuk"), Some(at("2024-03-31T00:30:00-01:00")));
}

#[test]
fn a_daily_task_keeps_its_local_time_over_the_change() {
    let daily = Schedule::Daily { at: hm(9, 0) };
    assert_fires(
        &daily,
        "2027-03-27T08:00:00+01:00",
        &["2027-03-27T09:00:00+01:00", "2027-03-28T09:00:00+02:00", "2027-03-29T09:00:00+02:00"],
    );
    assert_fires(
        &daily,
        "2027-10-30T08:00:00+02:00",
        &["2027-10-30T09:00:00+02:00", "2027-10-31T09:00:00+01:00", "2027-11-01T09:00:00+01:00"],
    );
}

#[test]
fn a_weekly_task_fires_on_its_day() {
    assert_fires(
        &Schedule::Weekly { day: Weekday::Sunday, at: hm(9, 0) },
        "2026-12-27T15:00:00+01:00",
        &["2027-01-03T09:00:00+01:00", "2027-01-10T09:00:00+01:00"],
    );
    assert_fires(
        &Schedule::Weekly { day: Weekday::Sunday, at: hm(18, 0) },
        "2026-12-27T15:00:00+01:00",
        &["2026-12-27T18:00:00+01:00", "2027-01-03T18:00:00+01:00"],
    );
}

#[test]
fn a_monthly_task_on_the_31st_fires_on_the_last_day_of_a_shorter_month() {
    assert_fires(
        &Schedule::Monthly { day: 31, at: hm(9, 0) },
        "2027-12-31T09:00:00+01:00",
        &[
            "2028-01-31T09:00:00+01:00",
            "2028-02-29T09:00:00+01:00",
            "2028-03-31T09:00:00+02:00",
            "2028-04-30T09:00:00+02:00",
            "2028-05-31T09:00:00+02:00",
        ],
    );
}

#[test]
fn an_interval_does_not_drift() {
    let start = at("2026-12-27T10:00:00+01:00");
    let interval = Schedule::Interval { seconds: 90 * 60, window: None };
    let next = |after| interval.next(at(after), start, ZONE);
    assert_eq!(next("2026-12-27T10:00:00+01:00"), Some(at("2026-12-27T11:30:00+01:00")));
    assert_eq!(next("2026-12-27T11:30:00+01:00"), Some(at("2026-12-27T13:00:00+01:00")));
    assert_eq!(next("2026-12-27T11:30:07+01:00"), Some(at("2026-12-27T13:00:00+01:00")));
}

#[test]
fn an_interval_does_not_fire_before_its_first_length_has_passed() {
    let start = at("2026-12-27T10:00:00+01:00");
    let interval = Schedule::Interval { seconds: 3600, window: None };
    assert_eq!(interval.next(at("2026-12-27T07:15:00+01:00"), start, ZONE), Some(at("2026-12-27T11:00:00+01:00")));
}

#[test]
fn an_interval_is_at_least_a_minute() {
    let start = at("2026-12-27T10:00:00+01:00");
    let interval = Schedule::Interval { seconds: 0, window: None };
    assert_eq!(interval.next(start, start, ZONE), Some(at("2026-12-27T10:01:00+01:00")));
    assert_eq!(interval.describe(ZONE), "every minute");
}

#[test]
fn an_interval_waits_for_its_window() {
    let interval = Schedule::Interval { seconds: 90 * 60, window: Some((hm(8, 0), hm(20, 30))) };
    assert_fires(
        &interval,
        "2026-12-27T17:30:00+01:00",
        &[
            "2026-12-27T19:00:00+01:00",
            "2026-12-27T20:30:00+01:00",
            "2026-12-28T08:00:00+01:00",
            "2026-12-28T08:30:00+01:00",
            "2026-12-28T10:00:00+01:00",
        ],
    );
}

#[test]
fn an_interval_that_never_meets_its_window_fires_when_it_opens() {
    assert_fires(
        &Schedule::Interval { seconds: 86_400, window: Some((hm(12, 0), hm(13, 0))) },
        "2026-12-27T10:00:00+01:00",
        &["2026-12-28T12:00:00+01:00", "2026-12-29T12:00:00+01:00"],
    );
}

#[test]
fn an_opening_is_found_from_every_time_before_it() {
    let start = at("2026-12-27T22:00:00+01:00");
    let daily = Schedule::Interval { seconds: 86_400, window: Some((hm(8, 0), hm(20, 0))) };
    for after in ["28T21:59:00", "28T22:00:00", "28T23:00:00", "29T00:00:00", "29T07:59:59"] {
        let after = at(&format!("2026-12-{after}+01:00"));
        assert_eq!(daily.next(after, start, ZONE), Some(at("2026-12-29T08:00:00+01:00")), "{after}");
    }
    let start = at("2026-12-27T17:00:00+01:00");
    let short = Schedule::Interval { seconds: 6 * 3600, window: Some((hm(8, 0), hm(9, 0))) };
    for after in ["27T23:00:00", "28T04:59:00", "28T05:00:00", "28T07:59:59"] {
        let after = at(&format!("2026-12-{after}+01:00"));
        assert_eq!(short.next(after, start, ZONE), Some(at("2026-12-28T08:00:00+01:00")), "{after}");
    }
}

#[test]
fn a_time_within_a_minute_of_the_opening_is_skipped() {
    let interval = Schedule::Interval { seconds: 3600, window: Some((hm(8, 0), hm(20, 0))) };
    assert_fires(&interval, "2026-12-28T05:00:07+01:00", &["2026-12-28T08:00:00+01:00", "2026-12-28T09:00:07+01:00"]);
}

#[test]
fn a_time_within_a_minute_of_the_opening_fires_when_the_opening_did_not() {
    assert_fires(
        &Schedule::Interval { seconds: 86_400, window: Some((hm(8, 0), hm(20, 0))) },
        "2026-12-27T08:00:07+01:00",
        &["2026-12-28T08:00:07+01:00", "2026-12-29T08:00:07+01:00"],
    );
}

#[test]
fn the_last_minute_of_a_window_belongs_to_it() {
    assert_fires(
        &Schedule::Interval { seconds: 3600, window: Some((hm(8, 0), hm(20, 30))) },
        "2026-12-27T18:30:07+01:00",
        &["2026-12-27T19:30:07+01:00", "2026-12-27T20:30:07+01:00", "2026-12-28T08:00:00+01:00"],
    );
}

#[test]
fn a_window_that_begins_in_the_repeated_hour_opens_twice() {
    assert_fires(
        &Schedule::Interval { seconds: 3600, window: Some((hm(2, 30), hm(6, 0))) },
        "2027-10-31T00:10:00+02:00",
        &[
            "2027-10-31T02:30:00+02:00",
            "2027-10-31T02:30:00+01:00",
            "2027-10-31T03:10:00+01:00",
            "2027-10-31T04:10:00+01:00",
        ],
    );
}

#[test]
fn a_window_that_begins_in_the_missing_hour_opens_after_it() {
    assert_fires(
        &Schedule::Interval { seconds: 3600, window: Some((hm(2, 30), hm(6, 0))) },
        "2027-03-28T00:10:00+01:00",
        &["2027-03-28T03:00:00+02:00", "2027-03-28T03:10:00+02:00"],
    );
}

/// Every firing within eight days of `start`, found by looking at each minute.
fn every_firing(start: OffsetDateTime, length: i64, from: Time, to: Time) -> Vec<i64> {
    let zone = jiff::tz::TimeZoneDatabase::bundled().get(ZONE).unwrap();
    let start = start.unix_timestamp();
    let first_minute = start - start.rem_euclid(60);
    let (mut due, mut waiting, mut firings) = (start + length, false, Vec::new());
    for minute in (0..8 * 24 * 60).map(|n| first_minute + n * 60) {
        let local = jiff::Timestamp::from_second(minute).unwrap().to_zoned_datetime(zone.clone()).time();
        let open = if from <= to { (from..=to).contains(&local) } else { local >= from || local <= to };
        let opens = open && waiting;
        if opens {
            firings.push(minute);
            waiting = false;
        }
        if due < minute + 60 {
            if !open {
                waiting = true;
            } else if !opens {
                firings.push(due);
            }
            due += length;
        }
    }
    firings
}

#[test]
fn next_agrees_with_a_look_at_every_minute() {
    let mut state: u64 = 20_261_227;
    let mut random = |below: i64| {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        i64::try_from(state >> 33).unwrap() % below
    };
    for case in 0..45 {
        let day = ["2026-12-27T00:00:00Z", "2027-03-26T00:00:00Z", "2027-10-29T00:00:00Z"][case % 3];
        let start = at(day) + Duration::seconds(random(86_400));
        let length = 60 + random([600, 10_000, 100_000][case / 3 % 3]);
        // Half of the windows begin near the change of the clocks.
        let hours = if case % 2 == 0 { 4 } else { 24 };
        let mut clock = |hours| hm(random(hours).try_into().unwrap(), random(60).try_into().unwrap());
        let (from, to) = (clock(hours), clock(24));
        let firings = every_firing(start, length, from, to);
        let schedule = Schedule::Interval { seconds: length.try_into().unwrap(), window: Some((from, to)) };
        for _ in 0..150 {
            let after = start + Duration::seconds(random(4 * 86_400));
            let expected = firings.iter().find(|time| **time > after.unix_timestamp()).unwrap();
            let next = schedule.next(after, start, ZONE).unwrap();
            assert_eq!(next.unix_timestamp(), *expected, "{schedule:?} from {start}, after {after}: {next}");
        }
    }
}

#[test]
fn a_window_may_go_over_midnight() {
    let interval = Schedule::Interval { seconds: 2 * 3600, window: Some((hm(22, 0), hm(2, 0))) };
    assert_fires(
        &interval,
        "2026-12-27T10:00:00+01:00",
        &[
            "2026-12-27T22:00:00+01:00",
            "2026-12-28T00:00:00+01:00",
            "2026-12-28T02:00:00+01:00",
            "2026-12-28T22:00:00+01:00",
        ],
    );
}

#[test]
fn an_interval_after_a_long_stop_is_found_at_once() {
    let start = at("2023-12-27T10:00:30+01:00");
    let after = at("2026-12-27T15:00:00+01:00");
    let interval = Schedule::Interval { seconds: 60, window: None };
    let began = std::time::Instant::now();
    for _ in 0..1000 {
        assert_eq!(interval.next(after, start, ZONE), Some(at("2026-12-27T15:00:30+01:00")));
    }
    assert!(began.elapsed() < std::time::Duration::from_secs(2));
}

#[test]
fn next_is_always_later() {
    let start = at("2026-12-27T15:00:00+01:00");
    let end = start + Duration::days(800);
    let repeating = [
        Schedule::Daily { at: hm(2, 30) },
        Schedule::Weekly { day: Weekday::Sunday, at: hm(2, 30) },
        Schedule::Monthly { day: 31, at: hm(2, 30) },
        Schedule::Interval { seconds: 7 * 60, window: None },
        Schedule::Interval { seconds: 7 * 60, window: Some((hm(2, 30), hm(2, 45))) },
        Schedule::Interval { seconds: 45 * 60, window: Some((hm(22, 0), hm(2, 0))) },
    ];
    for schedule in repeating {
        let mut after = start;
        while after < end {
            let next = schedule.next(after, start, ZONE).unwrap();
            assert!(next > after, "{schedule:?}: {next} is not after {after}");
            after = next;
        }
    }
    let once = Schedule::Once { at: end };
    assert_eq!(once.next(start, start, ZONE), Some(end));
    assert_eq!(once.next(end, start, ZONE), None);
}

#[test]
fn a_schedule_is_described_in_words() {
    let cases = [
        (Schedule::Once { at: at("2026-12-28T08:00:00Z") }, "once on 2026-12-28 at 09:00"),
        (Schedule::Daily { at: hm(9, 0) }, "daily at 09:00"),
        (Schedule::Weekly { day: Weekday::Monday, at: hm(9, 0) }, "weekly on Monday at 09:00"),
        (Schedule::Monthly { day: 31, at: hm(9, 0) }, "monthly on day 31 at 09:00"),
        (
            Schedule::Interval { seconds: 5400, window: Some((hm(8, 0), hm(20, 0))) },
            "every 90 minutes from 08:00 to 20:00",
        ),
        (Schedule::Interval { seconds: 3600, window: None }, "every hour"),
        (Schedule::Interval { seconds: 7200, window: None }, "every 2 hours"),
        (Schedule::Interval { seconds: 90, window: None }, "every 90 seconds"),
    ];
    for (schedule, words) in cases {
        assert_eq!(schedule.describe(ZONE), words);
    }
}

#[test]
fn the_saved_form_of_each_kind_stays_the_same() {
    let cases = [
        (Schedule::Once { at: at("2026-12-28T08:00:00Z") }, r#"{"type":"once","at":"2026-12-28T08:00:00Z"}"#),
        (Schedule::Daily { at: hm(9, 0) }, r#"{"type":"daily","at":"09:00:00"}"#),
        (
            Schedule::Weekly { day: Weekday::Monday, at: hm(9, 0) },
            r#"{"type":"weekly","day":"monday","at":"09:00:00"}"#,
        ),
        (Schedule::Monthly { day: 31, at: hm(9, 0) }, r#"{"type":"monthly","day":31,"at":"09:00:00"}"#),
        (
            Schedule::Interval { seconds: 5400, window: Some((hm(8, 0), hm(20, 0))) },
            r#"{"type":"interval","seconds":5400,"window":["08:00:00","20:00:00"]}"#,
        ),
        (Schedule::Interval { seconds: 5400, window: None }, r#"{"type":"interval","seconds":5400,"window":null}"#),
    ];
    for (schedule, saved) in cases {
        assert_eq!(serde_json::to_string(&schedule).unwrap(), saved);
        assert_eq!(serde_json::from_str::<Schedule>(saved).unwrap(), schedule);
    }
}

#[test]
fn a_saved_schedule_with_an_unknown_field_is_refused() {
    let saved = json!({"type": "daily", "at": "09:00:00", "day": "monday"});
    assert!(serde_json::from_value::<Schedule>(saved).is_err());
}
