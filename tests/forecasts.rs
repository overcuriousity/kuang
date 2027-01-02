//! Predictions: what they are made of, how they are checked day by day, when they are kept or dropped, and which ones a prompt
//! has.

#![allow(clippy::unwrap_used)]

mod support;

use std::path::Path;
use std::sync::Arc;

use jiff::ToSpan;
use jiff::civil::{Date, DateTime, Time, Weekday, date, time as clock};
use jiff::tz::{TimeZone, TimeZoneDatabase};
use kuang::dream::forecasts::{ForecastParts, Forecasts, Said, checked};
use kuang::dream::prediction::Prediction;
use kuang::dream::recipes::{Recipe, RecipeSettings};
use kuang::dream::{DreamParts, Dreams, Event, Form, Material, Phase, PhaseName, Registered, Written};
use kuang::engine::Advance;
use kuang::engine::prompt::WorkerTexts;
use kuang::evolution::night::{Housekeeping, HousekeepingParts, Nights, Window};
use kuang::evolution::odds::Random;
use kuang::evolution::rules::{Checked, FORECAST_DAYS, forecast_look, outlook};
use kuang::files::Files;
use kuang::llm::{NamedBackend, Pool};
use kuang::memory::librarian::{Did, Job};
use kuang::store::changes::{Area, Kind, Source, Undone, What};
use kuang::store::{DreamOf, ForecastState, NewWorker, Parent, Spawned, Usage};
use kuang::tools::redact::Redactor;
use serde_json::{Value, json};
use support::engine::{Fixture, calls, engine_with};
use support::model_server::{ModelServer, Reply};
use support::path::KEY;
use support::{TestStore, add_user, settings, store};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const ALL: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
const BERLIN: &str = "Europe/Berlin";

fn berlin() -> TimeZone {
    TimeZoneDatabase::bundled().get(BERLIN).unwrap()
}

fn form(weekdays: &[&str], from: Time, to: Time) -> Form {
    Form {
        what: Event::Message,
        words: Vec::new(),
        weekdays: weekdays.iter().map(|&day| day.to_owned()).collect(),
        from,
        to,
        text: format!("The user writes from {from} on {}.", weekdays.join(", ")),
    }
}

fn about(words: &[&str], weekdays: &[&str], from: Time, to: Time) -> Form {
    let words = words.iter().map(|&word| word.to_owned()).collect();
    Form { what: Event::Topic, words, ..form(weekdays, from, to) }
}

fn hour(hour: i8) -> Time {
    clock(hour, 0, 0, 0)
}

fn days(from: Date, count: i64) -> impl Iterator<Item = Date> {
    (0..count).map(move |day| from.checked_add(day.days()).unwrap())
}

fn utc(at: DateTime) -> OffsetDateTime {
    let at = TimeZone::UTC.to_zoned_datetime(at).unwrap().timestamp();
    OffsetDateTime::from_unix_timestamp(at.as_second()).unwrap()
}

fn check(hit: bool, others_hit: u32, others: u32) -> Checked {
    Checked { hit, others_hit, others }
}

struct Bench {
    t: TestStore,
    timezone: &'static str,
}

async fn bench() -> Bench {
    let t = store().await;
    t.store.add_first_recipes(datetime!(2026-01-01 00:00 UTC)).await.unwrap();
    let b = Bench { t, timezone: "UTC" };
    b.run("INSERT INTO threads (id, user_id, name, origin, created_at, updated_at) VALUES (1, 1, 'a', 'web', '', '')")
        .await;
    b
}

impl Bench {
    async fn run(&self, sql: &'static str) {
        sqlx::raw_sql(sql).execute(&self.t.pool).await.unwrap();
    }

    async fn numbers(&self, sql: &'static str) -> Vec<i64> {
        sqlx::query_scalar(sql).fetch_all(&self.t.pool).await.unwrap()
    }

    /// Messages of the owner at these times by the clock in Greenwich.
    async fn wrote(&self, all: impl IntoIterator<Item = (DateTime, &str)>) {
        let mut tx = self.t.pool.begin().await.unwrap();
        for (at, text) in all {
            let run = "INSERT INTO runs (thread_id, kind, status, created_at) VALUES (1, 'chat', 'done', ?)";
            let run = sqlx::query(run).bind(utc(at)).execute(&mut *tx).await.unwrap().last_insert_rowid();
            let message =
                "INSERT INTO messages (thread_id, run_id, role, content, created_at) VALUES (1, ?, 'user', ?, ?)";
            sqlx::query(message).bind(run).bind(text).bind(utc(at)).execute(&mut *tx).await.unwrap();
        }
        tx.commit().await.unwrap();
    }

    /// One message on each of these days, at all hours from 10 to 22 in turn. So that there are times to compare with.
    async fn awake(&self, all: impl Iterator<Item = Date>) {
        self.wrote((10..22).cycle().zip(all).map(|(hour, day)| (day.at(hour, 45, 0, 0), "What is new?"))).await;
    }

    /// As a dream does.
    async fn expect(&self, form: Form, now: OffsetDateTime) -> i64 {
        let of = DreamOf { night: &now.date().to_string(), recipe: 7, material: &[], outside: false };
        let saved = self.t.store.save_dream(of, "test", Usage::default(), &[Written::Forecast(form)], now).await;
        assert_eq!(saved.unwrap(), 1);
        self.numbers("SELECT MAX(id) FROM forecasts").await[0]
    }

    fn job(&self, now: OffsetDateTime) -> Forecasts {
        let (store, timezone) = (self.t.store.clone(), self.timezone.to_owned());
        Forecasts::new(
            ForecastParts {
                store,
                owner: "alice".into(),
                timezone,
                after_start: Duration::ZERO,
                is_behind: Arc::new(|_| false),
            },
            now,
        )
    }

    async fn checks(&self, now: OffsetDateTime) {
        let job = self.job(now);
        for _ in 0..1000 {
            if job.next(now).await.unwrap() != Did::Something {
                return;
            }
        }
        panic!("it never ends");
    }

    async fn state(&self, forecast: i64) -> String {
        let sql = "SELECT state FROM forecasts WHERE id = ?";
        sqlx::query_scalar(sql).bind(forecast).fetch_one(&self.t.pool).await.unwrap()
    }

    /// Of each day that was counted, whether it came true.
    async fn days_of(&self, forecast: i64) -> Vec<(String, bool)> {
        let sql = "SELECT day, hit FROM forecast_days WHERE forecast_id = ? ORDER BY day";
        sqlx::query_as(sql).bind(forecast).fetch_all(&self.t.pool).await.unwrap()
    }

    /// The last change about a prediction.
    async fn last_change(&self) -> (i64, What, Source) {
        let change = self.t.store.changes_in(Area::Dreams, 1, None).await.unwrap().remove(0);
        assert_eq!(change.items[0].kind, Kind::Forecast);
        (change.id, change.what, change.by)
    }
}

/// Every hour of a day, so that no hour is one in which the owner never writes.
fn all_hours(day: Date) -> impl Iterator<Item = DateTime> {
    (0..24).map(move |hour| day.at(hour, 0, 0, 0))
}

/// Review focus 2.
#[tokio::test]
async fn who_writes_every_morning_does_not_write_on_mondays_above_all() {
    let (start, made) = (date(2026, 6, 1), date(2026, 8, 1));
    for (everywhere, state) in [(true, "dropped"), (false, "kept")] {
        let b = bench().await;
        // Nobody else would write in the morning, and everybody does in the afternoon.
        let mornings = days(start, 140).filter(|day| everywhere || day.weekday() == Weekday::Monday);
        b.wrote(mornings.map(|day| (day.at(8, 30, 0, 0), "Good morning."))).await;
        b.wrote(days(start, 140).map(|day| (day.at(15, 0, 0, 0), "And now?"))).await;
        b.awake(days(start, 140)).await;
        let mondays = b.expect(form(&["mon"], hour(8), hour(10)), utc(made.at(2, 0, 0, 0))).await;
        let daily = b.expect(form(&ALL, hour(8), hour(10)), utc(made.at(2, 0, 0, 0))).await;
        b.checks(utc(made.checked_add(70.days()).unwrap().at(0, 0, 0, 0))).await;
        assert_eq!(b.days_of(mondays).await.len(), 10);
        assert_eq!(b.state(mondays).await, state);
        // What is true of every day is known, and is no less so.
        assert_eq!(b.state(daily).await == "kept", everywhere);
    }
}

/// Review focus 5.
#[tokio::test]
async fn days_without_a_message_count_on_neither_side() {
    let (start, made) = (date(2026, 6, 1), date(2026, 8, 1));
    let holiday = |day: &Date| (date(2026, 8, 20)..date(2026, 9, 3)).contains(day);
    let b = bench().await;
    let there = || days(start, 130).filter(|day| !holiday(day));
    b.awake(there()).await;
    b.wrote(there().flat_map(|day| [(day.at(8, 30, 0, 0), "Good morning."), (day.at(15, 0, 0, 0), "And now?")])).await;
    let daily = b.expect(form(&ALL, hour(8), hour(10)), utc(made.at(2, 0, 0, 0))).await;
    b.checks(utc(date(2026, 8, 20).at(0, 0, 0, 0))).await;
    assert_eq!((b.state(daily).await.as_str(), b.days_of(daily).await.len()), ("kept", 18));
    b.checks(utc(date(2026, 9, 4).at(0, 0, 0, 0))).await;
    assert_eq!((b.state(daily).await.as_str(), b.days_of(daily).await.len()), ("kept", 19));
    // The same number of other times on each day that counts, and 14 days less.
    let sql = "SELECT others FROM forecast_days WHERE day IN ('2026-08-19', '2026-09-03') ORDER BY day";
    let others = b.numbers(sql).await;
    assert!(others[0] % 60 == 0 && others[1] % 46 == 0 && others[1] % 60 != 0, "{others:?}");
}

