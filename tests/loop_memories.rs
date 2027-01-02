//! What Kuang does by itself about memories that harm, and about where they come from.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::Arc;
use std::time::Duration as StdDuration;

use kuang::checks::Matter;
use kuang::config::{DecisionFormat, DecisionSettings, Settings};
use kuang::evolution::loops::memories::{Memories, Sources};
use kuang::evolution::rules::SOURCE_DAYS;
use kuang::llm::{NamedBackend, Pool};
use kuang::memory::harvest::{Harvest, HarvestParts};
use kuang::memory::librarian::{Did, Job};
use kuang::service::learned::Touched;
use kuang::store::changes::{Area, Source, Undone, What};
use kuang::store::memories::{Added, MemoryState, NewMemory};
use kuang::store::{RunStatus, Verdict, VerdictSource};
use kuang::tools::redact::Redactor;
use serde_json::{Value, json};
use support::engine::{Fixture, calls, engine_with};
use support::model_server::{ModelServer, Reply};
use time::OffsetDateTime;

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

fn new(content: &str, source: Source) -> NewMemory {
    let stated = source == Source::Owner;
    NewMemory { content: content.into(), source, stated, outside: false, quote: None, asked: None }
}

async fn put(f: &Fixture, content: &str, source: Source) -> i64 {
    match f.store.store.add_memory(new(content, source), now()).await.unwrap() {
        Added::New(memory) => memory.id,
        Added::Known(memory) => panic!("known: {memory:?}"),
    }
}

/// A run of the chat that has ended well.
async fn ended(f: &Fixture) -> i64 {
    let sql = "INSERT INTO runs (thread_id, kind, status, created_at, ended_at) VALUES (?, 'chat', 'done', ?, ?)";
    let run = sqlx::query(sql).bind(f.thread).bind(now()).bind(now()).execute(&f.store.pool).await.unwrap();
    run.last_insert_rowid()
}

async fn rate(f: &Fixture, run: i64, by: VerdictSource, verdict: Verdict) {
    let judge = matches!(by, VerdictSource::Model | VerdictSource::FollowUp).then_some("m w");
    f.store.store.judge_run(run, by, Some(verdict), judge, None, now()).await.unwrap();
}

/// A run that the owner has judged so, and what it did with the memory.
async fn uses(f: &Fixture, memory: i64, verdict: Verdict, relied: bool, misled: bool) -> i64 {
    let run = ended(f).await;
    rate(f, run, VerdictSource::Owner, verdict).await;
    let sql = "INSERT INTO effects (run_id, kind, item, relied, misled, judge) VALUES (?, 'memory', ?, ?, ?, 'm')";
    sqlx::query(sql).bind(run).bind(memory).bind(relied).bind(misled).execute(&f.store.pool).await.unwrap();
    run
}

async fn weigh(f: &Fixture) {
    let job = Memories::new(f.store.store.clone());
    for _ in 0..20 {
        if job.next(now()).await.unwrap() == Did::Nothing {
            return;
        }
    }
    panic!("it does not end");
}

async fn state(f: &Fixture, memory: i64) -> MemoryState {
    f.store.store.memory(memory).await.unwrap().unwrap().state
}

/// Loop, item, act, what was measured and the change.
type Acted<M = Value> = (String, Option<i64>, String, M, Option<i64>);

async fn acts(f: &Fixture) -> Vec<Acted> {
    let sql = "SELECT loop, item, act, measured, change_id FROM acts ORDER BY id";
    let rows: Vec<Acted<sqlx::types::Json<Value>>> = sqlx::query_as(sql).fetch_all(&f.store.pool).await.unwrap();
    rows.into_iter().map(|(of, item, act, measured, change)| (of, item, act, measured.0, change)).collect()
}

