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

    /// As a dream does.
    async fn expect(&self, form: Form, now: OffsetDateTime) -> i64 {
        let of = DreamOf { night: &now.date().to_string(), recipe: 7, material: &[], outside: false };
        let saved = self.t.store.save_dream(of, "test", Usage::default(), &[Written::Forecast(form)], now).await;
        assert_eq!(saved.unwrap(), 1);
        self.numbers("SELECT MAX(id) FROM forecasts").await[0]
    }

    fn job(&self, now: OffsetDateTime) -> Forecasts {
        let (store, timezone) = (self.t.store.clone(), self.timezone.to_owned());
        Forecasts::new(ForecastParts { store, owner: "alice".into(), timezone, after_start: Duration::ZERO }, now)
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
    let there = days(start, 130).filter(|day| !holiday(day));
    b.wrote(there.flat_map(|day| [(day.at(8, 30, 0, 0), "Good morning."), (day.at(15, 0, 0, 0), "And now?")])).await;
    let daily = b.expect(form(&ALL, hour(8), hour(10)), utc(made.at(2, 0, 0, 0))).await;
    b.checks(utc(date(2026, 8, 20).at(0, 0, 0, 0))).await;
    assert_eq!((b.state(daily).await.as_str(), b.days_of(daily).await.len()), ("kept", 18));
    b.checks(utc(date(2026, 9, 3).at(12, 0, 0, 0))).await;
    assert_eq!((b.state(daily).await.as_str(), b.days_of(daily).await.len()), ("kept", 19));
    // Eleven other times of two hours on each day that counts.
    let others =
        b.numbers("SELECT others FROM forecast_days WHERE day IN ('2026-08-19', '2026-09-03') ORDER BY day").await;
    assert_eq!(others, [60 * 11, 46 * 11]);
}

#[tokio::test]
async fn only_what_the_owner_writes_counts() {
    let b = bench().await;
    let guest = add_user(&b.t.pool, "guests").await;
    let (at, day) = (datetime!(2026-08-03 09:00 UTC), date(2026, 8, 3));
    // So that there is something to compare with, and the day counts.
    b.wrote(days(date(2026, 7, 1), 34).map(|day| (day.at(20, 0, 0, 0), "Evening."))).await;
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
    b.checks(datetime!(2026-08-03 23:00 UTC)).await;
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
    b.checks(datetime!(2026-08-10 23:00 UTC)).await;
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
    let evenings = || days(date(2026, 7, 1), 38).map(|day| day.at(18, 0, 0, 0));
    let late = form(&["fri"], hour(22), hour(1));
    for (at, hit) in [
        (friday.at(0, 30, 0, 0), false),
        (friday.at(21, 59, 0, 0), false),
        (friday.at(22, 0, 0, 0), true),
        (date(2026, 8, 8).at(0, 59, 0, 0), true),
        (date(2026, 8, 8).at(1, 0, 0, 0), false),
        (date(2026, 8, 8).at(23, 0, 0, 0), false),
    ] {
        let found = checked(&late, &said(evenings().chain([at])), friday, &TimeZone::UTC).unwrap();
        // The harder side: of the 7 other times of three hours on 5 Fridays, those with the evening in them.
        assert_eq!(found, check(hit, 5, 35), "{at}");
    }
    // Nothing was written on the day itself.
    let others = evenings().filter(|at| at.date() != friday).chain([date(2026, 8, 8).at(0, 30, 0, 0)]);
    assert_eq!(checked(&late, &said(others), friday, &TimeZone::UTC), None);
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
        said(days.flat_map(move |day| [day.to_datetime(at), day.at(18, 0, 0, 0)]))
    };
    let skipped = form(&["sun"], hour(2), hour(3));
    assert_eq!(checked(&skipped, &writes(spring, hour(1)), spring, &berlin()), None, "there was no such hour");
    let next = date(2027, 4, 4);
    let found = checked(&skipped, &writes(next, hour(2)), next, &berlin()).unwrap();
    // The day of the change has one such hour less to compare with: 7 Sundays before, with 23 other hours each.
    assert_eq!((found.hit, found.others), (true, 43), "the same hour on the other weekdays is harder");
    let shorter = form(&["sun"], hour(1), hour(3));
    assert!(checked(&shorter, &writes(spring, hour(1)), spring, &berlin()).unwrap().hit);
    // And a whole side has one less if it lies on other days.
    let weekdays = form(&["mon"], hour(2), hour(3));
    let monday = date(2027, 3, 29);
    assert_eq!(checked(&weekdays, &writes(monday, hour(2)), monday, &berlin()).unwrap().others, 42);
}