#[tokio::test]
async fn only_what_the_owner_writes_counts() {
    let b = bench().await;
    let guest = add_user(&b.t.pool, "guests").await;
    let (at, day) = (datetime!(2026-08-03 09:00 UTC), date(2026, 8, 3));
    // So that there is something to compare with, and the day counts.
    b.awake(days(date(2026, 7, 1), 41)).await;
    for (id, user, origin, kind, case, role, hidden) in [
        (11, guest, "matrix", "chat", false, "user", false),
        (12, 1, "worker", "worker", false, "user", false),
        (13, 1, "web", "notice", false, "assistant", false),
        (14, 1, "web", "chat", false, "user", true),
        (15, 1, "web", "chat", true, "user", false),
        (16, 1, "web", "nightly", false, "user", false),
    ] {
        let sql =
            "INSERT INTO threads (id, user_id, name, origin, created_at, updated_at) VALUES (?1, ?2, ?1, ?3, '', '')";
        sqlx::query(sql).bind(id).bind(user).bind(origin).execute(&b.t.pool).await.unwrap();
        let sql = "INSERT INTO runs (id, thread_id, kind, status, for_case, created_at) VALUES (1000 + ?1, ?1, ?2, 'done', ?3, ?4)";
        sqlx::query(sql).bind(id).bind(kind).bind(case).bind(at).execute(&b.t.pool).await.unwrap();
        let sql = "INSERT INTO messages (thread_id, run_id, role, content, hidden, created_at)
                   VALUES (?1, 1000 + ?1, ?2, 'Good morning.', ?3, ?4)";
        sqlx::query(sql).bind(id).bind(role).bind(hidden).bind(at).execute(&b.t.pool).await.unwrap();
    }
    let forecast = b.expect(form(&["mon"], hour(8), hour(10)), datetime!(2026-08-01 02:00 UTC)).await;
    b.checks(datetime!(2026-08-04 00:00 UTC)).await;
    assert_eq!(b.days_of(forecast).await, [(day.to_string(), false)]);

    // What was sent in time came only once the server was there again.
    b.run(
        "INSERT INTO chats (id, channel, address, kind, thread_id, created_at) VALUES (1, 'matrix', 'r', 'owner', 1, '');
         INSERT INTO runs (id, thread_id, kind, status, created_at) VALUES (2000, 1, 'chat', 'done', '2026-08-10T21:00:00Z');
         INSERT INTO messages (id, thread_id, run_id, role, content, created_at)
           VALUES (2000, 1, 2000, 'user', 'Morning.', '2026-08-10T21:00:00Z');
         INSERT INTO received (channel, event, chat_id, sender, content, state, message_id, sent_at, created_at)
           VALUES ('matrix', 'e', 1, 'a', '{}', 'done', 2000, '2026-08-10T09:00:00Z', '2026-08-10T21:00:00Z')",
    )
    .await;
    b.checks(datetime!(2026-08-11 00:00 UTC)).await;
    assert_eq!(b.days_of(forecast).await[1], ("2026-08-10".to_owned(), true));
}

fn said(at: impl IntoIterator<Item = DateTime>) -> Vec<Said> {
    let mut at: Vec<DateTime> = at.into_iter().collect();
    at.sort_unstable();
    at.into_iter().map(|at| Said::new(at, "Hello.")).collect()
}

#[test]
fn a_period_over_midnight_belongs_to_the_day_on_which_it_begins() {
    let friday = date(2026, 8, 7);
    let (first, late_at) = (date(2026, 7, 1), 18);
    let evenings = || days(first, 38).map(|day| day.at(late_at, 0, 0, 0)).chain(all_hours(first));
    let late = form(&["fri"], hour(22), hour(1));
    for (at, hit) in [
        (friday.at(0, 30, 0, 0), false),
        (friday.at(21, 59, 0, 0), false),
        (friday.at(22, 0, 0, 0), true),
        (date(2026, 8, 8).at(0, 59, 0, 0), true),
        (date(2026, 8, 8).at(1, 0, 0, 0), false),
        (date(2026, 8, 8).at(23, 0, 0, 0), false),
    ] {
        let found = checked(&late, &said(evenings().chain([at])), &[], friday, &TimeZone::UTC).unwrap();
        // The harder side: of the 7 other times of three hours on 5 Fridays, those with the evening in them.
        assert_eq!(found, check(hit, 5, 35), "{at}");
    }
    // Nothing was written on the day itself.
    let others = evenings().filter(|at| at.date() != friday).chain([date(2026, 8, 8).at(0, 30, 0, 0)]);
    assert_eq!(checked(&late, &said(others), &[], friday, &TimeZone::UTC), None);
}

#[tokio::test]
async fn a_period_over_midnight_is_checked_once_it_is_over() {
    let b = bench().await;
    b.wrote(days(date(2026, 7, 1), 40).map(|day| (day.at(23, 30, 0, 0), "Late."))).await;
    let forecast = b.expect(form(&["fri"], hour(22), hour(1)), datetime!(2026-08-06 02:00 UTC)).await;
    b.checks(datetime!(2026-08-08 00:59 UTC)).await;
    assert!(b.days_of(forecast).await.is_empty());
    b.checks(datetime!(2026-08-08 01:00 UTC)).await;
    assert_eq!(b.days_of(forecast).await, [("2026-08-07".to_owned(), true)]);
}

#[test]
fn a_period_goes_by_the_clock_when_that_changes() {
    // At 02:00 it is 03:00.
    let spring = date(2027, 3, 28);
    let writes = |until: Date, at: Time| {
        let days = days(until.checked_sub(50.days()).unwrap(), 51);
        let first = until.checked_sub(50.days()).unwrap();
        said(days.flat_map(move |day| [day.to_datetime(at), day.at(18, 0, 0, 0)]).chain(all_hours(first)))
    };
    let skipped = form(&["sun"], hour(2), hour(3));
    assert_eq!(checked(&skipped, &writes(spring, hour(1)), &[], spring, &berlin()), None, "there was no such hour");
    let next = date(2027, 4, 4);
    let found = checked(&skipped, &writes(next, hour(2)), &[], next, &berlin()).unwrap();
    // The day of the change has one such hour less to compare with: 7 Sundays before, with 23 other hours each.
    assert_eq!((found.hit, found.others), (true, 43), "the same hour on the other weekdays is harder");
    let shorter = form(&["sun"], hour(1), hour(3));
    assert!(checked(&shorter, &writes(spring, hour(1)), &[], spring, &berlin()).unwrap().hit);
    // And a whole side has one less if it lies on other days.
    let weekdays = form(&["mon"], hour(2), hour(3));
    let monday = date(2027, 3, 29);
    assert_eq!(checked(&weekdays, &writes(monday, hour(2)), &[], monday, &berlin()).unwrap().others, 42);
}

#[tokio::test]
async fn an_hour_that_comes_twice_counts_both_times() {
    let mut b = bench().await;
    b.timezone = BERLIN;
    b.wrote(days(date(2026, 9, 1), 55).map(|day| (day.at(16, 0, 0, 0), "Hello."))).await;
    b.wrote(all_hours(date(2026, 9, 1)).map(|at| (at, "Hello."))).await;
    // 02:30 for the second time.
    b.wrote([(date(2026, 10, 25).at(1, 30, 0, 0), "Still up.")]).await;
    let forecast = b.expect(form(&["sun"], hour(2), hour(3)), datetime!(2026-10-24 02:00 UTC)).await;
    b.checks(datetime!(2026-10-25 22:59 UTC)).await;
    assert!(b.days_of(forecast).await.is_empty(), "the day has 25 hours");
    b.checks(datetime!(2026-10-25 23:00 UTC)).await;
    assert_eq!(b.days_of(forecast).await, [("2026-10-25".to_owned(), true)]);
}

#[tokio::test]
async fn nine_checks_decide_nothing_and_ten_do() {
    for (at, state) in [(9, "kept"), (13, "dropped")] {
        let b = bench().await;
        let all = days(date(2026, 6, 1), 90);
        b.wrote(all.flat_map(|day| [(day.at(at, 0, 0, 0), "Hello."), (day.at(20, 0, 0, 0), "Bye.")])).await;
        b.awake(days(date(2026, 6, 1), 90)).await;
        let forecast = b.expect(form(&ALL, hour(8), hour(10)), datetime!(2026-08-01 02:00 UTC)).await;
        b.checks(datetime!(2026-08-10 23:59 UTC)).await;
        assert_eq!((b.days_of(forecast).await.len(), b.state(forecast).await.as_str()), (8, "checking"));
        b.checks(datetime!(2026-08-11 00:00 UTC)).await;
        assert_eq!((b.days_of(forecast).await.len(), b.state(forecast).await.as_str()), (9, "checking"));
        b.checks(datetime!(2026-08-12 00:00 UTC)).await;
        assert_eq!((b.days_of(forecast).await.len(), b.state(forecast).await.as_str()), (10, state));
        let what = if state == "kept" { What::Approved } else { What::Rejected };
        let (change, found, by) = b.last_change().await;
        assert_eq!((found, by), (what, Source::Regulator));
        // Undone, it begins anew with the days after that.
        let undone = b.t.store.undo(change, datetime!(2026-08-12 01:00 UTC)).await.unwrap();
        assert!(matches!(undone, Undone::Done(_)));
        assert_eq!(b.state(forecast).await, "checking");
        b.checks(datetime!(2026-08-22 00:00 UTC)).await;
        assert_eq!(b.state(forecast).await, "checking");
        b.checks(datetime!(2026-08-23 00:00 UTC)).await;
        assert_eq!(b.state(forecast).await, state);
    }
}