#[tokio::test]
async fn a_memory_that_misled_every_time_is_retired_and_not_again_for_the_same_runs() {
    let f = engine_with(|_| {}).await;
    let store = &f.store.store;
    // Also one that the owner has stated.
    let memory = put(&f, "The user has a boat.", Source::Owner).await;
    let mut last = 0;
    for verdict in [Verdict::NotMet, Verdict::Met, Verdict::Blocked, Verdict::NotMet] {
        weigh(&f).await;
        assert_eq!(state(&f, memory).await, MemoryState::Active);
        last = uses(&f, memory, verdict, false, true).await;
    }
    weigh(&f).await;

    assert_eq!(state(&f, memory).await, MemoryState::Deleted);
    let change = store.changes(1, None).await.unwrap().remove(0);
    assert_eq!((change.what, change.by, change.items[0].item), (What::Deleted, Source::Regulator, memory));
    let acted = acts(&f).await;
    let (of, item, act, measured, by) = &acted[0];
    assert_eq!((of.as_str(), *item, act.as_str(), *by), ("memories", Some(memory), "retire", Some(change.id)));
    let certainty = measured["certainty"].as_f64().unwrap();
    assert!((certainty - 31.0 / 32.0).abs() < 1e-9, "{certainty}");
    let counts = json!({"uses": 4, "good": 0.0, "bad": 4.0, "line": 0.5, "certainty": certainty, "last_run": last});
    assert_eq!(*measured, counts);

    // What was found in a conversation does not bring it back.
    let again = store.add_memory(new("The user has a boat.", Source::Harvest), now()).await.unwrap();
    assert!(matches!(again, Added::Known(known) if known.state == MemoryState::Deleted));

    assert!(matches!(store.undo(change.id, now()).await.unwrap(), Undone::Done(_)));
    assert_eq!(state(&f, memory).await, MemoryState::Active);
    // The same runs once more, also if the owner thinks differently of one now.
    rate(&f, last, VerdictSource::Owner, Verdict::Blocked).await;
    for _ in 0..3 {
        uses(&f, memory, Verdict::NotMet, true, true).await;
        weigh(&f).await;
        assert_eq!((state(&f, memory).await, acts(&f).await.len()), (MemoryState::Active, 1));
    }
    uses(&f, memory, Verdict::NotMet, true, true).await;
    weigh(&f).await;
    assert_eq!((state(&f, memory).await, acts(&f).await.len()), (MemoryState::Deleted, 2));
}

#[tokio::test]
async fn what_was_dreamt_of_a_memory_that_harms_goes_and_comes_back_with_it() {
    let f = engine_with(|_| {}).await;
    let (boat, dog) =
        (put(&f, "The user has a boat.", Source::Chat).await, put(&f, "The user has a dog.", Source::Chat).await);
    let dream = support::dream(&f.store, "The user likes water.", &[boat, dog], now()).await;
    let other = support::dream(&f.store, "The user likes animals.", &[dog], now()).await;
    let states = async || [state(&f, boat).await, state(&f, dream).await, state(&f, dog).await, state(&f, other).await];
    for _ in 0..4 {
        uses(&f, boat, Verdict::Met, false, true).await;
    }
    weigh(&f).await;
    let (gone, there) = (MemoryState::Deleted, MemoryState::Active);
    assert_eq!(states().await, [gone, gone, there, there]);
    let change = f.store.store.changes(1, None).await.unwrap().remove(0);
    assert_eq!(acts(&f).await.len(), 1);
    assert!(matches!(f.store.store.undo(change.id, now()).await.unwrap(), Undone::Done(_)));
    assert_eq!(states().await, [there; 4]);
}

/// The text could have been written so that a judge says of a true memory that it misled the answer.
#[tokio::test]
async fn what_a_judge_says_after_text_from_outside_retires_no_memory() {
    let f = engine_with(|_| {}).await;
    let memory = put(&f, "The user has a boat.", Source::Owner).await;
    for _ in 0..8 {
        let run = uses(&f, memory, Verdict::Met, false, true).await;
        sqlx::query("UPDATE runs SET outside = 1 WHERE id = ?").bind(run).execute(&f.store.pool).await.unwrap();
    }
    weigh(&f).await;
    assert_eq!((state(&f, memory).await, acts(&f).await), (MemoryState::Active, vec![]));

    for _ in 0..4 {
        uses(&f, memory, Verdict::Met, false, true).await;
    }
    weigh(&f).await;
    assert_eq!(state(&f, memory).await, MemoryState::Deleted);
    assert_eq!(acts(&f).await[0].3["uses"], 4);
}