#[tokio::test]
async fn an_hour_that_comes_twice_counts_both_times() {
    let mut b = bench().await;
    b.timezone = BERLIN;
    b.wrote(days(date(2026, 9, 1), 55).map(|day| (day.at(16, 0, 0, 0), "Hello."))).await;
    // 02:30 for the second time.
    b.wrote([(date(2026, 10, 25).at(1, 30, 0, 0), "Still up.")]).await;
    let forecast = b.expect(form(&["sun"], hour(2), hour(3)), datetime!(2026-10-24 02:00 UTC)).await;
    b.checks(datetime!(2026-10-25 01:59 UTC)).await;
    assert!(b.days_of(forecast).await.is_empty(), "it is not over before the second 03:00");
    b.checks(datetime!(2026-10-25 02:00 UTC)).await;
    assert_eq!(b.days_of(forecast).await, [("2026-10-25".to_owned(), true)]);
}

#[tokio::test]
async fn nine_checks_decide_nothing_and_ten_do() {
    for (at, state) in [(9, "kept"), (13, "dropped")] {
        let b = bench().await;
        let all = days(date(2026, 6, 1), 90);
        b.wrote(all.flat_map(|day| [(day.at(at, 0, 0, 0), "Hello."), (day.at(20, 0, 0, 0), "Bye.")])).await;
        let forecast = b.expect(form(&ALL, hour(8), hour(10)), datetime!(2026-08-01 02:00 UTC)).await;
        b.checks(datetime!(2026-08-10 23:00 UTC)).await;
        assert_eq!((b.days_of(forecast).await.len(), b.state(forecast).await.as_str()), (9, "checking"));
        b.checks(datetime!(2026-08-11 23:00 UTC)).await;
        assert_eq!((b.days_of(forecast).await.len(), b.state(forecast).await.as_str()), (10, state));
        let what = if state == "kept" { What::Approved } else { What::Rejected };
        let (change, found, by) = b.last_change().await;
        assert_eq!((found, by), (what, Source::Regulator));
        // Undone, it begins anew with the days after that.
        let undone = b.t.store.undo(change, datetime!(2026-08-12 01:00 UTC)).await.unwrap();
        assert!(matches!(undone, Undone::Done(_)));
        assert_eq!(b.state(forecast).await, "checking");
        b.checks(datetime!(2026-08-21 23:00 UTC)).await;
        assert_eq!(b.state(forecast).await, "checking");
        b.checks(datetime!(2026-08-22 23:00 UTC)).await;
        assert_eq!(b.state(forecast).await, state);
    }
}

#[tokio::test]
async fn each_day_is_checked_once_and_in_order_also_after_the_server_was_off() {
    let mut b = bench().await;
    b.wrote(days(date(2026, 6, 1), 90).map(|day| (day.at(9, 0, 0, 0), "Hello."))).await;
    let daily = b.expect(form(&ALL, hour(8), hour(10)), datetime!(2026-08-01 02:00 UTC)).await;
    let weekends = b.expect(form(&["sat", "sun"], hour(8), hour(10)), datetime!(2026-08-01 02:00 UTC)).await;
    // It was off from the first day on. The job can be dropped after each step.
    let now = datetime!(2026-08-09 09:59 UTC);
    let mut before = 0;
    for day in 2..=8 {
        assert_eq!(b.job(now).next(now).await.unwrap(), Did::Something);
        let found = b.days_of(daily).await;
        assert_eq!((found.len(), found.last().unwrap().0.as_str()), (before + 1, format!("2026-08-0{day}").as_str()));
        before = found.len();
        b.t.reopen().await;
    }
    assert_ne!(b.job(now).next(now).await.unwrap(), Did::Something);
    let found: Vec<String> = b.days_of(weekends).await.into_iter().map(|(day, _)| day).collect();
    assert_eq!(found, ["2026-08-02", "2026-08-08"]);

    // The messengers are given time to bring what came meanwhile.
    let (store, timezone) = (b.t.store.clone(), "UTC".to_owned());
    let (now, after_start) = (now + Duration::DAY, Duration::minutes(5));
    let job = Forecasts::new(ForecastParts { store, owner: "alice".into(), timezone, after_start }, now);
    assert_eq!(job.next(now).await.unwrap(), Did::NotBefore(now + after_start));
    assert_eq!(job.next(now + after_start).await.unwrap(), Did::Something);
}