#[tokio::test]
async fn each_day_is_checked_once_and_in_order_also_after_the_server_was_off() {
    let mut b = bench().await;
    b.wrote(days(date(2026, 6, 1), 90).map(|day| (day.at(9, 0, 0, 0), "Hello."))).await;
    b.awake(days(date(2026, 6, 1), 90)).await;
    let daily = b.expect(form(&ALL, hour(8), hour(10)), datetime!(2026-08-01 02:00 UTC)).await;
    let weekends = b.expect(form(&["sat", "sun"], hour(8), hour(10)), datetime!(2026-08-01 02:00 UTC)).await;
    // It was off from the first day on. The job can be dropped after each step.
    let now = datetime!(2026-08-08 23:59 UTC);
    let mut before = 0;
    for day in 2..=7 {
        assert_eq!(b.job(now).next(now).await.unwrap(), Did::Something);
        let found = b.days_of(daily).await;
        assert_eq!((found.len(), found.last().unwrap().0.as_str()), (before + 1, format!("2026-08-0{day}").as_str()));
        before = found.len();
        b.t.reopen().await;
    }
    assert_ne!(b.job(now).next(now).await.unwrap(), Did::Something);
    let found: Vec<String> = b.days_of(weekends).await.into_iter().map(|(day, _)| day).collect();
    assert_eq!(found, ["2026-08-02"]);

    // The messengers are given time to bring what came meanwhile.
    let (store, timezone) = (b.t.store.clone(), "UTC".to_owned());
    let (now, after_start) = (now + Duration::DAY, Duration::minutes(5));
    let job = Forecasts::new(
        ForecastParts { store, owner: "alice".into(), timezone, after_start, is_behind: Arc::new(|_| false) },
        now,
    );
    assert_eq!(job.next(now).await.unwrap(), Did::NotBefore(now + after_start));
    assert_eq!(job.next(now + after_start).await.unwrap(), Did::Something);
}

#[tokio::test]
async fn one_that_is_no_longer_true_is_dropped() {
    let b = bench().await;
    let changes = date(2026, 9, 20);
    b.wrote(days(date(2026, 6, 1), 200).map(|day| (day.at(if day < changes { 9 } else { 11 }, 0, 0, 0), "Hello.")))
        .await;
    b.awake(days(date(2026, 6, 1), 200)).await;
    let forecast = b.expect(form(&ALL, hour(8), hour(10)), datetime!(2026-08-01 02:00 UTC)).await;
    b.checks(utc(changes.at(0, 0, 0, 0))).await;
    assert_eq!(b.state(forecast).await, "kept");
    b.checks(datetime!(2026-12-01 00:00 UTC)).await;
    assert_eq!(b.state(forecast).await, "dropped");
    let last = b.days_of(forecast).await.pop().unwrap().0.parse::<Date>().unwrap();
    let took = last.since(changes).unwrap().get_days();
    assert!((5..=20).contains(&took), "{took} days");
    // Undone, it is in use again.
    let (change, ..) = b.last_change().await;
    b.t.store.undo(change, datetime!(2026-12-01 01:00 UTC)).await.unwrap();
    let open = b.t.store.open_forecasts().await.unwrap();
    assert_eq!(open[0].state, ForecastState::Kept);
}

#[test]
fn it_is_looked_at_after_twice_as_many_checks_each_time_and_a_kept_one_after_each_ten() {
    let looks =
        |is_kept| (0..=90).filter_map(|checks| Some((checks, forecast_look(checks, is_kept)?))).collect::<Vec<_>>();
    assert_eq!(looks(false), [(10, 10), (20, 20), (40, 40), (80, 80)]);
    assert_eq!(looks(true)[..4], [(10, 10), (20, 20), (30, 30), (40, 30)]);
    assert_eq!(looks(true).len(), 9);
}

/// A day on which an owner writes more or less than on others, and the hours in which they are awake.
const AWAKE: std::ops::Range<i8> = 8..22;
const YEAR: i64 = 365;

/// In the first hour of this period there is something with this chance, up to this day.
struct Habit<'a> {
    form: &'a Form,
    chance: f64,
    until: Date,
}

impl<'a> Habit<'a> {
    fn for_ever(form: &'a Form, chance: f64) -> Option<Self> {
        Some(Self { form, chance, until: Date::MAX })
    }
}

/// What an owner writes in the 60 days before a prediction and in the year after it. In each waking hour there is something with
/// this chance, which is another one on each day, and in the other hours with the second one.
fn year_of(seed: &str, each_hour: f64, at_night: f64, habit: Option<Habit>) -> Vec<Said> {
    let mut random = Random::seeded(seed);
    let mut written = Vec::new();
    for day in days(date(2026, 1, 1), i64::from(FORECAST_DAYS) + YEAR + 1) {
        let busy = 0.4 + 1.2 * random.share();
        for hour in 0..24 {
            let each_hour = if AWAKE.contains(&hour) { each_hour } else { at_night };
            let is_habit = |Habit { form, until, .. }: &&Habit| {
                hour == form.from.hour()
                    && day < *until
                    && form.weekdays.iter().any(|name| *name == ALL[day.weekday().to_monday_zero_offset() as usize])
            };
            let chance = habit.as_ref().filter(is_habit).map_or(each_hour * busy, |habit| habit.chance);
            if random.share() < chance {
                written.push(Said::new(day.at(hour, (random.share() * 60.0) as i8, 0, 0), ""));
            }
        }
    }
    written
}

/// After how many days it was kept and dropped, by the code and the rules that the job goes by.
fn fate(form: &Form, said: &[Said], until_kept: bool) -> (Option<i64>, Option<i64>) {
    let made = date(2026, 1, 1).checked_add(i64::from(FORECAST_DAYS).days()).unwrap();
    let (mut checks, mut kept) = (Vec::new(), None);
    for (after, day) in (1..).zip(days(made.tomorrow().unwrap(), YEAR - 1)) {
        if form.weekdays.iter().any(|name| *name == ALL[day.weekday().to_monday_zero_offset() as usize]) {
            // Only what the job would read, or this takes minutes.
            let place = |day: Date| said.partition_point(|said| said.at().date() < day);
            let (first, last) = (day.checked_sub(60.days()).unwrap(), day.checked_add(2.days()).unwrap());
            if let Some(check) = checked(form, &said[place(first)..place(last)], &[], day, &TimeZone::UTC) {
                checks.push(check);
                if let Some(outlook) = outlook(&checks, kept.is_some()) {
                    if outlook.is_dropped {
                        return (kept, Some(after));
                    }
                    kept = kept.or(outlook.is_kept.then_some(after));
                }
            }
            if kept.is_none() && after >= 180 {
                return (None, Some(after));
            }
        }
        if until_kept && kept.is_some() {
            break;
        }
    }
    (kept, None)
}

/// On one weekday, from Monday to Friday and on all days.
const WEEKDAYS: [(&str, &[&str]); 3] =
    [("weekly", &["tue"]), ("workdays", &["mon", "tue", "wed", "thu", "fri"]), ("daily", &ALL)];

/// For each of these predictions what becomes of it, on all processors.
fn fates<F: Send>(count: usize, of: impl Fn(usize) -> F + Sync) -> Vec<F> {
    let threads = std::thread::available_parallelism().map_or(4, usize::from);
    let of = &of;
    std::thread::scope(|scope| {
        let all: Vec<_> = (0..threads)
            .map(|first| scope.spawn(move || (first..count).step_by(threads).map(of).collect::<Vec<_>>()))
            .collect();
        all.into_iter().flat_map(|one| one.join().unwrap()).collect()
    })
}

/// It is looked at again and again, so the 95% of one look do not say how often chance alone gets there. And hours of a day are
/// not independent of each other, which a formula would not know.
#[test]
fn few_without_any_worth_are_ever_kept_and_a_true_one_soon_is() {
    const COUNT: usize = 700;
    for (name, weekdays) in WEEKDAYS {
        let mut worthless = Vec::new();
        for (each_hour, at_night) in
            [(0.06, 0.0), (0.15, 0.0), (0.06, 0.01), (0.1, 0.01), (0.15, 0.01), (0.35, 0.01), (0.6, 0.01)]
        {
            let found = fates(COUNT, |one| {
                let (from, length) = (8 + (one % 11) as i8, 1 + (one % 3) as i8);
                let form = form(weekdays, hour(from), hour(from + length));
                let seed = format!("{name} {each_hour} {at_night} {one}");
                fate(&form, &year_of(&seed, each_hour, at_night, None), true).0
            });
            let kept = found.iter().flatten().count() as f64 / found.len() as f64;
            println!("worth nothing, {name}, {each_hour} an hour, {at_night} at night: {:.1}% kept", kept * 100.0);
            worthless.push(kept);
        }
        let soon = if name == "weekly" { 15 * 7 } else { 4 * 7 };
        let mut strong = Vec::new();
        for each_hour in [0.06, 0.15] {
            let found = fates(COUNT / 2, |one| {
                let from = 8 + (one % 12) as i8;
                let form = form(weekdays, hour(from), hour(from + 1));
                fate(
                    &form,
                    &year_of(&format!("habit {name} {each_hour} {one}"), each_hour, 0.01, Habit::for_ever(&form, 0.85)),
                    true,
                )
                .0
            });
            let kept = found.iter().flatten().filter(|after| **after <= soon).count() as f64 / found.len() as f64;
            println!("true in 85%, {name}, beside {each_hour} an hour: {:.1}% kept within {soon} days", kept * 100.0);
            strong.push(kept);
        }
        assert!(worthless.iter().all(|kept| *kept <= 0.1), "{name}: {worthless:?}");
        assert!(strong.iter().all(|kept| *kept >= 0.8), "{name}: {strong:?}");
    }
}