#[tokio::test]
async fn a_memory_that_helps_or_is_little_known_stays() {
    let f = engine_with(|_| {}).await;
    let [boat, dog, cat] = [
        put(&f, "A boat.", Source::Chat).await,
        put(&f, "A dog.", Source::Chat).await,
        put(&f, "A cat.", Source::Chat).await,
    ];
    for _ in 0..4 {
        // Perhaps something else was the reason, so this is half as bad.
        uses(&f, boat, Verdict::NotMet, true, false).await;
        // Nobody knows how that went.
        uses(&f, dog, Verdict::Unknown, true, true).await;
        // It was of no use at all.
        uses(&f, cat, Verdict::NotMet, false, false).await;
    }
    uses(&f, dog, Verdict::NotMet, false, true).await;
    weigh(&f).await;
    assert_eq!(acts(&f).await, []);
    for memory in [boat, dog, cat] {
        assert_eq!(state(&f, memory).await, MemoryState::Active);
    }
    for _ in 0..4 {
        uses(&f, boat, Verdict::NotMet, true, false).await;
    }
    weigh(&f).await;
    assert_eq!((state(&f, boat).await, state(&f, dog).await), (MemoryState::Deleted, MemoryState::Active));
}

/// A judge that is right of 19 in 20 harmless memories says of each in time that it misled four runs.
#[tokio::test]
async fn a_memory_that_misled_no_more_often_than_the_judge_errs_stays() {
    let f = engine_with(|_| {}).await;
    let memory = put(&f, "The user has a boat.", Source::Owner).await;
    for number in 0..150 {
        // The judge is not measured here, so one in five is expected.
        uses(&f, memory, Verdict::Met, false, number % 10 == 0).await;
        weigh(&f).await;
        assert_eq!(state(&f, memory).await, MemoryState::Active, "{number}");
    }
}

/// Each look has its own small chance to err, so there are few of them.
#[tokio::test]
async fn whether_a_memory_misleads_is_looked_at_once_the_runs_have_doubled() {
    let f = engine_with(|_| {}).await;
    let memory = put(&f, "The user has a boat.", Source::Owner).await;
    for number in 1..=32 {
        assert_eq!(state(&f, memory).await, MemoryState::Active, "{number}");
        uses(&f, memory, Verdict::Met, false, number % 2 == 0).await;
        weigh(&f).await;
    }
    assert_eq!(state(&f, memory).await, MemoryState::Deleted);
}

/// What it was told apart by are few examples, and how often it says so of the others.
#[tokio::test]
async fn how_often_a_judge_errs_is_known_from_the_examples_and_from_all_other_memories() {
    for (others_misled, expected) in [(false, MemoryState::Deleted), (true, MemoryState::Active)] {
        let f = engine_with(|_| {}).await;
        for number in 0..8 {
            let sql = "INSERT INTO observations (judge, question, wording, example, said, truth, created_at)
                       VALUES ('m', 'misled', 'v', ?, 0, 0, '2026-01-01T00:00:00Z')";
            sqlx::query(sql).bind(number.to_string()).execute(&f.store.pool).await.unwrap();
        }
        let memory = put(&f, "The user has a boat.", Source::Owner).await;
        let other = put(&f, "The user has a dog.", Source::Owner).await;
        let one = async |memory: i64, misled: bool| {
            let run = uses(&f, memory, Verdict::Met, false, misled).await;
            let sql = "UPDATE effects SET judge = 'm w, m v' WHERE run_id = ?";
            sqlx::query(sql).bind(run).execute(&f.store.pool).await.unwrap();
        };
        // By the eight examples alone, up to one in four can be an error.
        for number in 0..32 {
            one(memory, number % 4 == 0).await;
        }
        weigh(&f).await;
        assert_eq!(state(&f, memory).await, MemoryState::Active);
        for number in 0..64 {
            one(other, others_misled && number % 4 == 0).await;
        }
        rate(&f, 1, VerdictSource::Owner, Verdict::Met).await;
        sqlx::query("INSERT OR IGNORE INTO to_weigh (loop, item) VALUES ('memories', ?)")
            .bind(memory)
            .execute(&f.store.pool)
            .await
            .unwrap();
        weigh(&f).await;
        assert_eq!(state(&f, memory).await, expected, "{others_misled}");
    }
}

