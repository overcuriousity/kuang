#![allow(clippy::unwrap_used)]

use kuang::background::when::{clock, moment};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

const ZONE: &str = "Europe/Berlin";

fn utc(text: &str) -> OffsetDateTime {
    OffsetDateTime::parse(text, &Rfc3339).unwrap()
}

/// Sunday, 15:00 in Berlin.
fn now() -> OffsetDateTime {
    utc("2026-12-27T14:00:00Z")
}

fn assert_read(cases: &[(&str, &str)]) {
    for (text, expected) in cases {
        assert_eq!(moment(text, now(), ZONE), Ok(utc(expected)), "{text}");
    }
}

#[test]
fn a_distance_from_now_is_read() {
    assert_read(&[
        ("in 10 minutes", "2026-12-27T14:10:00Z"),
        ("in 1 minute", "2026-12-27T14:01:00Z"),
        ("in 2 hours", "2026-12-27T16:00:00Z"),
        ("in 3 days", "2026-12-30T14:00:00Z"),
        (" In 3 Days ", "2026-12-30T14:00:00Z"),
    ]);
}

#[test]
fn a_distance_in_days_keeps_the_local_time_over_a_change_of_the_clocks() {
    let before = utc("2027-03-27T14:00:00Z");
    assert_eq!(moment("in 1 day", before, ZONE), Ok(utc("2027-03-28T13:00:00Z")));
    assert_eq!(moment("in 24 hours", before, ZONE), Ok(utc("2027-03-28T14:00:00Z")));
}

#[test]
fn a_time_of_day_is_the_next_one() {
    assert_read(&[
        ("tomorrow 09:00", "2026-12-28T08:00:00Z"),
        ("today 18:00", "2026-12-27T17:00:00Z"),
        ("16:20", "2026-12-27T15:20:00Z"),
        ("09:00", "2026-12-28T08:00:00Z"),
        ("15:00", "2026-12-28T14:00:00Z"),
    ]);
}

#[test]
fn an_iso_time_is_local_unless_it_names_an_offset() {
    assert_read(&[
        ("2026-12-28T09:00", "2026-12-28T08:00:00Z"),
        ("2026-12-28 09:00", "2026-12-28T08:00:00Z"),
        ("2026-12-28T09:00:00", "2026-12-28T08:00:00Z"),
        ("2026-12-28T09:00:00+01:00", "2026-12-28T08:00:00Z"),
        ("2026-12-28T09:00:00-05:00", "2026-12-28T14:00:00Z"),
        ("2026-12-28T08:00:00Z", "2026-12-28T08:00:00Z"),
        ("2027-03-28T02:30", "2027-03-28T01:30:00Z"),
    ]);
}

#[test]
fn text_that_is_no_time_is_refused_with_the_accepted_forms() {
    let refused = [
        "",
        "soon",
        "25:00",
        "2026-13-01T09:00",
        "in ten minutes",
        "in -5 minutes",
        "in 5",
        "in 99999999999 moons",
        "tomorrow",
        "yesterday 09:00",
        "09:00 pm",
        // Each of these would otherwise be read with a part of it ignored or made up.
        "2026-12-28",
        "2026-12-28T09:00[America/New_York]",
        "2026-12-28T09:00:00+01:00[America/New_York]",
        "2026-12-28T09:00 or later",
        "zwölf",
    ];
    for text in refused {
        let sentence = moment(text, now(), ZONE).unwrap_err();
        for form in ["in 10 minutes", "16:20", "today 18:00", "tomorrow 09:00", "2026-12-28T09:00"] {
            assert!(sentence.contains(form), "{text}: {sentence}");
        }
    }
}

#[test]
fn a_time_that_has_passed_is_refused_with_the_present_one() {
    for text in ["2026-12-27T14:59", "2026-12-27T14:00:00Z", "today 09:00", "in 0 minutes"] {
        assert_eq!(
            moment(text, now(), ZONE).unwrap_err(),
            "That time has passed; give one after 2026-12-27 15:00.",
            "{text}"
        );
    }
}

#[test]
fn the_present_time_has_its_offset_when_the_clocks_show_it_twice() {
    for (now, shown) in [("2026-10-25T00:30:00Z", "02:30 +02:00"), ("2026-10-25T01:30:00Z", "02:30 +01:00")] {
        let now = OffsetDateTime::parse(now, &Rfc3339).unwrap();
        let sentence = format!("That time has passed; give one after 2026-10-25 {shown}.");
        assert_eq!(moment("2026-10-25T00:10", now, ZONE).unwrap_err(), sentence);
    }
}

#[test]
fn a_time_more_than_ten_years_ahead_is_refused() {
    assert_read(&[("2036-12-27T15:00", "2036-12-27T14:00:00Z")]);
    for text in [
        "2036-12-27T15:01",
        "9000-12-31T09:00",
        "in 4000 days",
        "in 4294967295 days",
        "in 99999999999 days",
        "in 99999999999999999999 minutes",
    ] {
        assert_eq!(
            moment(text, now(), ZONE).unwrap_err(),
            "That time is more than ten years ahead; give an earlier one.",
            "{text}"
        );
    }
}

#[test]
fn a_clock_time_has_two_digits_for_the_hour_and_the_minute() {
    assert_eq!(clock("00:00"), Ok(jiff::civil::time(0, 0, 0, 0)));
    assert_eq!(clock(" 23:59 "), Ok(jiff::civil::time(23, 59, 0, 0)));
    for text in ["", "9:00", "24:00", "09:60", "+9:00", "09:00:00", "09.00", "9 am", "0é:00"] {
        assert_eq!(clock(text).unwrap_err(), "Give the time as HH:MM, from 00:00 to 23:59.", "{text}");
    }
}