#[tokio::test]
async fn one_that_is_no_longer_true_is_dropped() {
    let b = bench().await;
    let changes = date(2026, 9, 20);
    b.wrote(days(date(2026, 6, 1), 200).map(|day| (day.at(if day < changes { 9 } else { 11 }, 0, 0, 0), "Hello.")))
        .await;
    b.wrote(days(date(2026, 6, 1), 200).map(|day| (day.at(20, 0, 0, 0), "Bye."))).await;
    let forecast = b.expect(form(&ALL, hour(8), hour(10)), datetime!(2026-08-01 02:00 UTC)).await;
    b.checks(utc(changes.at(0, 0, 0, 0))).await;
    assert_eq!(b.state(forecast).await, "kept");
    b.checks(datetime!(2026-12-01 00:00 UTC)).await;
    assert_eq!(b.state(forecast).await, "dropped");
    let last = b.days_of(forecast).await.pop().unwrap().0.parse::<Date>().unwrap();
    let took = last.since(changes).unwrap().get_days();
    assert!((20..=40).contains(&took), "{took} days");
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

/// What becomes of predictions with this share of hits in the course of a year, and when.
struct Year {
    /// After how many days each was kept, if it was.
    kept: Vec<Option<u32>>,
    /// How many of those were dropped later.
    lost: usize,
}

impl Year {
    fn share_kept(&self) -> f64 {
        self.kept.iter().flatten().count() as f64 / self.kept.len() as f64
    }

    /// After how many days half of those that were kept were.
    fn median(&self) -> u32 {
        let mut days: Vec<u32> = self.kept.iter().copied().flatten().collect();
        days.sort_unstable();
        days[days.len() / 2]
    }
}

/// `hits` of 100 periods come true, and something happens in `base` of 100 others, of which each day has so many. It is about
/// every day, or about one in the week.
fn year(hits: u32, base: u32, others: u32, every: u32) -> Year {
    const PREDICTIONS: u32 = 1_500;
    let mut random = Random::seeded(&format!("{hits} {base} {others} {every}"));
    let mut happens = |share: u32| random.share() * 100.0 < f64::from(share);
    let mut year = Year { kept: Vec::new(), lost: 0 };
    for _ in 0..PREDICTIONS {
        let counts: Vec<u32> =
            (0..FORECAST_DAYS + 365).map(|_| (0..others).filter(|_| happens(base)).count() as u32).collect();
        let mut before: u32 = counts[..FORECAST_DAYS as usize].iter().sum();
        let (mut checks, mut kept, mut is_lost) = (Vec::new(), None, false);
        for day in 0..365 {
            if day % every == 0 && !is_lost {
                checks.push(check(happens(hits), before, FORECAST_DAYS * others));
                if let Some(outlook) = outlook(&checks, kept.is_some()) {
                    is_lost = outlook.is_dropped;
                    kept = kept.or(outlook.is_kept.then_some(day));
                }
            }
            before = before + counts[(day + FORECAST_DAYS) as usize] - counts[day as usize];
        }
        year.lost += usize::from(is_lost && kept.is_some());
        year.kept.push(kept);
    }
    year
}

/// It is looked at again and again, so the 95% of one look do not say how often chance alone gets there.
#[test]
fn few_without_any_worth_are_ever_kept_and_a_true_one_soon_is() {
    for every in [1, 7] {
        for others in [1, 11] {
            for share in [5, 10, 30, 50, 70, 90] {
                let kept = year(share, share, others, every).share_kept();
                println!("worth nothing, {share}%, every {every} days, {others} others: {:.1}% kept", kept * 100.0);
                assert!(kept <= 0.11, "{share}, {others}, {every}: {kept}");
            }
        }
        for (hits, base, least, most_lost) in [(90, 20, 0.99, 0.01), (80, 30, 0.97, 0.02), (70, 40, 0.8, 0.2)] {
            let year = year(hits, base, 11, every);
            let (kept, lost) = (year.share_kept(), year.lost as f64 / year.kept.len() as f64);
            println!(
                "{hits}% beside {base}%, every {every} days: {:.1}% kept, half of these after {} days, {:.1}% lost later",
                kept * 100.0,
                year.median(),
                lost * 100.0
            );
            assert!(kept >= least && lost <= most_lost, "{hits}, {base}, {every}: {kept}, {lost}");
            assert!(year.median() <= 9 * every, "{}", year.median());
        }
    }
}

fn recipe(days_back: u32) -> Recipe {
    let settings = RecipeSettings { seeds: 8, low: 0.3, high: 0.6, most: 3, days_back };
    Recipe { id: 7, phase: PhaseName::Prediction, settings, prompt: String::new(), parent: None, why: String::new() }
}

impl Bench {
    fn phase(&self) -> Prediction {
        Prediction { store: self.t.store.clone(), owner: "alice".into(), timezone: self.timezone.to_owned() }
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
        "- \"invoices\": 5; fri 15:00 5\n",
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

fn answer(predictions: &[Value]) -> Value {
    json!({"predictions": predictions})
}

fn invoices() -> Value {
    json!({"what": "topic", "words": ["Invoice"], "weekdays": ["fri"], "from": "12:00", "to": "14:00",
           "text": "The user works on invoices on Friday afternoons."})
}

#[tokio::test]
async fn only_what_code_can_check_and_what_has_happened_is_expected() {
    let b = with_invoices().await;
    let material = b.material(30, date(2026, 8, 1)).await.unwrap();
    let read = |given: Value| b.phase().read(&answer(&[given]), &material);
    let fine = about(&["invoice"], &["fri"], hour(12), hour(14));
    let text = "The user works on invoices on Friday afternoons.".to_owned();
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
        ("a long text", vec![("text", json!("The user works. ".repeat(13)))]),
        ("no text", vec![("text", json!(null))]),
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
    let mut other = invoices();
    other["text"] = json!("On Fridays the user is busy with an invoice.");
    // The example of the prompt is one too, if it has happened.
    let mut example = invoices();
    (example["to"], example["text"]) = (json!("15:00"), json!("The user works on invoices on Friday afternoons."));
    let all = answer(&[other.clone(), invoices(), example]).to_string();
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

const HEADING: &str = "# What may come";

/// A prediction that is kept, about the two hours that begin so many hours from now.
async fn kept(f: &Fixture, text: &str, hours: i64) -> i64 {
    let (from, to) =
        (OffsetDateTime::now_utc() + Duration::hours(hours), OffsetDateTime::now_utc() + Duration::hours(hours + 2));
    let clock = |at: OffsetDateTime| clock(at.hour() as i8, at.minute() as i8, 0, 0);
    let form = json!(Form { text: text.to_owned(), ..form(&ALL, clock(from), clock(to)) }).to_string();
    let sql = "INSERT INTO forecasts (form, text, state, created_at) VALUES (?, ?, 'kept', '2026-01-01T00:00:00Z')";
    sqlx::query(sql).bind(form).bind(text).execute(&f.store.pool).await.unwrap().last_insert_rowid()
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
    for (text, hours) in
        [("It is the third.", 5), ("It is the first.", 1), ("It is the fourth.", 7), ("It is the second.", 3)]
    {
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
        assert!(line.ends_with(&format!(": {text} (expected, not certain)")), "{line}");
        assert!(line.starts_with("- Today from ") || line.starts_with("- Tomorrow from "), "{line}");
    }

    // The same run has the same ones, whatever is kept since, but none that was dropped.
    let sql = "SELECT forecast_id FROM expected WHERE run_id = ? ORDER BY place";
    let saved: Vec<i64> = sqlx::query_scalar(sql).bind(run.id).fetch_all(&f.store.pool).await.unwrap();
    assert_eq!(saved, [2, 4, 1]);
    let run = f.send("And now?").await;
    f.server.reply(calls(&[("task", json!({"action": "list"}))]));
    assert_eq!(f.advance(&run).await, Advance::Again);
    assert_eq!(coming(&f).unwrap().len(), 3);
    sqlx::query("UPDATE forecasts SET state = 'dropped' WHERE id = 4").execute(&f.store.pool).await.unwrap();
    kept(&f, "It is newer.", 1).await;
    f.restart(|_| {});
    f.server.reply(Reply::Text("Yes.".into()));
    f.drive(&run).await;
    let lines = coming(&f).unwrap();
    assert_eq!(lines.len(), 2, "{lines:?}");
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
        ("what is expected", "checked_until\n               FROM forecasts", "forecasts_open"),
        ("what is known", "INDEXED BY forecasts_dropped", "forecasts_dropped"),
        ("what was undone", "x.kind = 'forecast'", "changed_item"),
        ("the days", "FROM forecast_days", "PRIMARY KEY"),
        ("what a run expects", "FROM expected e", "PRIMARY KEY"),
    ];
    // It has only those that are still checked.
    support::assert_plans(&queries, &["SCAN forecasts USING INDEX forecasts_open"]).await;
}