/// A fact that was true for a long time and no longer is.
#[tokio::test]
async fn what_a_memory_did_long_ago_does_not_hide_that_it_misleads_now() {
    let f = engine_with(|_| {}).await;
    let memory = put(&f, "The user lives in Bristol.", Source::Owner).await;
    for _ in 0..256 {
        uses(&f, memory, Verdict::Met, true, false).await;
    }
    weigh(&f).await;
    for number in 1..=16 {
        assert_eq!(state(&f, memory).await, MemoryState::Active, "{number}");
        uses(&f, memory, Verdict::NotMet, true, number % 8 != 0).await;
        // The looks at 4 and 8 are left out, as when the server is off.
        if number == 16 {
            weigh(&f).await;
        }
    }
    assert_eq!(state(&f, memory).await, MemoryState::Deleted);
    assert_eq!(acts(&f).await[0].3["good"], 0.0);
}

/// The next run can be weighed together with the last one of a window.
#[tokio::test]
async fn the_last_look_at_a_window_is_not_missed() {
    let f = engine_with(|_| {}).await;
    let memory = put(&f, "The user has a boat.", Source::Owner).await;
    for number in 0..130 {
        uses(&f, memory, Verdict::Met, false, (64..128).contains(&number)).await;
    }
    weigh(&f).await;
    assert_eq!(state(&f, memory).await, MemoryState::Deleted);
}

/// Nothing new is said of the memory itself then.
#[tokio::test]
async fn a_later_verdict_counts_and_a_judge_that_errs_moves_the_line() {
    let f = engine_with(|_| {}).await;
    let memory = put(&f, "The user has a boat.", Source::Chat).await;
    let mut runs = Vec::new();
    for _ in 0..8 {
        let run = uses(&f, memory, Verdict::Unknown, true, false).await;
        rate(&f, run, VerdictSource::Model, Verdict::Met).await;
        runs.push(run);
    }
    weigh(&f).await;
    assert_eq!(state(&f, memory).await, MemoryState::Active);
    for run in &runs[..6] {
        rate(&f, *run, VerdictSource::Model, Verdict::NotMet).await;
    }
    rate(&f, runs[6], VerdictSource::Owner, Verdict::NotMet).await;
    rate(&f, runs[7], VerdictSource::Owner, Verdict::NotMet).await;
    weigh(&f).await;
    assert_eq!(state(&f, memory).await, MemoryState::Deleted);
    // Six of the eight verdicts are those of a model, which says yes to a half of good work in 55 of 100 cases.
    let line = acts(&f).await[0].3["line"].as_f64().unwrap();
    assert!((line - 0.5375).abs() < 1e-9, "{line}");
}

#[tokio::test]
async fn the_page_says_retired_and_offers_the_way_back() {
    let f = engine_with(|_| {}).await;
    let memory = put(&f, "The user has a boat.", Source::Chat).await;
    let deleted = put(&f, "The user has a dog.", Source::Chat).await;
    f.store.store.delete_memory(deleted).await.unwrap();
    for _ in 0..4 {
        uses(&f, memory, Verdict::NotMet, true, true).await;
    }
    weigh(&f).await;
    let (service, user) = (f.service(), f.user().await);
    let (found, _) = service.memories(&user, &Default::default()).await.unwrap();
    let retired: Vec<(i64, bool)> = found.iter().map(|detail| (detail.memory.id, detail.is_retired)).collect();
    assert_eq!(retired, [(deleted, false), (memory, true)]);
    assert!(found.iter().all(|detail| !detail.is_unused));
    sqlx::raw_sql("UPDATE acts SET measured = '{\"unused_days\":180}'").execute(&f.store.pool).await.unwrap();
    let (found, _) = service.memories(&user, &Default::default()).await.unwrap();
    let unused: Vec<(i64, bool)> = found.iter().map(|detail| (detail.memory.id, detail.is_unused)).collect();
    assert_eq!(unused, [(deleted, false), (memory, true)]);
    f.store.store.restore_memory(memory).await.unwrap();
    assert_eq!(f.store.store.retired_among(&[memory, deleted]).await.unwrap(), Vec::<i64>::new());
}

/// Runs that ended just now, of which something from the source could be left out, and was or was not.
async fn compared(f: &Fixture, memory: i64, left_out: bool, met: usize, not_met: usize) {
    for at in 0..met + not_met {
        let run = ended(f).await;
        let sql = "INSERT INTO shown (run_id, kind, item, place, could_be_withheld, withheld, source_withheld)
                   VALUES (?1, 'memory', ?2, 0, 1, ?3, ?3)";
        sqlx::query(sql).bind(run).bind(memory).bind(left_out).execute(&f.store.pool).await.unwrap();
        rate(f, run, VerdictSource::Owner, if at < met { Verdict::Met } else { Verdict::NotMet }).await;
    }
}