/// Of an evening only some hours are used, and what comes after midnight is another day, on which nothing may have been written.
#[test]
fn nor_are_those_about_evenings_nights_and_half_days() {
    const COUNT: usize = 240;
    for (name, weekdays) in WEEKDAYS {
        for length in [3, 6, 12] {
            for (each_hour, at_night) in [(0.06, 0.0), (0.06, 0.01), (0.15, 0.01), (0.35, 0.01)] {
                let found = fates(COUNT, |one| {
                    let from = 19 + (one % 3) as i8;
                    let form = form(weekdays, hour(from), hour((from + length) % 24));
                    let seed = format!("evening {name} {length} {each_hour} {at_night} {one}");
                    fate(&form, &year_of(&seed, each_hour, at_night, None), true).0
                });
                for from in 19..=21 {
                    let kept = found.iter().skip(from - 19).step_by(3).flatten().count() as f64 / (COUNT / 3) as f64;
                    let what =
                        format!("{name} from {from} for {length} hours, {each_hour} an hour, {at_night} at night");
                    println!("worth nothing, {what}: {:.1}% kept", kept * 100.0);
                }
                let kept = found.iter().flatten().count() as f64 / COUNT as f64;
                println!("in all, {name}, {length} hours, {each_hour}, {at_night}: {:.1}% kept", kept * 100.0);
                assert!(kept <= 0.1, "{name}, {length}, {each_hour}, {at_night}: {kept}");
            }
        }
    }
}