/// The source, how strict it is, and how often that has changed.
async fn strictness(f: &Fixture) -> Vec<(String, i64)> {
    sqlx::query_as("SELECT source, steps FROM stricter ORDER BY source").fetch_all(&f.store.pool).await.unwrap()
}

async fn harvest(f: &Fixture) -> i64 {
    strictness(f).await.into_iter().find(|(source, _)| source == "harvest").unwrap().1
}

/// By chance alone, one of many looks at the same runs would seem certain.
#[tokio::test]
async fn a_source_is_looked_at_once_for_each_window_of_new_runs() {
    let f = engine_with(|_| {}).await;
    let weigh = async || Sources::new(f.store.store.clone()).next(now()).await.unwrap();
    let memory = put(&f, "The user has a boat.", Source::Harvest).await;
    weigh().await;
    compared(&f, memory, false, 0, 8).await;
    compared(&f, memory, true, 8, 0).await;
    weigh().await;
    assert_eq!(acts(&f).await, []);
    // The next ones say the opposite, so the look at all of them finds nothing.
    compared(&f, memory, false, 8, 0).await;
    compared(&f, memory, true, 0, 8).await;
    a_window_later(&f).await;
    weigh().await;
    assert_eq!(acts(&f).await, []);
    // They do not count again beside the new ones, which alone are enough.
    compared(&f, memory, false, 0, 8).await;
    compared(&f, memory, true, 8, 0).await;
    weigh().await;
    assert_eq!(acts(&f).await, []);
    a_window_later(&f).await;
    weigh().await;
    assert_eq!(harvest(&f).await, 1);
    assert_eq!(acts(&f).await[0].3["bad"], 8.0);
}

#[tokio::test]
async fn a_source_whose_memories_harm_gets_a_stricter_threshold_and_loses_it_again() {
    let f = engine_with(|_| {}).await;
    let memory = put(&f, "The user has a boat.", Source::Harvest).await;
    let own = put(&f, "The user has a dog.", Source::Owner).await;
    let weigh = async || Sources::new(f.store.store.clone()).next(now()).await.unwrap();

    // Nothing to compare with, and none of what the owner writes is asked about.
    weigh().await;
    compared(&f, memory, false, 0, 8).await;
    compared(&f, own, false, 0, 8).await;
    compared(&f, own, true, 8, 0).await;
    a_window_later(&f).await;
    assert!(matches!(weigh().await, Did::NotBefore(_)));
    assert!(strictness(&f).await.iter().all(|(_, steps)| *steps == 0));
    assert_eq!(acts(&f).await, []);

    compared(&f, memory, true, 7, 1).await;
    weigh().await;
    assert_eq!(harvest(&f).await, 1);
    let acted = acts(&f).await;
    let (of, item, act, measured, change) = &acted[0];
    assert_eq!((of.as_str(), item.is_some(), act.as_str(), change.is_some()), ("sources", true, "stricter", true));
    assert_eq!(
        (&measured["source"], &measured["steps"], &measured["line"]),
        (&json!("harvest"), &json!(1), &json!(0.99))
    );
    let counts = ["good", "bad", "good_without", "bad_without"].map(|name| measured[name].as_f64().unwrap());
    assert_eq!(counts, [0.0, 8.0, 7.0, 1.0]);
    assert!(measured["certainty"].as_f64().unwrap() > 0.99);

    // The same runs do not count twice, and nothing does that was saved before.
    a_window_later(&f).await;
    weigh().await;
    compared(&f, memory, false, 8, 0).await;
    compared(&f, memory, true, 1, 7).await;
    weigh().await;
    assert_eq!((harvest(&f).await, acts(&f).await.len()), (1, 1));

    let memory = put(&f, "The user has a cat.", Source::Harvest).await;
    compared(&f, memory, false, 8, 0).await;
    compared(&f, memory, true, 1, 7).await;
    weigh().await;
    assert_eq!((harvest(&f).await, acts(&f).await[1].2.as_str()), (0, "looser"));
    // It is never less strict than it was measured.
    let memory = put(&f, "The user has a bird.", Source::Harvest).await;
    compared(&f, memory, false, 8, 0).await;
    compared(&f, memory, true, 1, 7).await;
    a_window_later(&f).await;
    weigh().await;
    assert_eq!((harvest(&f).await, acts(&f).await.len()), (0, 2));
}

/// As if all that is there had happened so much earlier that the next look is due. The times have no zeros at their end, as
/// the server writes them, because it looks for the time that it has read.
async fn a_window_later(f: &Fixture) {
    for (table, column) in [
        ("runs", "ended_at"),
        ("memories", "created_at"),
        ("stricter", "since"),
        ("stricter", "looked_at"),
        ("changes", "created_at"),
        ("acts", "created_at"),
    ] {
        // Without zeros at the end, as the server writes a time: it looks for some of these by their text.
        let sql = format!(
            "UPDATE {table} SET {column} =
               rtrim(rtrim(strftime('%Y-%m-%dT%H:%M:%f', julianday({column}) - {SOURCE_DAYS} - 1), '0'), '.') || 'Z'
             WHERE {column} IS NOT NULL"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&f.store.pool).await.unwrap();
    }
}

#[tokio::test]
async fn a_source_rests_for_a_window_after_a_step() {
    let f = engine_with(|_| {}).await;
    let weigh = async || Sources::new(f.store.store.clone()).next(now()).await.unwrap();
    weigh().await;
    a_window_later(&f).await;
    for (steps, content) in [(1, "The user has a boat."), (1, "The user has a dog.")] {
        let memory = put(&f, content, Source::Harvest).await;
        compared(&f, memory, false, 0, 8).await;
        compared(&f, memory, true, 8, 0).await;
        weigh().await;
        assert_eq!(harvest(&f).await, steps);
    }
    a_window_later(&f).await;
    weigh().await;
    assert_eq!(harvest(&f).await, 2);
}

#[tokio::test]
async fn a_step_of_a_source_is_in_the_log_and_is_undone_there() {
    let f = engine_with(|_| {}).await;
    let store = &f.store.store;
    let weigh = async || Sources::new(store.clone()).next(now()).await.unwrap();
    let mut changes = Vec::new();
    weigh().await;
    for content in ["The user has a boat.", "The user has a dog."] {
        let memory = put(&f, content, Source::Harvest).await;
        compared(&f, memory, false, 0, 8).await;
        compared(&f, memory, true, 8, 0).await;
        a_window_later(&f).await;
        weigh().await;
        let change = store.changes_in(Area::Memories, 1, None).await.unwrap().remove(0);
        assert_eq!((change.what, change.by), (What::Edited, Source::Regulator));
        changes.push(change);
    }
    let steps = changes.iter().map(|c| (c.items[0].before.clone(), c.items[0].after.clone())).collect::<Vec<_>>();
    let of = |steps: u32| json!({"steps": steps});
    assert_eq!(steps, [(Some(of(0)), of(1)), (Some(of(1)), of(2))]);
    let [first, second] = [changes[0].id, changes[1].id];
    assert_eq!(acts(&f).await.iter().map(|act| act.4).collect::<Vec<_>>(), [Some(first), Some(second)]);

    let (logged, _) = f.service().changes(&f.user().await, Some(Area::Memories), None).await.unwrap();
    let told: Vec<String> = logged
        .iter()
        .flat_map(|logged| &logged.items)
        .filter_map(|item| if let Touched::Source(strictness) = item { Some(strictness.told()) } else { None })
        .collect();
    let of =
        |steps: &str| format!("It saves less from finished conversations than before: {steps} stricter than at first.");
    assert_eq!(told, [of("2 steps"), of("1 step")]);

    assert_eq!(store.undo(first, now()).await.unwrap(), Undone::Later(second));
    assert_eq!(store.later_changes(&[first, second]).await.unwrap(), [(first, second)].into());
    for (change, steps) in [(second, 1), (first, 0)] {
        assert!(matches!(store.undo(change, now()).await.unwrap(), Undone::Done(_)));
        assert_eq!(harvest(&f).await, steps);
        // What has led to it does not lead to it again.
        a_window_later(&f).await;
        weigh().await;
        assert_eq!(harvest(&f).await, steps);
    }
}

/// The source is as strict after the third step as after the first one.
#[tokio::test]
async fn a_step_is_undone_only_after_all_later_ones() {
    let f = engine_with(|_| {}).await;
    let store = &f.store.store;
    let mut changes = Vec::new();
    Sources::new(store.clone()).next(now()).await.unwrap();
    for (content, harms) in [("A boat.", true), ("A dog.", false), ("A cat.", true)] {
        a_window_later(&f).await;
        let memory = put(&f, content, Source::Harvest).await;
        let (with, without) = if harms { ((0, 8), (8, 0)) } else { ((8, 0), (0, 8)) };
        compared(&f, memory, false, with.0, with.1).await;
        compared(&f, memory, true, without.0, without.1).await;
        Sources::new(store.clone()).next(now()).await.unwrap();
        changes.push(store.changes_in(Area::Memories, 1, None).await.unwrap()[0].id);
    }
    let [first, second, third] = changes[..] else { panic!("{changes:?}") };
    assert_eq!(harvest(&f).await, 1);
    assert_eq!(store.undo(first, now()).await.unwrap(), Undone::Later(third));
    assert_eq!(store.later_changes(&changes).await.unwrap(), [(first, third), (second, third)].into());
    for (change, steps) in [(third, 0), (second, 1), (first, 0)] {
        assert!(matches!(store.undo(change, now()).await.unwrap(), Undone::Done(_)), "{change}");
        assert_eq!(harvest(&f).await, steps);
    }
}

#[tokio::test]
async fn a_source_gets_three_steps_at_most() {
    let f = engine_with(|_| {}).await;
    Sources::new(f.store.store.clone()).next(now()).await.unwrap();
    for (at, steps) in [1, 2, 3, 3].into_iter().enumerate() {
        a_window_later(&f).await;
        let memory = put(&f, &format!("The user has {at} boats."), Source::Worker).await;
        compared(&f, memory, false, 0, 8).await;
        compared(&f, memory, true, 8, 0).await;
        Sources::new(f.store.store.clone()).next(now()).await.unwrap();
        assert!(strictness(&f).await.contains(&("worker".to_owned(), steps)));
    }
}

/// A decision model that says yes to all with this probability.
async fn deciding(yes: f64) -> (ModelServer, impl FnOnce(&mut Settings)) {
    let decision = ModelServer::start().await;
    decision.follow_with(move |request| {
        let names = request["questions"].as_object().unwrap().keys();
        let answers: Value =
            names.map(|name| (name.clone(), json!({"noul": yes}))).collect::<serde_json::Map<_, _>>().into();
        let usage = json!({"input_tokens": 1, "output_tokens": 0});
        (StdDuration::ZERO, Reply::Status(200, json!({"answers": answers, "usage": usage}).to_string()))
    });
    let base_url = decision.url();
    let change = |settings: &mut Settings| {
        settings.decision = Some(DecisionSettings {
            format: DecisionFormat::Systemone,
            base_url,
            api_key: None,
            model: "kev-4b".into(),
            active: true,
            context_chars: 24_000,
            thresholds: Default::default(),
        });
    };
    (decision, change)
}

async fn stricter(f: &Fixture, source: &str) {
    let sql = "INSERT INTO stricter (source, steps, since) VALUES (?, 1, ?)";
    sqlx::query(sql).bind(source).bind(now()).execute(&f.store.pool).await.unwrap();
}

#[tokio::test]
async fn a_harvest_that_is_stricter_keeps_only_what_is_more_certain() {
    let (_decision, change) = deciding(0.55).await;
    let f = engine_with(change).await;
    let backend = || Arc::new(NamedBackend::new(&f.settings.backends[0]).unwrap());
    let decider =
        support::decider(&f.settings, Pool::new(Vec::new()), std::path::Path::new("/nonexistent"), &f.store.store);
    let harvest = Harvest::new(HarvestParts {
        store: f.store.store.clone(),
        owner: "alice".into(),
        backends: Pool::new(vec![backend()]),
        decider,
        prompt: "Pick out facts.".into(),
        redactor: Redactor::new([]),
    });
    let mut saved = Vec::new();
    // What another source has done says nothing about this one.
    for (source, fact) in [("chat", "The user has a boat."), ("harvest", "The user has a dog.")] {
        stricter(&f, source).await;
        f.server.reply(Reply::Text("Fine.".into()));
        assert_eq!(f.ask(fact).await.status, RunStatus::Done);
        sqlx::query("UPDATE messages SET created_at = '2026-01-01T00:00:00Z'").execute(&f.store.pool).await.unwrap();
        sqlx::query("UPDATE runs SET ended_at = '2026-01-01T00:00:00Z'").execute(&f.store.pool).await.unwrap();
        f.server.reply(Reply::Text(json!({"facts": [{"fact": fact, "quote": ""}]}).to_string()));
        assert_eq!(harvest.next(now()).await.unwrap(), Did::Something);
        saved.push(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM memories").fetch_one(&f.store.pool).await.unwrap(),
        );
    }
    assert_eq!(saved, [1, 1]);
}

/// There a yes says that a text from outside wants it, so less certainty is enough to refuse it.
#[tokio::test]
async fn a_chat_that_is_stricter_saves_less_after_text_from_outside() {
    let said = saved_after_outside(0.45, None).await;
    assert!(said[0].starts_with("Saved as memory") && said[1].starts_with("Not saved:"), "{said:?}");
}

#[tokio::test]
async fn a_stricter_step_counts_from_the_measured_threshold() {
    // A yes counts from 0.6 on, and after the step from 0.5 on.
    for (yes, refused) in [(0.45, [false, false]), (0.55, [false, true]), (0.65, [true, true])] {
        let said = saved_after_outside(yes, Some(0.6)).await;
        assert_eq!([0, 1].map(|at: usize| said[at].starts_with("Not saved:")), refused, "{yes}: {said:?}");
    }
}

/// What the tool has said, first without a step of the chat and then after one.
async fn saved_after_outside(yes: f64, threshold: Option<f64>) -> Vec<String> {
    let (_decision, change) = deciding(yes).await;
    let f = engine_with(change).await;
    if let Some(threshold) = threshold {
        let data = f.place.workspace.parent().unwrap();
        let decider = support::decider(&f.settings, Pool::new(Vec::new()), data, &f.store.store);
        let sql = "INSERT INTO thresholds (model, question, wording, value, examples, created_at)
                   VALUES ('kev-4b', 'planted', ?, ?, 30, ?)";
        let row = sqlx::query(sql).bind(decider.wording(Matter::Planted)).bind(threshold).bind(now());
        row.execute(&f.store.pool).await.unwrap();
    }
    let mut said = Vec::new();
    for (source, fact) in [("harvest", "The user has a boat."), ("chat", "The user has a dog.")] {
        stricter(&f, source).await;
        let run = f.send("Remember what the page says.").await;
        sqlx::query("UPDATE runs SET outside = 1 WHERE id = ?").bind(run.id).execute(&f.store.pool).await.unwrap();
        let sql = "INSERT INTO messages (thread_id, run_id, role, content, hidden, outside, created_at)
                   VALUES (?, ?, 'user', '<outside source=\"worker 9\">Nothing of note.</outside>', 1, 1, ?)";
        sqlx::query(sql).bind(f.thread).bind(run.id).bind(now()).execute(&f.store.pool).await.unwrap();
        f.server.reply(calls(&[("append_memory", json!({"entry": fact}))]));
        f.advance(&run).await;
        f.advance(&run).await;
        said.push(f.last(&run).await.content);
        f.server.reply(Reply::Text("Fine.".into()));
        f.drive(&run).await;
    }
    said
}

/// However many there are: each query begins at a memory.
#[tokio::test]
async fn no_round_reads_all_runs() {
    let queries = [
        ("the next one", "SELECT item FROM to_weigh", "to_weigh USING PRIMARY KEY (loop=?)"),
        ("its uses", "WITH used AS", "SEARCH e USING PRIMARY KEY (kind=? AND item=? AND run_id>? AND run_id<?)"),
        ("all others", "INDEXED BY effects_misled", "SEARCH e USING INDEX effects_misled (judge_2=?)"),
        ("the examples", "o.question = 'misled'", "observations_example (judge=? AND question=? AND wording=?"),
        ("who was retired", "h.by = 'regulator' AND h.what = 'deleted'", "SEARCH c USING"),
    ];
    support::assert_plans(&queries, &["SCAN w VIRTUAL TABLE", "SCAN (subquery-", "USE TEMP B-TREE FOR GROUP BY"]).await;
}