/// With only the newest 30 checks most weekly ones would stay for the rest of the year.
#[test]
fn a_habit_that_has_ended_is_soon_expected_no_more_and_one_that_has_not_still_is() {
    const COUNT: usize = 200;
    /// After 20 weeks.
    const ENDS: i64 = 140;
    let made = date(2026, 1, 1).checked_add(i64::from(FORECAST_DAYS).days()).unwrap();
    let mut wrong = Vec::new();
    for (name, weekdays) in WEEKDAYS {
        for (chance, most_left, most_lost) in [(0.85, 0.15, 0.02), (0.7, 0.15, 0.05)] {
            let of = |one: usize, until: Date| {
                let from = 8 + (one % 12) as i8;
                let form = form(weekdays, hour(from), hour(from + 1));
                let seed = format!("ends {name} {chance} {one}");
                fate(&form, &year_of(&seed, 0.15, 0.01, Some(Habit { form: &form, chance, until })), false)
            };
            let share = |count: usize, all: usize| count as f64 / all.max(1) as f64;
            let kept = |found: &[(Option<i64>, Option<i64>)]| -> Vec<Option<i64>> {
                let in_time = found.iter().filter(|(kept, _)| kept.is_some_and(|after| after <= ENDS));
                in_time.map(|(_, dropped)| *dropped).collect()
            };
            let ended = kept(&fates(COUNT, |one| of(one, made.checked_add(ENDS.days()).unwrap())));
            let ended: Vec<_> = ended.into_iter().filter(|dropped| dropped.is_none_or(|after| after > ENDS)).collect();
            let left = share(ended.iter().filter(|dropped| dropped.is_none()).count(), ended.len());
            let mut after: Vec<i64> = ended.iter().flatten().map(|after| after - ENDS).collect();
            after.sort_unstable();
            let all = kept(&fates(COUNT, |one| of(one, Date::MAX)));
            let lost = share(all.iter().flatten().count(), all.len());
            println!(
                "{chance} {name}: {:.1}% of {} left 225 days after the end, half gone after {:?} days; {:.1}% of {} lost in a year",
                left * 100.0,
                ended.len(),
                after.get(after.len() / 2),
                lost * 100.0,
                all.len()
            );
            wrong.extend(
                (left > most_left || lost > most_lost).then(|| format!("{name} {chance}: {left} left, {lost} lost")),
            );
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// The job, asked each hour while messages come, decides as the simulation does.
#[tokio::test]
async fn in_a_year_the_job_decides_as_the_simulation() {
    let made = date(2026, 1, 1).checked_add(i64::from(FORECAST_DAYS).days()).unwrap();
    let habit = form(&["tue", "thu"], hour(9), hour(10));
    let said = year_of("the job", 0.15, 0.01, Habit::for_ever(&habit, 0.8));
    let forms: Vec<Form> = [
        habit,
        form(&["mon", "tue", "wed", "thu", "fri"], hour(8), hour(10)),
        form(&ALL, hour(12), hour(15)),
        form(&["tue"], hour(9), hour(12)),
        form(&["wed"], hour(18), hour(20)),
        form(&ALL, hour(10), hour(20)),
    ]
    .into();
    let b = bench().await;
    for form in &forms {
        b.expect(form.clone(), utc(made.at(2, 0, 0, 0))).await;
    }
    let mut left = said.iter().map(Said::at).peekable();
    let end = made.checked_add(YEAR.days()).unwrap().at(0, 0, 0, 0);
    let mut now = made.at(3, 0, 0, 0);
    while now <= end {
        let mut come = Vec::new();
        while let Some(at) = left.next_if(|at| *at < now) {
            come.push((at, "Hello."));
        }
        if !come.is_empty() {
            b.wrote(come).await;
        }
        b.checks(utc(now)).await;
        now = now.checked_add(1.hour()).unwrap();
    }
    let sql = "SELECT (SELECT COUNT(*) FROM changed x JOIN changes c ON c.id = x.change_id
                       WHERE x.kind = 'forecast' AND x.item = f.id AND c.what = 'approved'), state = 'dropped',
                      COALESCE(checked_until, '') FROM forecasts f ORDER BY id";
    let found: Vec<(bool, bool, String)> = sqlx::query_as(sql).fetch_all(&b.t.pool).await.unwrap();
    assert!(found.iter().any(|(kept, ..)| *kept) && found.iter().any(|(_, dropped, _)| *dropped), "{found:?}");
    for (form, (kept, dropped, until)) in forms.iter().zip(found) {
        let (kept_after, dropped_after) = fate(form, &said, false);
        assert_eq!((kept, dropped), (kept_after.is_some(), dropped_after.is_some()), "{}", form.text);
        if let Some(after) = dropped_after {
            assert_eq!(until, made.checked_add(after.days()).unwrap().to_string(), "{}", form.text);
        }
    }
}

fn recipe(days_back: u32) -> Recipe {
    let settings = RecipeSettings { seeds: 8, low: 0.3, high: 0.6, most: 3, days_back };
    Recipe { id: 7, phase: PhaseName::Prediction, settings, prompt: String::new(), parent: None, why: String::new() }
}

impl Bench {
    fn phase(&self) -> Prediction {
        Prediction {
            store: self.t.store.clone(),
            owner: "alice".into(),
            timezone: self.timezone.to_owned(),
            language: "en".into(),
        }
    }

    async fn material(&self, days_back: u32, night: Date) -> Result<Material, String> {
        self.phase().material(&recipe(days_back), night).await.unwrap()
    }
}

/// Invoices on Friday afternoons, and something else each morning.
async fn with_invoices() -> Bench {
    let b = bench().await;
    for day in days(date(2026, 7, 1), 31) {
        b.wrote([(day.at(7, 10, 0, 0), "What is the weather?")]).await;
        if day.weekday() == Weekday::Friday {
            let invoices =
                [(day.at(12, 5, 0, 0), "Write the Invoice."), (day.at(13, 5, 0, 0), "And send the invoices.")];
            b.wrote(invoices).await;
        }
    }
    b
}

#[tokio::test]
async fn code_counts_what_a_model_is_asked_about() {
    let mut b = with_invoices().await;
    b.timezone = BERLIN;
    b.run(
        "INSERT INTO tasks (thread_id, content, mode, created_at) VALUES (1, 'x', 'reminder', '2026-07-08T06:00:00Z');
         INSERT INTO tasks (thread_id, content, mode, asked_run, created_at)
           VALUES (1, 'x', 'reminder', 1, '2026-07-09T06:00:00Z')",
    )
    .await;
    b.expect(form(&["sun"], hour(8), hour(10)), datetime!(2026-07-20 02:00 UTC)).await;
    let material = b.material(30, date(2026, 8, 1)).await.unwrap();
    assert_eq!((material.memories.len(), material.texts.len(), material.outside), (0, 0, false));
    for line in [
        "The last 30 days. The user wrote 40 messages, on 30 of these days.",
        "- mon (wrote on 4 of them): 09:00 4 on 4 days\n",
        "- fri (wrote on 5 of them): 09:00 5 on 5 days, 14:00 5 on 5 days, 15:00 5 on 5 days\n",
        "- \"invoice\": 10; fri 14:00 5, fri 15:00 5\n",
        "# Tasks that the user added by hand\n\nwed 08:00 1\n",
        "- \"The user writes from 08:00:00 on sun.\"\n",
        "Write at most 3 predictions.",
    ] {
        assert!(material.text.contains(line), "{line}\n\n{}", material.text);
    }
    // In too many of them, and no whole message.
    assert!(!material.text.contains("weather\"") && !material.text.contains("And send"), "{}", material.text);

    // The night itself is not over, and what is older does not count.
    let week = b.material(7, date(2026, 7, 8)).await.unwrap();
    assert!(week.text.starts_with("The last 7 days. The user wrote 9 messages, on 7 of these days."), "{}", week.text);
    let why = b.material(7, date(2026, 7, 7)).await.unwrap_err();
    assert_eq!(why, "That takes messages on at least 7 different days.");
}

#[tokio::test]
async fn all_forms_of_a_word_count_as_one_topic() {
    let b = bench().await;
    for (at, day) in days(date(2026, 7, 1), 30).enumerate() {
        let text = ["Write the invoice.", "Send the invoices.", "How are you?"][at % 3];
        b.wrote([(day.at(9, 0, 0, 0), text), (day.at(12, 0, 0, 0), "And now?"), (day.at(13, 0, 0, 0), "Fine.")]).await;
    }
    let text = b.material(30, date(2026, 7, 31)).await.unwrap().text;
    assert!(text.contains(": 20; "), "{text}");
    assert_eq!(text.matches("invoice").count(), 1, "{text}");
}

#[tokio::test]
async fn one_busy_evening_is_no_habit() {
    let b = bench().await;
    b.wrote(days(date(2026, 7, 1), 30).map(|day| (day.at(9, 0, 0, 0), "Hello."))).await;
    let found =
        |material: &Material| b.phase().read(&answer(&[proposed("message", "fri", "20:00", "21:00")]), material).len();
    for (friday, expected) in [(3, 0), (10, 0), (17, 1)] {
        b.wrote((0..5).map(|minute| (date(2026, 7, friday).at(20, minute, 0, 0), "Hello."))).await;
        let material = b.material(30, date(2026, 7, 31)).await.unwrap();
        assert_eq!(found(&material), expected, "{friday}");
    }
}

#[test]
fn what_is_expected_is_said_in_the_language_of_the_settings() {
    let message = form(&ALL, hour(22), hour(1));
    let topic = about(&["invoice", "tax"], &["mon", "wed", "fri"], hour(12), hour(14));
    for (language, of_message, of_topic) in [
        (
            "en",
            "The user often writes every day from 22:00 to 01:00.",
            "The user often writes about \"invoice\" or \"tax\" on Mondays, on Wednesdays and on Fridays from 12:00 to 14:00.",
        ),
        (
            "de",
            "Der Benutzer schreibt oft täglich von 22:00 bis 01:00 Uhr.",
            "Der Benutzer schreibt oft montags, mittwochs und freitags von 12:00 bis 14:00 Uhr über „invoice“ oder „tax“.",
        ),
        (
            "ja",
            "ユーザーは毎日の22:00から01:00によくメッセージを書きます。",
            "ユーザーは月曜日、水曜日と金曜日の12:00から14:00に「invoice」または「tax」についてよくメッセージを書きます。",
        ),
        (
            "xx",
            "The user often writes every day from 22:00 to 01:00.",
            "The user often writes about \"invoice\" or \"tax\" on Mondays, on Wednesdays and on Fridays from 12:00 to 14:00.",
        ),
    ] {
        assert_eq!((message.sentence(language).as_str(), topic.sentence(language).as_str()), (of_message, of_topic));
    }
    let others = ["es", "fr", "it", "zh"].map(|language| topic.sentence(language));
    for (at, one) in others.iter().enumerate() {
        assert!(one.contains("tax") && one.contains("12:00") && !one.contains('{'), "{one}");
        assert!(!others[..at].contains(one) && *one != topic.sentence("en"), "{one}");
    }
}

/// What was sent comes only once the messenger is there again. One that is broken for good holds up nothing for ever.
#[tokio::test]
async fn a_day_waits_for_a_messenger_that_is_away() {
    let b = bench().await;
    b.wrote(without_habits("away", date(2026, 7, 1), 50, 0.3).into_iter().map(|at| (at, "Hello."))).await;
    let forecast = b.expect(form(&ALL, hour(8), hour(10)), datetime!(2026-08-01 02:00 UTC)).await;
    let is_away = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let away = is_away.clone();
    let parts = ForecastParts {
        store: b.t.store.clone(),
        owner: "alice".into(),
        timezone: "UTC".into(),
        after_start: Duration::ZERO,
        is_behind: Arc::new(move |_| away.load(std::sync::atomic::Ordering::Relaxed)),
    };
    let job = Forecasts::new(parts, datetime!(2026-08-01 02:00 UTC));
    let now = datetime!(2026-08-05 01:00 UTC);
    assert_eq!(job.next(now).await.unwrap(), Did::Nothing);
    assert_eq!(job.next(now + Duration::DAY).await.unwrap(), Did::Something, "three days after the first one");
    assert_eq!(b.days_of(forecast).await.len(), 1);
    assert_eq!(job.next(now + Duration::DAY).await.unwrap(), Did::Nothing);
    is_away.store(false, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(job.next(now + Duration::DAY).await.unwrap(), Did::Something);
}

fn answer(predictions: &[Value]) -> Value {
    json!({"predictions": predictions})
}

fn invoices() -> Value {
    json!({"what": "topic", "words": ["Invoice"], "weekdays": ["fri"], "from": "12:00", "to": "14:00"})
}

#[tokio::test]
async fn only_what_code_can_check_and_what_has_happened_is_expected() {
    let b = with_invoices().await;
    let material = b.material(30, date(2026, 8, 1)).await.unwrap();
    let read = |given: Value| b.phase().read(&answer(&[given]), &material);
    let fine = about(&["invoice"], &["fri"], hour(12), hour(14));
    let text = "The user often writes about \"invoice\" on Fridays from 12:00 to 14:00.".to_owned();
    assert_eq!(read(invoices()), [Written::Forecast(Form { text, ..fine })]);

    let changed = |changes: &[(&str, Value)]| {
        let mut given = invoices();
        for (name, value) in changes {
            given[*name] = value.clone();
        }
        read(given)
    };
    for (why, changes) in [
        ("an unknown event", vec![("what", json!("mood"))]),
        ("no words", vec![("words", json!([]))]),
        ("a word that nobody wrote", vec![("words", json!(["invoice", "taxes"]))]),
        ("no single word", vec![("words", json!(["weather invoice"]))]),
        ("a word that says nothing", vec![("words", json!(["the"]))]),
        ("no weekday", vec![("weekdays", json!([]))]),
        ("an unknown weekday", vec![("weekdays", json!(["fri", "someday"]))]),
        ("no time", vec![("from", json!("noon"))]),
        ("no length", vec![("to", json!("12:00"))]),
        ("less than an hour", vec![("to", json!("12:59"))]),
        ("more than half a day", vec![("to", json!("00:01"))]),
        ("another day", vec![("weekdays", json!(["thu"]))]),
        ("five events only with the end", vec![("from", json!("14:00")), ("to", json!("16:00"))]),
    ] {
        assert!(changed(&changes).is_empty(), "{why}");
    }
    let hours = |from: &str, to: &str| changed(&[("from", json!(from)), ("to", json!(to))]).len();
    assert_eq!((hours("13:00", "14:00"), hours("12:00", "24:00"), hours("13:06", "14:06")), (1, 1, 0));
    // Words are no part of what is about any message, and the weekdays have one order.
    let any = changed(&[("what", json!("message")), ("weekdays", json!(["Fri", "mon", "fri"]))]);
    let [Written::Forecast(any)] = &any[..] else { panic!("{any:?}") };
    assert_eq!((any.words.len(), any.weekdays.join(" ")), (0, "mon fri".to_owned()));
    for nothing in [json!({}), json!({"predictions": "none"}), json!({"predictions": [1, {}]})] {
        assert!(b.phase().read(&nothing, &material).is_empty(), "{nothing}");
    }
}

const PROMPT: &str = include_str!("../prompts/dream/prediction.txt");

impl Bench {
    /// A night of one request.
    async fn night(&self, server: &ModelServer, now: OffsetDateTime) {
        let mut backend = settings().backends.remove(0);
        backend.base_url = Some(server.url());
        let job = Housekeeping::new(HousekeepingParts {
            store: self.t.store.clone(),
            files: Files::new(Path::new("/nowhere")),
            workspace: "/nowhere".into(),
            window: Window::default(),
            timezone: "UTC".into(),
            asks: false,
            asks_causes: false,
            nights: Nights::default(),
            retires: false,
            pairs: None,
            dreams: Some(Dreams::new(DreamParts {
                store: self.t.store.clone(),
                backends: Pool::new(vec![Arc::new(NamedBackend::new(&backend).unwrap())]),
                redactor: Redactor::new([KEY.to_owned()]),
                phases: vec![Registered::new(self.phase(), PROMPT)],
                requests: 1,
            })),
        });
        for _ in 0..1000 {
            if job.next(now).await.unwrap() != Did::Something {
                return;
            }
        }
        panic!("it never ends");
    }
}

#[tokio::test]
async fn nothing_is_expected_twice_or_soon_after_it_was_dropped() {
    let b = with_invoices().await;
    b.run("INSERT INTO nights (day, job, ended_at) VALUES ('before', 'dreams', '2026-07-31T03:00:00Z')").await;
    // All of the time that the three recipes look back over.
    b.wrote(days(date(2026, 8, 1), 90).map(|day| (day.at(7, 10, 0, 0), "What is the weather?"))).await;
    b.wrote(days(date(2026, 8, 1), 90).map(|day| (day.at(12, 10, 0, 0), "Where is the invoice?"))).await;
    let server = ModelServer::start().await;
    let all = answer(&[invoices(), invoices()]).to_string();
    let count = async || b.numbers("SELECT COUNT(*) FROM forecasts").await[0];

    server.reply(Reply::Text(all.clone()));
    b.night(&server, datetime!(2026-08-10 02:00 UTC)).await;
    assert_eq!(count().await, 1);
    server.reply(Reply::Text(all.clone()));
    b.night(&server, datetime!(2026-08-11 02:00 UTC)).await;
    assert_eq!(count().await, 1);

    let (added, ..) = b.last_change().await;
    b.t.store.undo(added, datetime!(2026-08-11 12:00 UTC)).await.unwrap();
    assert_eq!(b.state(1).await, "dropped");
    server.reply(Reply::Text(all.clone()));
    b.night(&server, datetime!(2026-10-10 02:00 UTC)).await;
    assert_eq!(count().await, 1, "59 days later");
    server.reply(Reply::Text(all));
    b.night(&server, datetime!(2026-10-11 02:00 UTC)).await;
    assert_eq!(count().await, 2);
    let asked = server.requests().pop().unwrap();
    assert!(asked["messages"][1]["content"].as_str().unwrap().contains("# Messages by weekday and hour"));
}

/// What an owner writes who has no habits but that of being awake from 8 to 22.
fn without_habits(seed: &str, from: Date, count: i64, each_hour: f64) -> Vec<DateTime> {
    let mut random = Random::seeded(seed);
    let hours = days(from, count).flat_map(|day| (8..22).map(move |hour| day.at(hour, 0, 0, 0)));
    let mut written = Vec::new();
    for at in hours {
        if random.share() < each_hour {
            written.push(at.checked_add(((random.share() * 59.0) as i64).minutes()).unwrap());
        }
    }
    written
}

/// A day on which nothing was written yet does not count for less than one on which something was.
#[tokio::test]
async fn what_is_found_hour_by_hour_is_what_is_found_afterwards() {
    let (made, end) = (date(2026, 8, 1), date(2026, 8, 24));
    let written = without_habits("hours", date(2026, 7, 1), 54, 0.15);
    let of = |b: Bench| async move {
        for form in [
            form(&["mon", "tue", "wed", "thu", "fri"], hour(8), hour(10)),
            form(&ALL, hour(22), hour(1)),
            form(&ALL, hour(8), hour(9)),
        ] {
            b.expect(form, utc(made.at(2, 0, 0, 0))).await;
        }
        b
    };
    let (live, after) = (of(bench().await).await, of(bench().await).await);
    after.wrote(written.iter().map(|at| (*at, "Hello."))).await;
    after.checks(utc(end.at(0, 0, 0, 0))).await;
    let mut left = written.into_iter().peekable();
    let mut now = made.at(0, 0, 0, 0);
    while now <= end.at(0, 0, 0, 0) {
        let mut come = Vec::new();
        while let Some(at) = left.next_if(|at| *at < now) {
            come.push((at, "Hello."));
        }
        live.wrote(come).await;
        live.checks(utc(now)).await;
        now = now.checked_add(1.hour()).unwrap();
    }
    let rows = "SELECT day || ' ' || forecast_id || ' ' || hit || ' ' || others_hit || ' ' || others FROM forecast_days
                ORDER BY forecast_id, day";
    let rows = async |b: &Bench| sqlx::query_scalar::<_, String>(rows).fetch_all(&b.t.pool).await.unwrap();
    let found = rows(&after).await;
    assert!(found.len() >= 30 && found.iter().any(|row| row.contains(" 1 0 ")), "{found:#?}");
    assert_eq!(rows(&live).await, found);
}

/// Nobody writes at night, so whoever is awake writes more in the daytime than at the other times of a day.
#[tokio::test]
async fn being_awake_is_no_habit() {
    let b = bench().await;
    let (start, made) = (date(2026, 6, 1), date(2026, 8, 1));
    b.wrote(without_habits("awake", start, 180, 0.12).into_iter().map(|at| (at, "Hello."))).await;
    let forms = [(10, 20), (8, 22), (9, 12), (10, 14)];
    for (from, to) in forms {
        b.expect(form(&ALL, hour(from), hour(to)), utc(made.at(2, 0, 0, 0))).await;
    }
    b.checks(utc(date(2026, 11, 20).at(0, 0, 0, 0))).await;
    for (forecast, hours) in (1..).zip(forms) {
        assert_ne!(b.state(forecast).await, "kept", "{hours:?}");
    }
}

impl Bench {
    /// A run of Kuang by itself that has ended at this time.
    async fn told(&self, at: DateTime, kind: &str, hops: u32) {
        let run =
            "INSERT INTO runs (thread_id, kind, status, hops, created_at, ended_at) VALUES (1, ?1, 'done', ?2, ?3, ?3)";
        sqlx::query(run).bind(kind).bind(hops).bind(utc(at)).execute(&self.t.pool).await.unwrap();
    }
}

#[tokio::test]
async fn an_answer_to_something_that_kuang_has_said_by_itself_shows_no_habit() {
    for (kind, hops, counts) in [("notice", 0, false), ("chat", 1, false), ("chat", 0, true)] {
        let b = bench().await;
        for day in days(date(2026, 6, 1), 75) {
            b.told(day.at(8, 0, 0, 0), kind, hops).await;
            b.wrote([(day.at(8, 20, 0, 0), "Done."), (day.at(15, 0, 0, 0), "And now?")]).await;
        }
        // Long after it, so it is no answer.
        b.wrote([(date(2026, 8, 3).at(9, 30, 0, 0), "Something else.")]).await;
        let forecast = b.expect(form(&["mon", "tue"], hour(8), hour(10)), datetime!(2026-08-01 02:00 UTC)).await;
        b.checks(datetime!(2026-08-05 01:00 UTC)).await;
        let hits: Vec<bool> = b.days_of(forecast).await.into_iter().map(|(_, hit)| hit).collect();
        assert_eq!(hits, [true, counts], "{kind} {hops}");
    }
}

/// A topic that the prompt has named comes up because of that.
#[tokio::test]
async fn a_prediction_does_not_make_itself_true() {
    let b = bench().await;
    for day in days(date(2026, 6, 1), 80) {
        b.wrote([(day.at(9, 0, 0, 0), "Good morning."), (day.at(12, 30, 0, 0), "Where is the invoice?")]).await;
    }
    let forecast = b.expect(about(&["invoice"], &["fri"], hour(12), hour(14)), datetime!(2026-08-01 02:00 UTC)).await;
    // The prompt of the morning had it on one Friday, and that of the message itself on the next.
    for (day, hour) in [("2026-08-07", "09"), ("2026-08-14", "12")] {
        let sql = "INSERT INTO expected (run_id, forecast_id, place, day)
                   SELECT id, ?, 0, ?2 FROM runs WHERE created_at LIKE ?2 || 'T' || ?3 || '%'";
        let done = sqlx::query(sql).bind(forecast).bind(day).bind(hour).execute(&b.t.pool).await.unwrap();
        assert_eq!(done.rows_affected(), 1);
    }
    b.checks(datetime!(2026-08-15 01:00 UTC)).await;
    assert_eq!(b.days_of(forecast).await, [("2026-08-14".to_owned(), true)], "the day before says nothing");
}

/// It can have come up only because Kuang has spoken of it, so that says neither that it was to be expected nor that it was not.
#[tokio::test]
async fn a_day_on_which_a_topic_came_up_only_in_messages_that_do_not_count_is_left_out() {
    let b = bench().await;
    let fridays = [date(2026, 8, 7), date(2026, 8, 14), date(2026, 8, 21), date(2026, 8, 28), date(2026, 9, 4)];
    for day in days(date(2026, 6, 1), 100) {
        let text = if fridays.contains(&day) { "What is the weather?" } else { "Where is the invoice?" };
        b.wrote([(day.at(9, 0, 0, 0), "Good morning."), (day.at(16, 30, 0, 0), text)]).await;
    }
    let forecast = b.expect(about(&["invoice"], &["fri"], hour(12), hour(14)), datetime!(2026-08-01 02:00 UTC)).await;
    let asked = "Where is the invoice?";
    // As an answer to a notice, in its time and at another one.
    b.told(fridays[0].at(12, 20, 0, 0), "notice", 0).await;
    b.wrote([(fridays[0].at(12, 30, 0, 0), asked)]).await;
    b.told(fridays[1].at(18, 0, 0, 0), "notice", 0).await;
    b.wrote([(fridays[1].at(18, 10, 0, 0), asked)]).await;
    // Besides, in one that counts, but at another time.
    b.told(fridays[2].at(18, 0, 0, 0), "notice", 0).await;
    b.wrote([(fridays[2].at(18, 10, 0, 0), asked), (fridays[2].at(21, 0, 0, 0), asked)]).await;
    // In its time it counts, whatever else there was. And on the last day it did not come up at all.
    b.told(fridays[3].at(18, 0, 0, 0), "notice", 0).await;
    b.wrote([(fridays[3].at(12, 30, 0, 0), asked), (fridays[3].at(18, 10, 0, 0), asked)]).await;
    b.checks(datetime!(2026-09-05 01:00 UTC)).await;
    let expected = [(fridays[2], false), (fridays[3], true), (fridays[4], false)];
    assert_eq!(b.days_of(forecast).await, expected.map(|(day, hit)| (day.to_string(), hit)));
}

fn proposed(what: &str, weekday: &str, from: &str, to: &str) -> Value {
    let words = if what == "topic" { json!(["invoice"]) } else { json!([]) };
    json!({"what": what, "words": words, "weekdays": [weekday], "from": from, "to": to})
}

fn on(weekdays: &[&str], given: Value) -> Value {
    let mut given = given;
    given["weekdays"] = json!(weekdays);
    given
}

/// Otherwise it could never be checked, and would only take the place of another one.
#[tokio::test]
async fn what_has_nothing_to_be_compared_with_is_not_expected() {
    let b = bench().await;
    b.wrote(without_habits("nothing", date(2026, 6, 1), 61, 0.5).into_iter().map(|at| (at, "Hello."))).await;
    let material = b.material(60, date(2026, 8, 1)).await.unwrap();
    let is_taken = |weekdays: &[&str], from: &str, to: &str| {
        let given = on(weekdays, proposed("message", "mon", from, to));
        !b.phase().read(&answer(&[given]), &material).is_empty()
    };
    // The owner is awake for 14 hours.
    assert!(!is_taken(&ALL, "08:00", "20:00"));
    assert!(is_taken(&ALL, "08:00", "12:00"));
    assert!(is_taken(&["mon"], "08:00", "20:00"), "the other weekdays are there");
}

#[tokio::test]
async fn at_most_five_of_those_that_are_checked_are_about_one_weekday() {
    let b = with_daily_invoices().await;
    let server = ModelServer::start().await;
    for from in 0..4 {
        b.expect(form(&["sun"], hour(from), hour(from + 1)), datetime!(2026-08-09 02:00 UTC)).await;
    }
    let of = |weekdays: &[&str]| on(weekdays, proposed("topic", "fri", "12:00", "14:00"));
    let all = [of(&["fri"]), of(&["mon"]), of(&["tue", "wed"])];
    server.reply(Reply::Text(answer(&all).to_string()));
    b.night(&server, datetime!(2026-08-10 02:00 UTC)).await;
    let sql = "SELECT json_extract(form, '$.weekdays') FROM forecasts WHERE id > 4 ORDER BY id";
    let found: Vec<String> = sqlx::query_scalar(sql).fetch_all(&b.t.pool).await.unwrap();
    assert_eq!(found, [r#"["fri"]"#, r#"["tue","wed"]"#]);
}

#[tokio::test]
async fn the_model_is_told_what_is_expected_and_what_was_dropped_lately() {
    let b = with_daily_invoices().await;
    for (at, hour_of_day) in [(1, 8), (2, 10), (3, 12)] {
        let id =
            b.expect(form(&["sun"], hour(hour_of_day), hour(hour_of_day + 1)), datetime!(2026-05-01 02:00 UTC)).await;
        assert_eq!(id, at);
    }
    b.run(
        "UPDATE forecasts SET state = 'dropped', dropped_at = '2026-08-01T00:00:00Z' WHERE id = 2;
         UPDATE forecasts SET state = 'dropped', dropped_at = '2026-05-20T00:00:00Z' WHERE id = 3",
    )
    .await;
    let text = b.material(30, date(2026, 8, 10)).await.unwrap().text;
    assert!(text.contains("from 08:00:00 on sun") && text.contains("from 10:00:00 on sun"), "{text}");
    assert!(!text.contains("from 12:00:00 on sun"), "{text}");
}

/// Invoices at noon and something else in the morning of each day, for so long that each recipe has enough of it.
async fn with_daily_invoices() -> Bench {
    let b = bench().await;
    b.run("INSERT INTO nights (day, job, ended_at) VALUES ('before', 'dreams', '2026-07-31T03:00:00Z')").await;
    b.wrote(days(date(2026, 5, 1), 180).map(|day| (day.at(7, 10, 0, 0), "What is the weather?"))).await;
    b.wrote(days(date(2026, 5, 1), 180).map(|day| (day.at(12, 30, 0, 0), "Where is the invoice?"))).await;
    b.run("UPDATE recipes SET settings = json_set(settings, '$.days_back', 60) WHERE phase = 'prediction'").await;
    b
}

#[tokio::test]
async fn what_is_nearly_expected_already_is_not_expected_once_more() {
    let b = with_daily_invoices().await;
    let server = ModelServer::start().await;
    let count = async || b.numbers("SELECT COUNT(*) FROM forecasts").await[0];
    let mut night = datetime!(2026-08-10 02:00 UTC);
    for (given, expected) in [
        (proposed("topic", "fri", "12:00", "14:00"), 1),
        // Half of the longer one.
        (proposed("topic", "fri", "11:00", "13:00"), 1),
        (proposed("topic", "fri", "11:00", "15:00"), 1),
        (proposed("topic", "fri", "12:00", "20:00"), 2),
        (proposed("topic", "fri", "10:40", "12:39"), 3),
        (proposed("topic", "mon", "12:00", "14:00"), 4),
        (proposed("message", "fri", "12:00", "14:00"), 5),
        // It shares one day of two, and then two of three.
        (on(&["mon", "tue"], proposed("topic", "mon", "12:00", "14:00")), 6),
        (on(&["mon", "tue", "wed"], proposed("topic", "mon", "12:00", "14:00")), 6),
    ] {
        server.reply(Reply::Text(answer(std::slice::from_ref(&given)).to_string()));
        b.night(&server, night).await;
        assert_eq!(count().await, expected, "{given}");
        night += Duration::DAY;
    }
}

#[tokio::test]
async fn at_most_ten_are_checked_at_once() {
    let b = with_daily_invoices().await;
    let server = ModelServer::start().await;
    for from in 0..9 {
        b.expect(form(&["sat", "sun"], hour(from), hour(from + 1)), datetime!(2026-08-09 02:00 UTC)).await;
    }
    let two = [proposed("topic", "fri", "12:00", "14:00"), proposed("topic", "mon", "12:00", "14:00")];
    server.reply(Reply::Text(answer(&two).to_string()));
    b.night(&server, datetime!(2026-08-10 02:00 UTC)).await;
    assert_eq!(b.numbers("SELECT COUNT(*) FROM forecasts").await, [10]);
    // No model is asked for what there is no room for.
    b.night(&server, datetime!(2026-08-11 02:00 UTC)).await;
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn what_stays_undecided_is_dropped() {
    // On every second day at each of two times, so neither is better than the other.
    let b = bench().await;
    let all = days(date(2026, 1, 1), 300).enumerate();
    b.wrote(all.map(|(at, day)| (day.at(if at % 2 == 0 { 8 } else { 9 }, 0, 0, 0), "Hello."))).await;
    b.wrote(days(date(2026, 1, 1), 300).map(|day| (day.at(7, 0, 0, 0), "Hello."))).await;
    // Nobody can say anything of a day without one.
    let rare = b.expect(form(&["mon"], hour(8), hour(9)), datetime!(2026-03-01 02:00 UTC)).await;
    b.run("UPDATE forecasts SET checked_until = '2026-08-20' WHERE id = 1").await;
    b.checks(datetime!(2026-08-28 01:00 UTC)).await;
    assert_eq!(b.state(rare).await, "checking");
    b.checks(datetime!(2026-09-01 01:00 UTC)).await;
    assert_eq!(b.state(rare).await, "dropped", "after 180 days");
    let slightly: Vec<Checked> = (0..80).map(|day| check(day % 9 < 5, 300, 600)).collect();
    assert!(!outlook(&slightly[..40], false).unwrap().is_dropped);
    let last = outlook(&slightly, false).unwrap();
    assert!(last.is_dropped && last.certainty > 0.8, "{last:?}");
}

#[tokio::test]
async fn with_another_time_zone_the_checks_begin_anew() {
    let mut b = bench().await;
    b.wrote(
        days(date(2026, 6, 1), 120).flat_map(|day| {
            [(day.at(9, 0, 0, 0), "Hello."), (day.at(13, 0, 0, 0), "x"), (day.at(20, 0, 0, 0), "Bye.")]
        }),
    )
    .await;
    let forecast = b.expect(form(&["mon", "tue"], hour(8), hour(10)), datetime!(2026-08-01 02:00 UTC)).await;
    b.checks(datetime!(2026-09-01 01:00 UTC)).await;
    assert_eq!((b.days_of(forecast).await.len(), b.state(forecast).await.as_str()), (9, "checking"));
    b.timezone = "Asia/Tokyo";
    b.checks(datetime!(2026-09-01 02:00 UTC)).await;
    b.checks(datetime!(2026-09-09 01:00 UTC)).await;
    assert_eq!(b.days_of(forecast).await.len(), 11);
    assert_eq!(b.state(forecast).await, "checking", "two that count");
}

const HEADING: &str = "# What may come";

/// The minutes from now to now.
fn between(from: i64, to: i64) -> (Time, Time) {
    let clock = |minutes: i64| {
        let at = OffsetDateTime::now_utc() + Duration::minutes(minutes);
        clock(at.hour() as i8, at.minute() as i8, 0, 0)
    };
    (clock(from), clock(to))
}

async fn keep(f: &Fixture, form: Form, certainty: f64) -> i64 {
    let sql = "INSERT INTO forecasts (form, text, state, certainty, created_at) VALUES (?, ?, 'kept', ?, '2026-01-01T00:00:00Z')";
    let add = sqlx::query(sql).bind(json!(form).to_string()).bind(&form.text).bind(certainty);
    add.execute(&f.store.pool).await.unwrap().last_insert_rowid()
}

/// A prediction that is kept, about the hour that begins so many hours from now.
async fn kept(f: &Fixture, text: &str, hours: i64) -> i64 {
    let (from, to) = between(hours * 60, hours * 60 + 60);
    keep(f, Form { text: text.to_owned(), ..form(&ALL, from, to) }, 0.97).await
}

/// The section of the last system prompt.
fn coming(f: &Fixture) -> Option<Vec<String>> {
    let system = f.server.requests().last().unwrap()["messages"][0]["content"].as_str().unwrap().to_owned();
    let (_, rest) = system.split_once(HEADING)?;
    let (section, _) = rest.split_once("\n\nCurrent date").unwrap();
    Some(section.lines().filter(|line| line.starts_with("- ")).map(str::to_owned).collect())
}

fn dreaming(settings: &mut kuang::config::Settings) {
    settings.evolution.dreams = true;
}

#[tokio::test]
async fn a_prompt_has_the_next_three_that_are_kept_and_says_that_they_are_not_certain() {
    let mut f = engine_with(dreaming).await;
    for (text, hours) in [("It is the third.", 5), ("It is the first.", 1), ("It is the second.", 3)] {
        kept(&f, text, hours).await;
    }
    let unsure = kept(&f, "It is not known yet.", 1).await;
    sqlx::query("UPDATE forecasts SET state = 'checking' WHERE id = ?")
        .bind(unsure)
        .execute(&f.store.pool)
        .await
        .unwrap();
    f.server.reply(Reply::Text("Yes.".into()));
    let run = f.ask("Hello").await;
    let lines = coming(&f).unwrap();
    assert_eq!(lines.len(), 3, "{lines:?}");
    for (line, text) in lines.iter().zip(["It is the first.", "It is the second.", "It is the third."]) {
        let said = |day: &str| format!("- {day}: {text} (expected, not certain)");
        assert!(*line == said("Today") || *line == said("Tomorrow"), "{line}");
    }

    // The same run has the same ones, whatever is kept since, but none that was dropped.
    let sql = "SELECT forecast_id FROM expected WHERE run_id = ? ORDER BY place";
    let saved: Vec<i64> = sqlx::query_scalar(sql).bind(run.id).fetch_all(&f.store.pool).await.unwrap();
    assert_eq!(saved, [2, 3, 1]);
    let run = f.send("And now?").await;
    f.server.reply(calls(&[("task", json!({"action": "list"}))]));
    assert_eq!(f.advance(&run).await, Advance::Again);
    assert_eq!(coming(&f).unwrap().len(), 3);
    sqlx::query("UPDATE forecasts SET state = 'dropped' WHERE id = 3").execute(&f.store.pool).await.unwrap();
    kept(&f, "It is newer.", 1).await;
    f.restart(|_| {});
    f.server.reply(Reply::Text("Yes.".into()));
    f.drive(&run).await;
    let lines = coming(&f).unwrap();
    assert_eq!(lines.len(), 2, "{lines:?}");
}

/// In an owner's prompt, as the texts of its lines.
async fn told(f: &Fixture) -> Vec<String> {
    f.server.reply(Reply::Text("Yes.".into()));
    f.ask("Hello").await;
    let lines = coming(f).unwrap_or_default();
    lines.iter().map(|line| line.split(": ").nth(1).unwrap().replace(" (expected, not certain)", "")).collect()
}

#[tokio::test]
async fn of_those_that_expect_the_same_the_most_certain_one_is_told() {
    let f = engine_with(dreaming).await;
    let of = |text: &str, from: i64, to: i64| {
        let (from, to) = between(from, to);
        Form { text: text.to_owned(), ..form(&ALL, from, to) }
    };
    let topic = |text: &str, word: &str, from: i64, to: i64| {
        let (from, to) = between(from, to);
        Form { text: text.to_owned(), ..about(&[word], &ALL, from, to) }
    };
    keep(&f, of("less certain", 60, 180), 0.96).await;
    keep(&f, of("certain", 120, 240), 0.99).await;
    keep(&f, of("later", 241, 301), 0.97).await;
    assert_eq!(told(&f).await, ["certain", "later"]);
    // Another event, and the same one in another form of the word.
    keep(&f, topic("invoice", "invoice", 60, 180), 0.98).await;
    keep(&f, topic("invoices", "invoices", 60, 240), 0.96).await;
    assert_eq!(told(&f).await, ["invoice", "certain", "later"]);
    keep(&f, topic("boat", "boat", 300, 360), 0.999).await;
    assert_eq!(told(&f).await, ["invoice", "certain", "boat"]);
    // Nothing is known of it by the clock of today.
    sqlx::query("UPDATE forecasts SET certainty = NULL WHERE text = 'boat'").execute(&f.store.pool).await.unwrap();
    assert_eq!(told(&f).await, ["invoice", "certain", "later"]);
}

#[tokio::test]
async fn what_has_happened_already_is_not_to_come() {
    let f = engine_with(dreaming).await;
    let (from, to) = between(-60, 60);
    keep(&f, Form { text: "writes".into(), ..form(&ALL, from, to) }, 0.97).await;
    keep(&f, Form { text: "invoice".into(), ..about(&["invoice"], &ALL, from, to) }, 0.97).await;
    assert_eq!(told(&f).await, ["invoice"], "the message that asks is one");
}

#[tokio::test]
async fn neither_guests_nor_workers_nor_an_owner_who_wants_no_dreams_are_told() {
    for change in [
        |_: &mut kuang::config::Settings| {},
        |s: &mut kuang::config::Settings| {
            (s.evolution.enabled, s.evolution.dreams) = (false, true);
        },
    ] {
        let f = engine_with(change).await;
        kept(&f, "It is the first.", 1).await;
        f.server.reply(Reply::Text("Yes.".into()));
        f.ask("Hello").await;
        assert_eq!(coming(&f), None);
    }
    let f = engine_with(|settings| {
        dreaming(settings);
        settings.owner = "bob".into();
    })
    .await;
    kept(&f, "It is the first.", 1).await;
    f.server.reply(Reply::Text("Yes.".into()));
    f.ask("Hello").await;
    assert_eq!(coming(&f), None, "a guest");

    let f = engine_with(dreaming).await;
    kept(&f, "It is the first.", 1).await;
    let chat = f.send("Hello").await;
    let worker = NewWorker {
        parent: Parent::Call { run: chat.id, message: 1, call: "a".into() },
        objective: "Dig".into(),
        context: None,
        profile: "researcher".into(),
        seconds: 60,
        needs: Vec::new(),
        not_before: None,
        run_if_failed: false,
        outside: false,
    };
    let Spawned::New(worker) = f.store.store.spawn(worker).await.unwrap() else { panic!("spawned before") };
    assert!(f.store.store.hand_over(chat.id).await.unwrap());
    f.store.store.settle(OffsetDateTime::now_utc(), &WorkerTexts::default()).await.unwrap();
    f.server.reply(Reply::Text("Dug.".into()));
    f.drive(&f.store.store.run(worker).await.unwrap()).await;
    assert_eq!(f.server.requests().len(), 1);
    assert_eq!(coming(&f), None, "a worker");
}

/// A year of 274 messages a day, of which the last weeks are looked at.
#[tokio::test]
async fn a_hundred_thousand_messages_are_not_read() {
    let b = bench().await;
    sqlx::raw_sql(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100000)
         INSERT INTO runs (id, thread_id, kind, status, created_at)
           SELECT i, 1, 'chat', 'done', strftime('%Y-%m-%dT%H:%M:%SZ', '2020-01-01', (i * 30) || ' minutes') FROM n;
         INSERT INTO messages (thread_id, run_id, role, content, created_at)
           SELECT 1, id, 'user', 'Where is invoice number ' || id || ' of the boat?', created_at FROM runs",
    )
    .execute(&b.t.pool)
    .await
    .unwrap();
    let now = datetime!(2025-09-01 02:00 UTC);
    b.expect(about(&["boat"], &ALL, hour(8), hour(10)), now).await;
    let started = std::time::Instant::now();
    assert!(b.material(60, date(2025, 9, 1)).await.is_ok());
    b.checks(now + Duration::DAY * 2).await;
    assert_eq!(b.days_of(1).await.len(), 1);
    assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());

    let queries = [
        ("what the owner wrote", "FROM messages m INDEXED BY messages_said", "messages_said"),
        ("the tasks by hand", "INDEXED BY tasks_by_hand", "tasks_by_hand"),
        ("what is expected", "checked_until, certainty\n               FROM forecasts", "forecasts_open"),
        (
            "what is known",
            "FROM forecasts INDEXED BY forecasts_dropped\n               WHERE dropped_at IS NOT NULL AND julianday(dropped_at) >= julianday(?) ORDER",
            "forecasts_dropped",
        ),
        ("what was undone", "x.kind = 'forecast'", "changed_item"),
        ("the days", "FROM forecast_days WHERE forecast_id = ? AND day > ?", "PRIMARY KEY"),
        ("what a run expects", "FROM expected e JOIN", "PRIMARY KEY"),
        ("what was named", "FROM expected e INDEXED BY expected_forecast", "expected_forecast"),
    ];
    // It has only those that are still checked.
    support::assert_plans(&queries, &["SCAN forecasts USING INDEX forecasts_open"]).await;
}
