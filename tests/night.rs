//! What Kuang deletes at night, when, and what keeps it.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::fs::File;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use axum::http::StatusCode;
use kuang::evolution::night::{Housekeeping, HousekeepingParts, NightReport, Nights, Window};
use kuang::files::Files;
use kuang::memory::librarian::{Did, Job};
use kuang::service::learned::Touched;
use kuang::store::changes::{Source, Undone};
use kuang::store::index::Indexed;
use kuang::store::memories::{Added, MemoryState, NewMemory};
use kuang::store::{NewTask, Origin, TaskMode, TaskStatus};
use oc_kit::config::OcConfig;
use oc_kit::identity::users;
use serde_json::json;
use support::api::{call, json, refusal, token};
use support::engine::{Fixture, engine, until};
use support::model_server::{ModelServer, Reply};
use support::pages::{garden, has};
use support::{App, app, app_with};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const MINUTE: Duration = Duration::MINUTE;

fn job_with(f: &Fixture, window: &str, timezone: &str) -> Housekeeping {
    Housekeeping::new(HousekeepingParts {
        store: f.store.store.clone(),
        files: files(f),
        workspace: f.place.workspace.clone(),
        window: serde_json::from_value::<Window>(window.into()).unwrap(),
        timezone: timezone.into(),
        asks: true,
        asks_causes: true,
        nights: Nights::default(),
        retires: true,
        pairs: None,
        dreams: None,
    })
}

fn files(f: &Fixture) -> Files {
    Files::new(f.place.workspace.parent().unwrap())
}

/// Does all that is due at this time, whether it is night or not.
async fn clean(f: &Fixture, now: OffsetDateTime) {
    night_before(&f.store.pool, now).await;
    let job = job_with(f, "01:00-06:00", "UTC");
    for _ in 0..1000 {
        if job.next(now).await.unwrap() != Did::Something {
            return;
        }
    }
    panic!("it never ends");
}

/// As if only the night before had been done, so that this one is neither the first nor after a gap.
async fn night_before(pool: &sqlx::SqlitePool, now: OffsetDateTime) {
    sqlx::query("DELETE FROM nights").execute(pool).await.unwrap();
    let sql = "INSERT INTO nights (day, job, ended_at) VALUES ('before', 'pairs', ?)";
    sqlx::query(sql).bind(now - Duration::days(1)).execute(pool).await.unwrap();
}

async fn run(f: &Fixture, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned())).execute(&f.store.pool).await.unwrap();
}

async fn count(f: &Fixture, sql: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {sql}")))
        .fetch_one(&f.store.pool)
        .await
        .unwrap()
}

async fn last_change(f: &Fixture) -> i64 {
    f.store.store.changes(1, None).await.unwrap()[0].id
}

async fn insert(f: &Fixture, sql: &str, times: &[OffsetDateTime]) -> i64 {
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()));
    for time in times {
        query = query.bind(*time);
    }
    query.execute(&f.store.pool).await.unwrap().last_insert_rowid()
}

/// A run of the chat that ended then, with a question, an answer, a call, and a check of the answer.
async fn chat(f: &Fixture, ended: OffsetDateTime) -> i64 {
    let thread = f.thread;
    let sql = format!(
        "INSERT INTO runs (thread_id, kind, status, verdict, verdict_source, rounds, created_at, ended_at)
         VALUES ({thread}, 'chat', 'done', 'met', 'owner', 1, ?1, ?1)"
    );
    let run = insert(f, &sql, &[ended]).await;
    fill(f, thread, run, ended).await;
    run
}

async fn fill(f: &Fixture, thread: i64, of: i64, at: OffsetDateTime) {
    let user = f.store.user;
    for (role, text) in [("user", "what is it"), ("assistant", "it is this")] {
        let sql = format!(
            "INSERT INTO messages (thread_id, run_id, role, content, created_at)
             VALUES ({thread}, {of}, '{role}', '{text}', ?)"
        );
        insert(f, &sql, &[at]).await;
    }
    for (seq, kind) in [(1, "tool"), (2, "check")] {
        let sql = format!(
            "INSERT INTO steps (run_id, seq, kind, status, name, input, output, started_at, ended_at)
             VALUES ({of}, {seq}, '{kind}', 'done', 'x', '{{\"secret\":1}}', 'secret', ?1, ?1)"
        );
        insert(f, &sql, &[at]).await;
    }
    run(f, "INSERT INTO evidence (step_id, text) SELECT MAX(id), 'secret' FROM steps").await;
    let sql = format!(
        "INSERT INTO checks (user_id, run_id, step_id, message_id, question, wording, evidence_id, outside, answer, judge,
                             created_at)
         SELECT {user}, {of}, (SELECT MAX(id) FROM steps), (SELECT MAX(id) FROM messages), 'promised', 'w', MAX(id), 0,
                'no', 'language', ? FROM evidence"
    );
    insert(f, &sql, &[at]).await;
}

/// A worker that ended then, in a workflow that ended then too.
async fn worker(f: &Fixture, ended: OffsetDateTime) -> i64 {
    let user = f.store.user;
    let sql = format!(
        "INSERT INTO threads (user_id, name, origin, created_at, updated_at) VALUES ({user}, 'w', 'worker', ?1, ?1)"
    );
    let hidden = insert(f, &sql, &[ended]).await;
    let sql = format!(
        "INSERT INTO runs (thread_id, kind, status, verdict, verdict_source, hops, created_at, ended_at)
         VALUES ({hidden}, 'worker', 'done', 'met', 'model', 1, ?1, ?1)"
    );
    let of = insert(f, &sql, &[ended]).await;
    let sql = format!(
        "INSERT INTO workflows (thread_id, status, created_at, ended_at) VALUES ({}, 'ended', ?1, ?1)",
        f.thread
    );
    let workflow = insert(f, &sql, &[ended]).await;
    let sql = format!(
        "INSERT INTO workers (run_id, workflow_id, depth, profile, objective, context, seconds)
         VALUES ({of}, {workflow}, 1, 'full_worker', 'find it', 'secret', 300)"
    );
    insert(f, &sql, &[]).await;
    fill(f, hidden, of, ended).await;
    let sql =
        format!("INSERT INTO summaries (thread_id, content, outside, created_at) VALUES ({hidden}, 'secret', 0, ?)");
    insert(f, &sql, &[ended]).await;
    of
}

/// The last row of each table stays, so one that is new comes after those that the test is about.
async fn newest(f: &Fixture, now: OffsetDateTime) {
    chat(f, now - Duration::hours(2)).await;
}

fn touch(path: &PathBuf, at: OffsetDateTime) {
    File::options().write(true).open(path).unwrap().set_modified(at.into()).unwrap();
}

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc().replace_nanosecond(0).unwrap()
}

// Runs

#[tokio::test]
async fn steps_and_evidence_go_after_90_days_and_checks_after_180() {
    let f = engine().await;
    let now = now();
    let run = chat(&f, now).await;
    newest(&f, now).await;
    let steps = format!("steps WHERE run_id = {run} AND input <> '{{}}'");
    let checks = format!("checks WHERE run_id = {run}");
    let evidence = format!("evidence e JOIN steps s ON s.id = e.step_id WHERE s.run_id = {run} AND e.text <> ''");

    clean(&f, now + Duration::days(90) - MINUTE).await;
    assert_eq!((count(&f, &steps).await, count(&f, &evidence).await), (2, 1));
    clean(&f, now + Duration::days(90) + MINUTE).await;
    assert_eq!((count(&f, &steps).await, count(&f, &evidence).await), (0, 0));
    assert_eq!(count(&f, "steps WHERE output IS NOT NULL AND input = '{}'").await, 0);

    clean(&f, now + Duration::days(180) - MINUTE).await;
    assert_eq!(count(&f, &checks).await, 1);
    clean(&f, now + Duration::days(180) + MINUTE).await;
    assert_eq!(count(&f, &checks).await, 0);
    assert_eq!(count(&f, &format!("steps WHERE run_id = {run}")).await, 0);
    // The conversation and how it went stay.
    assert_eq!(count(&f, &format!("messages WHERE run_id = {run}")).await, 2);
    assert_eq!(count(&f, &format!("runs WHERE id = {run} AND verdict = 'met'")).await, 1);
    assert_eq!(count(&f, "pragma_foreign_key_check").await, 0);
}

#[tokio::test]
async fn the_hidden_conversation_of_a_worker_goes_with_its_steps() {
    let f = engine().await;
    let now = now();
    let run = worker(&f, now).await;
    newest(&f, now).await;
    let hidden = |left: i64| {
        let f = &f;
        async move {
            // The answer stays with its check.
            assert_eq!(count(f, &format!("messages WHERE run_id = {run}")).await, left);
            let texts = i64::from(left == 2);
            assert_eq!(count(f, "summaries").await, texts);
            assert_eq!(count(f, "workers WHERE context IS NOT NULL").await, texts);
        }
    };
    clean(&f, now + Duration::days(90) - MINUTE).await;
    hidden(2).await;
    clean(&f, now + Duration::days(90) + MINUTE).await;
    hidden(1).await;
    clean(&f, now + Duration::days(180) + MINUTE).await;
    hidden(0).await;
    assert_eq!(count(&f, "workers WHERE objective = 'find it'").await, 1);
}

#[tokio::test]
async fn a_run_that_something_needs_keeps_its_steps() {
    let f = engine().await;
    let (now, old) = (now(), now() - Duration::days(91));
    let mut kept = Vec::new();
    run(&f, "INSERT INTO skills (id, name, state, created_at) VALUES (1, 's', 'active', '2026-01-01T00:00:00Z')").await;
    run(
        &f,
        "INSERT INTO skill_versions (id, skill_id, version, summary, documentation, state, source, created_at)
         VALUES (1, 1, 1, 'a', 'b', 'approved', 'draft', '2026-01-01T00:00:00Z');
         UPDATE skills SET version_id = 1;
         INSERT INTO drafts (id, status, version_id, created_at) VALUES (1, 'done', 1, '2026-01-01T00:00:00Z');
         INSERT INTO drafts (id, status, created_at) VALUES (2, 'trying', '2026-01-01T00:00:00Z')",
    )
    .await;
    for what in [
        "INSERT INTO draft_runs (run_id, draft_id) VALUES (RUN, 1)",
        "INSERT INTO draft_runs (run_id, draft_id) VALUES (RUN, 2)",
        "INSERT INTO skill_reads (run_id, version_id) VALUES (RUN, 1)",
        "INSERT INTO cases (run_id, spec, judged, sealed, state, created_at)
         VALUES (RUN, '{}', 0, 0, 'active', '2026-01-01T00:00:00Z')",
        "INSERT OR REPLACE INTO asked_runs (run_id, topic, done) VALUES (RUN, 'used', 0)",
        "INSERT INTO memories (content, sameness, state, source, outside, run_id, created_at)
         VALUES ('m', 'm', 'active', 'chat', 1, RUN, '2026-01-01T00:00:00Z')",
    ] {
        let id = chat(&f, old).await;
        run(&f, "UPDATE asked_runs SET done = 1").await;
        kept.push((id, what.replace("RUN", &id.to_string())));
    }
    for (_, what) in &kept {
        run(&f, what).await;
    }
    // The last two of a task that is done seldom, and one in a workflow in which another worker is still at it.
    let added = add_task(&f, task(&f, "each month"), now).await;
    for _ in 0..2 {
        let id = worker(&f, old).await;
        let what = format!("UPDATE workflows SET task_id = {} WHERE id = (SELECT MAX(id) FROM workflows)", added);
        run(&f, &what).await;
        kept.push((id, what));
    }
    let open = worker(&f, old).await;
    let what = "UPDATE workflows SET status = 'open', ended_at = NULL WHERE id = (SELECT MAX(id) FROM workflows)";
    run(&f, what).await;
    kept.push((open, what.into()));
    let free = chat(&f, old).await;
    newest(&f, now).await;
    run(&f, "UPDATE asked_runs SET done = 1 WHERE topic <> 'used'").await;

    clean(&f, now).await;
    for (id, what) in kept {
        assert_eq!(count(&f, &format!("steps WHERE run_id = {id} AND output IS NOT NULL")).await, 2, "{what}");
    }
    assert_eq!(count(&f, &format!("steps WHERE run_id = {free} AND output IS NOT NULL")).await, 0);
}

/// The judge that is asked about a dream is shown what all had in view that it comes from.
#[tokio::test]
async fn the_runs_behind_a_marked_dream_keep_their_steps_however_far_behind_it_they_are() {
    let f = engine().await;
    let (now, old) = (now(), now() - Duration::days(91));
    f.store.store.add_first_recipes(now).await.unwrap();
    let (behind, free) = (chat(&f, old).await, chat(&f, old).await);
    // A dream of a dream of what was merged from a memory of the run. Only the last one is still there.
    run(
        &f,
        &format!(
            "INSERT INTO memories (id, content, sameness, state, source, outside, run_id, replaced_by, purged_at, created_at) VALUES
               (2, 'm2', 'm2', 'deleted', 'merge', 1, NULL, NULL, '2026-01-02T00:00:00Z', '2026-01-01T00:00:00Z'),
               (1, '', 'm1', 'replaced', 'chat', 1, {behind}, 2, '2026-01-02T00:00:00Z', '2026-01-01T00:00:00Z'),
               (3, '', 'm3', 'deleted', 'dream', 1, NULL, NULL, '2026-01-02T00:00:00Z', '2026-01-01T00:00:00Z'),
               (4, 'm4', 'm4', 'active', 'dream', 1, NULL, NULL, NULL, '2026-01-01T00:00:00Z');
             INSERT INTO dreams (id, recipe_id, night, status, created_at) VALUES
               (1, 1, '2026-01-01', 'done', '2026-01-01T00:00:00Z'), (2, 1, '2026-01-01', 'done', '2026-01-01T00:00:00Z');
             INSERT INTO dreamt (dream_id, kind, item) VALUES (1, 'memory', 3), (2, 'memory', 4);
             INSERT INTO dreamt_from (dream_id, memory_id) VALUES (1, 2), (2, 3)"
        ),
    )
    .await;
    newest(&f, now).await;
    run(&f, "UPDATE asked_runs SET done = 1").await;
    clean(&f, now).await;
    for (id, left) in [(behind, 2), (free, 0)] {
        assert_eq!(count(&f, &format!("steps WHERE run_id = {id} AND output IS NOT NULL")).await, left);
    }
}

/// What an owner can still bring back needs its runs as what is in use does: a judge is asked about them, or a skill is
/// revised by them.
#[tokio::test]
async fn a_run_of_what_can_come_back_keeps_its_steps() {
    let f = engine().await;
    let (now, old) = (now(), now() - Duration::days(91));
    let recent = "strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-3 days')";
    let changed = |kind: &str, item: i64, before: &str| {
        format!(
            "INSERT INTO changes (what, by, created_at) VALUES ('deleted', 'owner', {recent});
             INSERT INTO changed (change_id, kind, item, before, after)
             VALUES ((SELECT MAX(id) FROM changes), '{kind}', {item}, '{before}', '{{}}');"
        )
    };
    let mut skills = String::new();
    // Deleted, suspended, and with another version in use since three days ago.
    for (skill, state, version) in [(1, "deleted", "1"), (2, "active", "NULL"), (3, "active", "4")] {
        skills.push_str(&format!(
            "INSERT INTO skills (id, name, state, created_at) VALUES ({skill}, 's{skill}', '{state}', {recent});
             INSERT INTO skill_versions (id, skill_id, version, summary, documentation, state, source, outside, created_at)
             VALUES ({skill}, {skill}, 1, 'a', 'b', 'approved', 'draft', 1, {recent});"
        ));
        if skill == 3 {
            skills.push_str(&format!(
                "INSERT INTO skill_versions (id, skill_id, version, summary, documentation, state, source, created_at)
                 VALUES (4, 3, 2, 'a', 'c', 'approved', 'draft', {recent});"
            ));
        }
        skills.push_str(&format!(
            "UPDATE skills SET version_id = {version} WHERE id = {skill};
             INSERT INTO drafts (id, status, version_id, created_at) VALUES ({skill}, 'done', {skill}, {recent});"
        ));
        skills.push_str(&changed("skill", skill, &format!("{{\"state\":\"active\",\"version_id\":{skill}}}")));
    }
    run(&f, &skills).await;
    let mut tasks = Vec::new();
    for _ in 0..2 {
        tasks.push(add_task(&f, task(&f, "each month"), now).await);
    }
    let [rewritten, deleted] = tasks[..] else { panic!() };
    let memory = |number: i64, state: &str, by: &str| {
        format!(
            "INSERT INTO memories (id, content, sameness, state, source, outside, run_id, replaced_by, created_at)
             VALUES ({number}, 'm{number}', 'm{number}', '{state}', 'chat', 1, RUN, {by}, {recent})"
        )
    };
    let mut kept = Vec::new();
    for what in [
        memory(1, "deleted", "NULL"),
        memory(2, "active", "NULL"),
        memory(3, "replaced", "2"),
        "INSERT INTO skill_reads (run_id, version_id) VALUES (RUN, 1)".into(),
        "INSERT INTO skill_reads (run_id, version_id) VALUES (RUN, 2)".into(),
        "INSERT INTO skill_reads (run_id, version_id) VALUES (RUN, 3)".into(),
        "INSERT INTO draft_runs (run_id, draft_id) VALUES (RUN, 1)".into(),
        "INSERT INTO draft_runs (run_id, draft_id) VALUES (RUN, 2)".into(),
        "INSERT INTO draft_runs (run_id, draft_id) VALUES (RUN, 3)".into(),
        "UPDATE skill_versions SET run_id = RUN WHERE id = 1".into(),
        "UPDATE skill_versions SET run_id = RUN WHERE id = 2".into(),
        "UPDATE skill_versions SET run_id = RUN WHERE id = 3".into(),
        format!(
            "UPDATE tasks SET outside = 1, content_run = RUN, status = 'deleted', deleted_at = {recent} WHERE id = {deleted}"
        ),
        format!(
            "UPDATE tasks SET outside = 1 WHERE id = {rewritten};
             INSERT INTO acts (loop, item, act, measured, created_at)
             VALUES ('tasks', {rewritten}, 'rewrite', '{{\"from\":[RUN]}}', {recent})"
        ),
    ] {
        let id = chat(&f, old).await;
        kept.push((id, what.replace("RUN", &id.to_string())));
    }
    for (_, what) in &kept {
        run(&f, what).await;
    }
    newest(&f, now).await;
    run(&f, "UPDATE asked_runs SET done = 1").await;
    clean(&f, now).await;
    let mut gone = Vec::new();
    for (id, what) in &kept {
        if count(&f, &format!("runs WHERE id = {id} AND emptied_at IS NULL")).await == 0 {
            gone.push(what);
        }
    }
    assert!(gone.is_empty(), "{gone:#?}");

    // Once the deleted ones are gone for good, nothing needs their runs.
    clean(&f, now + Duration::days(31)).await;
    clean(&f, now + Duration::days(32)).await;
    for (id, what) in &kept {
        if what.contains("'deleted'") || what.ends_with("(RUN, 1)".replace("RUN", &id.to_string()).as_str()) {
            assert_eq!(count(&f, &format!("runs WHERE id = {id} AND emptied_at IS NOT NULL")).await, 1, "{what}");
        }
    }
}

/// Undoing the rejection brings the version back.
#[tokio::test]
async fn the_runs_of_a_draft_that_was_rejected_keep_their_steps_for_30_days() {
    let f = engine().await;
    let (now, old) = (now(), now() - Duration::days(91));
    let mut runs = Vec::new();
    for (id, days) in [(1, 3), (2, 40)] {
        let at = format!("strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-{days} days')");
        let of = chat(&f, old).await;
        runs.push(of);
        run(
            &f,
            &format!(
                "INSERT INTO skills (id, name, state, created_at) VALUES ({id}, 's{id}', 'active', {at});
                 INSERT INTO skill_versions (id, skill_id, version, summary, documentation, state, source, created_at)
                 VALUES ({id}, {id}, 1, 'a', 'b', 'rejected', 'draft', {at});
                 INSERT INTO drafts (id, status, version_id, created_at) VALUES ({id}, 'done', {id}, {at});
                 INSERT INTO draft_runs (run_id, draft_id) VALUES ({of}, {id});
                 INSERT INTO changes (what, by, created_at) VALUES ('rejected', 'owner', {at});
                 INSERT INTO changed (change_id, kind, item, before, after)
                 VALUES ((SELECT MAX(id) FROM changes), 'version', {id}, '{{\"state\":\"approved\"}}', '{{\"state\":\"rejected\"}}');"
            ),
        )
        .await;
    }
    newest(&f, now).await;
    run(&f, "UPDATE asked_runs SET done = 1").await;
    let emptied = async || {
        let [recent, long_ago] = runs[..] else { panic!() };
        let is = async |id: i64| count(&f, &format!("runs WHERE id = {id} AND emptied_at IS NOT NULL")).await == 1;
        [is(recent).await, is(long_ago).await]
    };
    clean(&f, now).await;
    assert_eq!(emptied().await, [false, true]);
    clean(&f, now + Duration::days(28)).await;
    assert_eq!(emptied().await, [true, true]);
}

#[tokio::test]
async fn a_worker_keeps_its_steps_until_the_one_that_waits_for_it_has_ended() {
    let f = engine().await;
    let (now, old) = (now(), now() - Duration::days(91));
    let (parent, nested) = (worker(&f, old).await, worker(&f, old).await);
    newest(&f, now).await;
    run(
        &f,
        &format!(
            "UPDATE workers SET parent_run = {parent}, depth = 2 WHERE run_id = {nested};
             UPDATE runs SET status = 'waiting', ended_at = NULL WHERE id = {parent};
             UPDATE workflows SET status = 'open', ended_at = NULL
             WHERE id = (SELECT workflow_id FROM workers WHERE run_id = {parent});
             UPDATE asked_runs SET done = 1"
        ),
    )
    .await;
    let emptied = format!("runs WHERE id = {nested} AND emptied_at IS NOT NULL");
    clean(&f, now).await;
    assert_eq!(count(&f, &emptied).await, 0);
    run(&f, &format!("UPDATE runs SET status = 'done', ended_at = created_at WHERE id = {parent}")).await;
    clean(&f, now).await;
    assert_eq!(count(&f, &emptied).await, 1);
}

#[tokio::test]
async fn a_case_that_is_dropped_lets_its_run_go() {
    let f = engine().await;
    let now = now();
    let of = chat(&f, now - Duration::days(91)).await;
    newest(&f, now).await;
    let case = format!(
        "INSERT INTO cases (run_id, spec, judged, sealed, state, created_at)
         VALUES ({of}, '{{}}', 0, 0, 'dropped', '2026-01-01T00:00:00Z')"
    );
    run(&f, &case).await;
    clean(&f, now).await;
    assert_eq!(count(&f, &format!("runs WHERE id = {of} AND emptied_at IS NOT NULL")).await, 1);
}

#[tokio::test]
async fn a_question_that_nobody_answers_does_not_keep_a_run_for_good() {
    let f = engine().await;
    let now = now();
    let of = chat(&f, now).await;
    newest(&f, now).await;
    run(&f, &format!("INSERT OR REPLACE INTO asked_runs (run_id, topic, done) VALUES ({of}, 'used', 0)")).await;
    clean(&f, now + Duration::days(180) - MINUTE).await;
    assert_eq!(count(&f, &format!("runs WHERE id = {of} AND emptied_at IS NULL")).await, 1);
    clean(&f, now + Duration::days(180) + MINUTE).await;
    assert_eq!(count(&f, &format!("runs WHERE id = {of} AND emptied_at IS NOT NULL")).await, 1);
}

#[tokio::test]
async fn a_run_loses_all_or_nothing_at_once() {
    let f = engine().await;
    let now = now();
    let of = chat(&f, now - Duration::days(91)).await;
    newest(&f, now).await;
    run(&f, "CREATE TRIGGER no BEFORE UPDATE OF emptied_at ON runs BEGIN SELECT RAISE(ABORT, 'no'); END").await;
    night_before(&f.store.pool, now).await;
    job_with(&f, "01:00-06:00", "UTC").next(now).await.unwrap_err();
    let steps = format!("steps WHERE run_id = {of} AND output IS NOT NULL");
    assert_eq!((count(&f, &steps).await, count(&f, "evidence WHERE text = ''").await), (2, 0));
    run(&f, "DROP TRIGGER no").await;
    clean(&f, now).await;
    assert_eq!(count(&f, &steps).await, 0);
}

#[tokio::test]
async fn the_page_of_an_old_run_says_that_its_steps_were_deleted() {
    let g = garden().await;
    let (of, ..) = g.answered("what is it", "it is this").await;
    let said = "what it did step by step was deleted";
    assert!(!g.page(&format!("/runs/{of}")).await.contains(said));
    sqlx::query("UPDATE runs SET emptied_at = ended_at").execute(&g.a.st.pool).await.unwrap();
    has(&g.page(&format!("/runs/{of}")).await, &[said]);
}

// What was learned, and tasks

fn task(f: &Fixture, content: &str) -> NewTask {
    NewTask {
        thread: f.thread,
        content: content.into(),
        schedule: None,
        mode: TaskMode::Reminder,
        prompt: None,
        profile: None,
        outside: false,
        asked: None,
    }
}

async fn add_task(f: &Fixture, new: NewTask, now: OffsetDateTime) -> i64 {
    match f.store.store.add_task(new, now, "UTC").await.unwrap() {
        kuang::store::Added::New(id) | kuang::store::Added::Already(id) => id,
    }
}

fn memory(content: &str, source: Source) -> NewMemory {
    let stated = source == Source::Owner;
    NewMemory { content: content.into(), source, stated, outside: false, quote: None, asked: None }
}

/// As if every change so far had been made then.
async fn made_at(f: &Fixture, at: OffsetDateTime) {
    insert(f, "UPDATE changes SET created_at = ?", &[at]).await;
}

#[tokio::test]
async fn a_deleted_memory_goes_for_good_after_30_days() {
    let f = engine().await;
    let (store, service, user, now) = (&f.store.store, f.service(), f.user().await, now());
    let Added::New(of) = store.add_memory(memory("Likes tea.", Source::Owner), now).await.unwrap() else { panic!() };
    let Added::New(stays) = store.add_memory(memory("Likes rain.", Source::Owner), now).await.unwrap() else {
        panic!()
    };
    for memory in [of.id, stays.id] {
        store.set_vector(Indexed::Memory, memory, "m", &[1.0, 0.0]).await.unwrap();
    }
    assert!(store.delete_memory(of.id).await.unwrap());
    let deleted = last_change(&f).await;
    made_at(&f, now).await;

    clean(&f, now + Duration::days(30) - MINUTE).await;
    assert_eq!(store.memory(of.id).await.unwrap().unwrap().content, "Likes tea.");
    clean(&f, now + Duration::days(30) + MINUTE).await;
    assert_eq!(store.memory(of.id).await.unwrap(), None);
    assert_eq!(count(&f, "memories WHERE content LIKE '%tea%' OR sameness LIKE '%tea%'").await, 0);
    // By which it could be told what it had said.
    assert_eq!(count(&f, &format!("vectors WHERE item = {}", of.id)).await, 0);
    assert_eq!(count(&f, "vectors").await, 1);
    assert_eq!(store.memory(stays.id).await.unwrap().unwrap().state, MemoryState::Active);

    let logged = service.change(&user, deleted).await.unwrap();
    assert!(logged.is_gone());
    assert!(matches!(logged.items[..], [Touched::Gone(_, item)] if item == of.id));
    assert_eq!(service.undo(&user, deleted).await.unwrap(), Undone::Gone);
    assert!(!store.restore_memory(of.id).await.unwrap());
    // What nobody asked for does not bring it back, but the owner can say it again.
    let again = store.add_memory(memory("likes tea", Source::Harvest), now).await.unwrap();
    assert!(matches!(again, Added::Known(known) if known.id == of.id));
    assert!(matches!(store.add_memory(memory("Likes tea.", Source::Owner), now).await.unwrap(), Added::New(_)));
}

#[tokio::test]
async fn what_a_memory_had_replaced_goes_with_it() {
    let f = engine().await;
    let (store, now) = (&f.store.store, now());
    let Added::New(first) = store.add_memory(memory("Likes tea.", Source::Owner), now).await.unwrap() else { panic!() };
    let edited = store.edit_memory(first.id, "Likes green tea.", now).await.unwrap().unwrap();
    let Added::New(second) = edited else { panic!() };
    made_at(&f, now - Duration::days(100)).await;
    clean(&f, now).await;
    assert!(store.memory(first.id).await.unwrap().is_some());
    store.delete_memory(second.id).await.unwrap();
    clean(&f, now + Duration::days(29)).await;
    assert!(store.memory(first.id).await.unwrap().is_some());
    clean(&f, now + Duration::days(31)).await;
    assert_eq!(count(&f, "memories WHERE content <> ''").await, 0);
}

#[tokio::test]
async fn a_deleted_skill_goes_for_good_after_30_days_and_leaves_its_name() {
    let f = engine().await;
    let (store, now) = (&f.store.store, now());
    let new = || kuang::store::skills::NewVersion {
        name: "backup".into(),
        summary: Some("Saves all.".into()),
        documentation: "Run it.".into(),
        source: Source::Owner,
        outside: false,
        asked: None,
    };
    store.add_version(new(), now).await.unwrap();
    let id = store.skill("backup").await.unwrap().unwrap().id;
    store.delete_skill(id).await.unwrap();
    let deleted = last_change(&f).await;
    made_at(&f, now).await;
    clean(&f, now + Duration::days(30) - MINUTE).await;
    assert!(store.skill("backup").await.unwrap().is_some());
    clean(&f, now + Duration::days(30) + MINUTE).await;
    assert_eq!(store.skill("backup").await.unwrap(), None);
    assert_eq!(count(&f, "skill_versions WHERE summary <> '' OR documentation <> ''").await, 0);
    assert_eq!(store.undo(deleted, now).await.unwrap(), Undone::Gone);
    assert_eq!(store.undo(deleted - 1, now).await.unwrap(), Undone::Gone);
    assert!(!store.restore_skill(id).await.unwrap());
    store.add_version(new(), now).await.unwrap();
    assert_ne!(store.skill("backup").await.unwrap().unwrap().id, id);
}

#[tokio::test]
async fn a_deleted_task_goes_for_good_after_30_days_but_not_while_its_worker_is_at_it() {
    let f = engine().await;
    let (store, now) = (&f.store.store, now());
    let id = add_task(&f, task(&f, "water the plants"), now).await;
    store.delete_task(id).await.unwrap();
    insert(&f, "UPDATE tasks SET deleted_at = ?", &[now]).await;
    let open = format!("INSERT INTO workflows (thread_id, task_id, created_at) VALUES ({}, {id}, ?)", f.thread);
    insert(&f, &open, &[now]).await;
    clean(&f, now + Duration::days(31)).await;
    assert_eq!(store.task(id).await.unwrap().unwrap().status, TaskStatus::Deleted);
    run(&f, "UPDATE workflows SET status = 'ended', ended_at = created_at").await;
    clean(&f, now + Duration::days(30) - MINUTE).await;
    assert!(store.task(id).await.unwrap().is_some());
    clean(&f, now + Duration::days(30) + MINUTE).await;
    assert!(store.task(id).await.unwrap().is_none());
    assert_eq!(count(&f, "tasks WHERE content <> ''").await, 0);
    assert!(!store.restore_task(id).await.unwrap());
}

#[tokio::test]
async fn a_task_cannot_be_brought_back_after_30_days_also_before_the_night() {
    let f = engine().await;
    let (store, now) = (&f.store.store, now());
    for (ago, comes_back) in [(Duration::days(30) + MINUTE, false), (Duration::days(30) - MINUTE, true)] {
        let id = add_task(&f, task(&f, &format!("water {ago}")), now).await;
        store.delete_task(id).await.unwrap();
        insert(&f, &format!("UPDATE tasks SET deleted_at = ? WHERE id = {id}"), &[now - ago]).await;
        assert_eq!(store.restore_task(id).await.unwrap(), comes_back, "{ago}");
    }
}

#[tokio::test]
async fn the_pages_and_the_api_say_what_was_deleted_for_good() {
    let g = garden().await;
    let now = now();
    let Added::New(of) = g.store.add_memory(memory("Likes tea.", Source::Owner), now).await.unwrap() else { panic!() };
    g.store.delete_memory(of.id).await.unwrap();
    let change = g.last_change().await;
    sqlx::query("UPDATE memories SET content = '', quote = NULL, sameness = 'x', purged_at = created_at")
        .execute(&g.a.st.pool)
        .await
        .unwrap();
    let page = g.page("/memories").await;
    has(&page, &[&format!("<span>Memory {}</span>", of.id), "Deleted for good"]);
    assert!(!page.contains(&format!("/changes/{change}/undo")), "{page}");
    let items = support::api::json(support::api::get(&g.a, "/api/v1/changes", &token(&g.a, "alice").await).await).await;
    let item = &items["changes"][0]["items"][0];
    assert_eq!(
        (&item["gone"], &item["memory"], &item["text"]),
        (&true.into(), &of.id.into(), &serde_json::Value::Null)
    );
    let refused = g.refused(&format!("/changes/{change}/undo"), "", StatusCode::CONFLICT).await;
    has(&refused, &["was deleted for good, so it cannot be undone."]);
    let token = token(&g.a, "alice").await;
    let answer =
        support::api::post(&g.a, &format!("/api/v1/changes/{change}/undo"), &token, &serde_json::json!({})).await;
    let (status, said) = refusal(answer).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(said, format!("What change {change} was about was deleted for good, so it cannot be undone."));
}

// Files and messengers

/// Keeps a file that came at this time, with a copy in the inbox and a scaled image.
async fn file(f: &Fixture, name: &str, bytes: &[u8], at: OffsetDateTime) -> [PathBuf; 3] {
    let saved = files(f).save(name, bytes.to_vec()).await.unwrap();
    let folder = f.place.workspace.parent().unwrap().join("files");
    let kept = folder.join(&saved.sha256);
    let small = folder.join(format!("{}.scaled", saved.sha256));
    std::fs::write(&small, "small").unwrap();
    std::fs::create_dir_all(f.place.workspace.join("inbox")).unwrap();
    let path = format!("inbox/2026-01-01-{name}");
    let copy = f.place.workspace.join(&path);
    std::fs::write(&copy, bytes).unwrap();
    let run = chat(f, at).await;
    let sql = format!(
        "INSERT INTO files (thread_id, step_id, name, mime, bytes, sha256, workspace_path, created_at)
         SELECT {}, MIN(id), '{name}', 'image/png', 3, '{}', '{path}', ? FROM steps WHERE run_id = {run}",
        f.thread, saved.sha256
    );
    insert(f, &sql, &[at]).await;
    [kept, small, copy]
}

fn there(paths: &[PathBuf]) -> Vec<bool> {
    paths.iter().map(|path| path.exists()).collect()
}

#[tokio::test]
async fn a_file_goes_90_days_after_its_message_with_all_its_copies() {
    let f = engine().await;
    let now = now();
    let paths = file(&f, "a.png", b"one", now).await;
    let shared = file(&f, "b.png", b"two", now).await;
    // The same content came again later.
    let again = file(&f, "c.png", b"two", now + Duration::days(30)).await;
    clean(&f, now + Duration::days(90) - MINUTE).await;
    assert_eq!(there(&paths), [true; 3]);
    clean(&f, now + Duration::days(90) + MINUTE).await;
    assert_eq!(there(&paths), [false; 3]);
    assert_eq!(there(&shared), [true; 3]);
    assert_eq!(there(&again), [true; 3]);
    assert_eq!(count(&f, "files").await, 1);
    assert_eq!(count(&f, "pragma_foreign_key_check").await, 0);
}

/// Its worker may be reading it, in a conversation of its own.
#[tokio::test]
async fn a_file_stays_while_a_worker_of_its_chat_is_at_work() {
    let f = engine().await;
    // A file that has only just been saved is not looked for yet.
    let now = now() + Duration::days(2);
    let paths = file(&f, "a.png", b"one", now - Duration::days(91)).await;
    file(&f, "b.png", b"two", now - Duration::days(1)).await;
    worker(&f, now - Duration::days(1)).await;
    run(&f, "UPDATE workflows SET status = 'open', ended_at = NULL").await;
    clean(&f, now).await;
    assert_eq!(there(&paths), [true; 3]);
    run(&f, "UPDATE workflows SET status = 'ended', ended_at = created_at").await;
    clean(&f, now).await;
    assert_eq!(there(&paths), [false; 3]);
}

#[tokio::test]
async fn files_that_no_row_names_are_found() {
    let f = engine().await;
    let now = now();
    let old = now - Duration::days(1) - MINUTE;
    let folder = f.place.workspace.parent().unwrap().join("files");
    let inbox = f.place.workspace.join("inbox");
    std::fs::create_dir_all(&inbox).unwrap();
    // Of a message that was dropped after its file was fetched.
    let dropped = files(&f).save("a.txt", b"dropped".to_vec()).await.unwrap().sha256;
    // Of one that is still waited with, because another file of it is missing.
    let waits = files(&f).save("b.txt", b"waits".to_vec()).await.unwrap().sha256;
    let new = files(&f).save("c.txt", b"new".to_vec()).await.unwrap().sha256;
    run(
        &f,
        &format!(
            "INSERT INTO chats (id, channel, address, kind, thread_id, created_at)
             VALUES (1, 'signal', 'x', 'owner', {}, '2026-01-01T00:00:00Z');
             INSERT INTO received (channel, event, chat_id, sender, content, state, heard, sent_at, created_at)
             VALUES ('signal', 'e', 1, 'x', '{{}}', 'new', '[\"{waits}\"]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            f.thread
        ),
    )
    .await;
    let part = folder.join(format!(".{}.part", "a".repeat(64)));
    let other = folder.join("notes.txt");
    let copy = inbox.join("2026-01-01-a.txt");
    // Of the owner: another content, or no name that Kuang gives.
    let own = inbox.join("2026-01-01-own.txt");
    let named = inbox.join("mine.txt");
    for (path, text) in [(&part, "x"), (&other, "x"), (&copy, "dropped"), (&own, "own"), (&named, "dropped")] {
        std::fs::write(path, text).unwrap();
        touch(path, old);
    }
    symlink(&other, inbox.join("2026-01-01-link")).unwrap();
    for kept in [&dropped, &waits] {
        touch(&folder.join(kept), old);
    }
    clean(&f, now).await;
    assert_eq!(there(&[folder.join(&dropped), part, copy]), [false; 3]);
    assert_eq!(there(&[folder.join(&waits), folder.join(&new), other, own, named]), [true; 5]);
    assert!(inbox.join("2026-01-01-link").symlink_metadata().is_ok());
}

#[tokio::test]
async fn an_inbox_that_is_a_link_is_left_alone() {
    let f = engine().await;
    let now = now();
    let elsewhere = f.place.workspace.parent().unwrap().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    files(&f).save("a.txt", b"one".to_vec()).await.unwrap();
    let own = elsewhere.join("2026-01-01-a.txt");
    std::fs::write(&own, "one").unwrap();
    touch(&own, now - Duration::days(200));
    symlink(&elsewhere, f.place.workspace.join("inbox")).unwrap();
    clean(&f, now).await;
    assert!(own.exists());
}

#[tokio::test]
async fn the_notes_of_a_worker_go_with_its_conversation() {
    let f = engine().await;
    let now = now();
    let (old, late, open) = (worker(&f, now).await, worker(&f, now).await, worker(&f, now + Duration::days(20)).await);
    newest(&f, now + Duration::days(30)).await;
    let scratch = f.place.workspace.join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let note = |of: i64, at: OffsetDateTime| {
        let path = scratch.join(format!("worker-{of}.md"));
        std::fs::write(&path, "found").unwrap();
        touch(&path, at);
        path
    };
    // Somebody has written in the second one since, and nobody knows of a worker 999.
    let paths = [note(old, now), note(late, now + Duration::days(50)), note(open, now), note(999, now)];
    clean(&f, now + Duration::days(90) - MINUTE).await;
    assert_eq!(there(&paths), [true; 4]);
    clean(&f, now + Duration::days(90) + MINUTE).await;
    assert_eq!(there(&paths), [false, true, true, true]);
}

#[tokio::test]
async fn what_came_and_went_by_a_messenger_goes_after_90_days() {
    let f = engine().await;
    let now = now();
    let thread = f.thread;
    run(
        &f,
        &format!(
            "INSERT INTO chats (id, channel, address, kind, thread_id, told_run, created_at)
             VALUES (1, 'signal', 'x', 'owner', {thread}, 1000, '2026-01-01T00:00:00Z')"
        ),
    )
    .await;
    let of = chat(&f, now).await;
    for (event, state, at) in
        [("a", "done", now), ("b", "new", now), ("c", "done", now), ("d", "done", now + Duration::days(80))]
    {
        let sql = format!(
            "INSERT INTO received (channel, event, chat_id, sender, content, state, sent_at, created_at)
             VALUES ('signal', '{event}', 1, 'x', '{{}}', '{state}', ?1, ?1)"
        );
        insert(&f, &sql, &[at]).await;
    }
    run(&f, &format!("INSERT INTO thumbs (received_id, run_id, event, up) VALUES (3, {of}, 'x', 1)")).await;
    for (item, state) in [(1, "sent"), (2, "waiting"), (3, "failed"), (4, "sent")] {
        let sql = format!(
            "INSERT INTO outbox (id, chat_id, kind, item, content, state, created_at)
             VALUES ({item}, 1, 'answer', {item}, '{{}}', '{state}', ?)"
        );
        insert(&f, &sql, &[now]).await;
    }
    run(&f, "INSERT INTO sent_parts (chat_id, event, outbox_id) VALUES (1, 'p', 1)").await;
    clean(&f, now + Duration::days(90) - MINUTE).await;
    assert_eq!((count(&f, "received").await, count(&f, "outbox").await), (4, 4));
    clean(&f, now + Duration::days(90) + MINUTE).await;
    assert_eq!(count(&f, "received WHERE event = 'a'").await, 0);
    assert_eq!(count(&f, "received").await, 3);
    assert_eq!(count(&f, "outbox WHERE id IN (2, 4)").await, 2);
    assert_eq!((count(&f, "outbox").await, count(&f, "sent_parts").await), (2, 0));
}

/// Where a sync has left something out, messages are read backwards up to one that is known, and those before it are not
/// answered once more.
#[tokio::test]
async fn the_newest_message_of_a_chat_stays_known_also_if_it_did_not_come_last() {
    let f = engine().await;
    let now = now();
    run(
        &f,
        &format!(
            "INSERT INTO chats (id, channel, address, kind, thread_id, created_at)
             VALUES (1, 'matrix', 'x', 'owner', {}, '2026-01-01T00:00:00Z')",
            f.thread
        ),
    )
    .await;
    for (event, sent) in [("old", now), ("newest", now + MINUTE * 2), ("late", now + MINUTE)] {
        let sql = format!(
            "INSERT INTO received (channel, event, chat_id, sender, content, state, sent_at, created_at)
             VALUES ('matrix', '{event}', 1, 'x', '{{}}', 'done', ?1, ?1)"
        );
        insert(&f, &sql, &[sent]).await;
    }
    clean(&f, now + Duration::days(200)).await;
    assert_eq!(count(&f, "received WHERE event IN ('newest', 'late')").await, 2);
    assert_eq!(count(&f, "received").await, 2);
}

// When

#[tokio::test]
async fn a_night_is_done_once() {
    let f = engine().await;
    let job = job_with(&f, "01:00-06:00", "Europe/Berlin");
    let night = datetime!(2026-12-31 00:00 UTC);
    night_before(&f.store.pool, night - Duration::days(1)).await;
    // That is not the last one, which is made up at once, as nobody has been here yet.
    assert_eq!(job.next(night - MINUTE).await.unwrap(), Did::Something);
    assert_eq!(job.next(night - MINUTE).await.unwrap(), Did::NotBefore(night));
    assert!(!job.wants_model(night - MINUTE).await.unwrap());
    assert!(job.wants_model(night).await.unwrap());
    assert_eq!(job.next(night).await.unwrap(), Did::Something);
    assert!(!job.wants_model(night + MINUTE).await.unwrap());
    assert_eq!(job.next(night + MINUTE).await.unwrap(), Did::NotBefore(night + Duration::days(1)));
}

async fn updated(f: &Fixture, at: OffsetDateTime) {
    sqlx::query("UPDATE cleaning SET since = ?").bind(at).execute(&f.store.pool).await.unwrap();
}

/// Or a server that is off in every night would never delete anything.
#[tokio::test]
async fn from_the_third_day_after_the_update_on_the_first_night_is_made_up_too() {
    let f = engine().await;
    let update = datetime!(2026-12-28 14:00 UTC);
    updated(&f, update).await;
    let old = chat(&f, update - Duration::days(100)).await;
    chat(&f, update - Duration::hours(2)).await;
    for day in 0..3 {
        let noon = update + Duration::days(day) + Duration::hours(1);
        assert!(matches!(job_with(&f, "01:00-06:00", "UTC").next(noon).await.unwrap(), Did::NotBefore(_)), "{day}");
    }
    let third = update + Duration::days(3);
    chat(&f, third - MINUTE).await;
    let job = job_with(&f, "01:00-06:00", "UTC");
    assert_eq!(job.next(third).await.unwrap(), Did::NotBefore(third - MINUTE + Duration::hours(1)));
    assert_eq!(job.next(third + Duration::hours(1)).await.unwrap(), Did::Something);
    assert_eq!(count(&f, &format!("runs WHERE id = {old} AND emptied_at IS NOT NULL")).await, 1);
}

#[tokio::test]
async fn the_first_night_of_all_is_not_made_up_at_once() {
    let f = engine().await;
    let job = job_with(&f, "01:00-06:00", "UTC");
    let night = datetime!(2026-12-31 01:00 UTC);
    updated(&f, night - Duration::hours(16)).await;
    let old = chat(&f, night - Duration::days(100)).await;
    chat(&f, night - Duration::days(2)).await;
    let kept = format!("runs WHERE id = {old} AND emptied_at IS NULL");
    for now in [night - Duration::hours(15), night - MINUTE] {
        assert!(!job.wants_model(now).await.unwrap());
        assert_eq!(job.next(now).await.unwrap(), Did::NotBefore(night));
    }
    // Also after a start at noon of the day after, when it was off in the night.
    let noon = night + Duration::hours(11);
    assert_eq!(job_with(&f, "01:00-06:00", "UTC").next(noon).await.unwrap(), Did::NotBefore(night + Duration::days(1)));
    assert_eq!((count(&f, &kept).await, count(&f, "nights").await), (1, 0));

    let night = night + Duration::days(1);
    assert!(job.wants_model(night).await.unwrap());
    assert_eq!(job.next(night).await.unwrap(), Did::Something);
    assert_eq!(count(&f, &kept).await, 0);
    // From then on they are.
    assert_eq!(job.next(noon + Duration::days(2)).await.unwrap(), Did::Something);
}

/// The clock of a machine without a battery, or of one that was off for a long time, which looks the same.
#[tokio::test]
async fn nothing_goes_in_the_first_night_after_a_gap_of_30_days() {
    let (window, night) = ("01:00-06:00", datetime!(2026-12-31 01:00 UTC));
    for (gap, is_ahead) in [(Duration::days(30) - MINUTE, false), (Duration::days(30) + MINUTE, true)] {
        for last_was_night in [false, true] {
            let f = engine().await;
            let old = chat(&f, night - Duration::days(91)).await;
            if last_was_night {
                let sql = "INSERT INTO nights (day, job, ended_at) VALUES ('before', 'pairs', ?)";
                insert(&f, sql, &[night - gap]).await;
            } else {
                chat(&f, night - gap).await;
            }
            // Somebody has written since, by the same clock.
            chat(&f, night - Duration::hours(2)).await;
            let gone = format!("runs WHERE id = {old} AND emptied_at IS NOT NULL");
            let job = job_with(&f, window, "UTC");
            assert!(job.wants_model(night).await.unwrap());
            assert_eq!(job.next(night).await.unwrap(), Did::Something);
            assert_eq!(count(&f, &gone).await == 0, is_ahead, "{gap} {last_was_night}");
            assert_eq!(job.next(night + MINUTE).await.unwrap(), Did::NotBefore(night + Duration::days(1)));

            assert_eq!(job.next(night + Duration::days(1)).await.unwrap(), Did::Something);
            assert_eq!(count(&f, &gone).await, 1, "{gap} {last_was_night}");
        }
    }
}

#[tokio::test]
async fn a_night_that_was_missed_is_made_up_once_it_is_quiet() {
    let f = engine().await;
    let job = job_with(&f, "01:00-06:00", "UTC");
    let end = datetime!(2026-12-31 06:00 UTC);
    night_before(&f.store.pool, end).await;
    chat(&f, end - MINUTE).await;
    // In the night it does not matter that somebody has just written.
    assert!(job.wants_model(end - MINUTE).await.unwrap());
    assert_eq!(job.next(end).await.unwrap(), Did::NotBefore(end - MINUTE + Duration::hours(1)));
    assert!(!job.wants_model(end + Duration::minutes(58)).await.unwrap());
    assert!(job.wants_model(end + Duration::minutes(59)).await.unwrap());
}

#[tokio::test]
async fn a_night_goes_on_where_a_stop_has_ended_it() {
    let f = engine().await;
    let now = datetime!(2026-12-31 02:00 UTC);
    let run = chat(&f, now - Duration::days(91)).await;
    newest(&f, now).await;
    insert(&f, "INSERT INTO nights (day, job) VALUES ('2026-12-31', 'files')", &[]).await;
    assert_eq!(job_with(&f, "01:00-06:00", "UTC").next(now).await.unwrap(), Did::Something);
    assert_eq!(count(&f, "nights WHERE ended_at IS NOT NULL").await, 1);
    assert_eq!(count(&f, &format!("runs WHERE id = {run} AND emptied_at IS NULL")).await, 1);
}

#[tokio::test]
async fn a_night_that_the_clocks_skip_or_repeat_is_done_once() {
    for (now, next) in [
        // From 02:00 to 03:00 there is nothing, so it begins at 03:30.
        (datetime!(2026-03-29 01:30 UTC), datetime!(2026-03-30 00:30 UTC)),
        // 02:30 comes at 00:30 and at 01:30.
        (datetime!(2026-10-25 00:30 UTC), datetime!(2026-10-26 01:30 UTC)),
    ] {
        let f = engine().await;
        let job = job_with(&f, "02:30-06:00", "Europe/Berlin");
        night_before(&f.store.pool, now - Duration::days(1)).await;
        job.next(now - MINUTE).await.unwrap();
        assert_eq!(job.next(now - MINUTE).await.unwrap(), Did::NotBefore(now));
        assert_eq!(job.next(now).await.unwrap(), Did::Something);
        assert_eq!(job.next(now + Duration::hours(1)).await.unwrap(), Did::NotBefore(next));
    }
}

// The night that somebody asks for

/// The server with all that runs in the background, long after its last night.
async fn by_hand() -> App {
    let a = app_with(OcConfig::default(), |s| s.evolution.housekeeping = true).await;
    night_before(&a.st.pool, now()).await;
    a.st.service.resume().await.unwrap();
    a
}

async fn old_file(a: &App) {
    let user = users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    let thread = a.st.service.open_thread(&user, Some("files"), Origin::Web).await.unwrap().id;
    let sql =
        "INSERT INTO files (thread_id, name, mime, bytes, sha256, created_at) VALUES (?, 'a', 'text/plain', 1, 'x', ?)";
    for _ in 0..2 {
        // The last row of a table always stays.
        sqlx::query(sql).bind(thread).bind(now() - Duration::days(91)).execute(&a.st.pool).await.unwrap();
    }
}

#[tokio::test]
async fn a_night_by_hand_does_all_that_is_due_whatever_the_clock_says() {
    let a = by_hand().await;
    let user = users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    for _ in 0..2 {
        // Also when the last night was done already.
        old_file(&a).await;
        let before = files_left(&a).await;
        let NightReport { done, left, .. } = a.st.service.night(&user).await.unwrap();
        assert_eq!(left, Vec::<&str>::new());
        let gone = u64::try_from(before - files_left(&a).await).unwrap();
        assert!(gone > 0);
        assert_eq!(done.get("files"), Some(&gone), "{done:?}");
    }
    let NightReport { done, left, .. } = a.st.service.night(&user).await.unwrap();
    assert!(done.is_empty() && left.is_empty(), "{done:?} {left:?}");
    a.st.service.shutdown().await;
}

#[tokio::test]
async fn a_night_by_hand_after_a_gap_leaves_all() {
    let a = app_with(OcConfig::default(), |s| s.evolution.housekeeping = true).await;
    let user = users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    let sql = "INSERT INTO nights (day, job, ended_at) VALUES ('before', 'pairs', ?)";
    sqlx::query(sql).bind(now() - Duration::days(31)).execute(&a.st.pool).await.unwrap();
    old_file(&a).await;
    a.st.service.resume().await.unwrap();
    let NightReport { done, left, .. } = a.st.service.night(&user).await.unwrap();
    assert!(done.is_empty() && left.len() == 15, "{done:?} {left:?}");
    assert_eq!(files_left(&a).await, 2);
    a.st.service.shutdown().await;
}

/// With the checks of answers off, nobody asks.
#[tokio::test]
async fn an_open_question_that_nobody_asks_keeps_no_run() {
    let a = app_with(OcConfig::default(), |s| {
        s.evolution.housekeeping = true;
        // A skill is still judged by its runs then.
        (s.checks.answers, s.checks.afterwards) = (false, true);
    })
    .await;
    night_before(&a.st.pool, now()).await;
    a.st.service.resume().await.unwrap();
    let user = users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    old_file(&a).await;
    let run = "INSERT INTO runs (thread_id, kind, status, created_at, ended_at) VALUES (1, 'chat', 'done', ?1, ?1)";
    // At once, because a night of its own may be going on.
    let mut tx = a.st.pool.begin().await.unwrap();
    let mut runs = Vec::new();
    for days in [91, 91, 0] {
        let at = now() - Duration::days(days);
        runs.push(sqlx::query(run).bind(at).execute(&mut *tx).await.unwrap().last_insert_rowid());
    }
    let sql = "INSERT INTO asked_runs (run_id, topic, again_at) VALUES (?, 'used', '2999-01-01T00:00:00Z'),
                                                                     (?, 'caused', '2999-01-01T00:00:00Z')";
    sqlx::query(sql).bind(runs[0]).bind(runs[1]).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    a.st.service.night(&user).await.unwrap();
    let emptied: Vec<bool> =
        sqlx::query_scalar("SELECT emptied_at IS NOT NULL FROM runs ORDER BY id").fetch_all(&a.st.pool).await.unwrap();
    assert_eq!(emptied, [true, false, false]);
    a.st.service.shutdown().await;
}

async fn files_left(a: &App) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM files").fetch_one(&a.st.pool).await.unwrap()
}

#[tokio::test]
async fn who_asks_while_a_night_goes_on_waits_for_the_same_one() {
    let a = by_hand().await;
    let user = users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    old_file(&a).await;
    let (one, other) = tokio::join!(a.st.service.night(&user), a.st.service.night(&user));
    let one = one.unwrap();
    assert_eq!(one, other.unwrap());
    assert!(one.done.contains_key("files"), "{one:?}");
    a.st.service.shutdown().await;
}

#[tokio::test]
async fn a_night_that_lasts_too_long_says_what_is_left() {
    let a = by_hand().await;
    let user = users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    a.st.service.night(&user).await.unwrap();
    old_file(&a).await;
    // Nothing goes on while something refuses to be written.
    let sql = "CREATE TRIGGER no BEFORE DELETE ON files BEGIN SELECT RAISE(ABORT, 'no'); END";
    sqlx::raw_sql(sql).execute(&a.st.pool).await.unwrap();
    let night = a.st.service.night(&user);
    tokio::pin!(night);
    assert!(tokio::time::timeout(std::time::Duration::from_secs(3), &mut night).await.is_err());
    // The time cannot be moved on before, because the database works on threads of its own.
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(2 * 60 * 60)).await;
    let NightReport { left, .. } = night.await.unwrap();
    assert_eq!(left[0], "files");
    assert!(left.contains(&"notes") && !left.contains(&"runs"), "{left:?}");
}

/// One of its own can have come to its last part when somebody asks.
#[tokio::test]
async fn a_night_by_hand_begins_with_the_first_part_also_in_an_open_night() {
    let a = by_hand().await;
    let user = users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    a.st.service.night(&user).await.unwrap();
    old_file(&a).await;
    sqlx::query("UPDATE nights SET ended_at = NULL, job = 'pairs' WHERE day <> 'before'")
        .execute(&a.st.pool)
        .await
        .unwrap();
    let NightReport { done, left, .. } = a.st.service.night(&user).await.unwrap();
    assert!(done.contains_key("files") && left.is_empty(), "{done:?} {left:?}");
    a.st.service.shutdown().await;
}

/// The list of pairs is made once a night.
#[tokio::test]
async fn a_night_by_hand_asks_about_what_has_come_since_an_open_one_has_listed_the_pairs() {
    let model = ModelServer::start().await;
    model.follow(|_| {
        let answer = json!({"relation": "different"}).to_string();
        (std::time::Duration::from_millis(600), Reply::Text(answer))
    });
    let url = model.url();
    let a = app_with(OcConfig::default(), |s| {
        s.evolution.housekeeping = true;
        (s.memory.enabled, s.memory.merge) = (true, true);
        s.backends[0].base_url = Some(url);
    })
    .await;
    let add = async |number: i64| {
        let sql = "INSERT INTO memories (content, sameness, state, source, stated, outside, created_at)
                   VALUES (?1, ?1, 'active', 'chat', 1, 0, ?2)";
        let content = format!("likes green tea number{number}");
        sqlx::query(sql).bind(content).bind(now()).execute(&a.st.pool).await.unwrap();
    };
    for number in 0..3 {
        add(number).await;
    }
    night_before(&a.st.pool, now()).await;
    sqlx::query("UPDATE nights SET ended_at = ?").bind(now() - Duration::days(4)).execute(&a.st.pool).await.unwrap();
    a.st.service.resume().await.unwrap();
    until(|| !model.requests().is_empty()).await;
    add(3).await;
    let user = users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    a.st.service.night(&user).await.unwrap();
    let asked: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM asked_pairs WHERE done").fetch_one(&a.st.pool).await.unwrap();
    assert_eq!(asked, 6);
    a.st.service.shutdown().await;
}

#[tokio::test]
async fn a_night_by_hand_does_not_wait_for_the_end_of_a_pause() {
    let a = by_hand().await;
    let user = users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    a.st.service.night(&user).await.unwrap();
    old_file(&a).await;
    let sql = "CREATE TRIGGER no BEFORE DELETE ON files BEGIN SELECT RAISE(ABORT, 'no'); END";
    sqlx::raw_sql(sql).execute(&a.st.pool).await.unwrap();
    // It fails, and pauses for a minute.
    let soon = std::time::Duration::from_secs(3);
    assert!(tokio::time::timeout(soon, a.st.service.night(&user)).await.is_err());
    sqlx::raw_sql("DROP TRIGGER no").execute(&a.st.pool).await.unwrap();
    let night = tokio::time::timeout(std::time::Duration::from_secs(20), a.st.service.night(&user)).await;
    assert!(night.expect("it waits for the pause").unwrap().done.contains_key("files"));
    a.st.service.shutdown().await;
}

#[tokio::test]
async fn a_night_by_hand_says_that_there_are_more_pairs_than_one_night_asks_about() {
    let model = ModelServer::start().await;
    model.follow(|_| (std::time::Duration::ZERO, Reply::Text(json!({"relation": "different"}).to_string())));
    let url = model.url();
    let a = app_with(OcConfig::default(), |s| {
        s.evolution.housekeeping = true;
        (s.memory.enabled, s.memory.merge) = (true, true);
        s.backends[0].base_url = Some(url);
    })
    .await;
    // As few words of 12 as each two have in common, there are 66 pairs.
    for number in 0..12 {
        let sql = "INSERT INTO memories (content, sameness, state, source, stated, outside, created_at)
                   VALUES (?1, ?1, 'active', 'chat', 1, 0, ?2)";
        let content = format!("likes green tea number{number}");
        sqlx::query(sql).bind(content).bind(now()).execute(&a.st.pool).await.unwrap();
    }
    a.st.service.resume().await.unwrap();
    let user = users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    for pairs in [Some(&50), None] {
        let NightReport { done, left, .. } = a.st.service.night(&user).await.unwrap();
        assert_eq!((done.get("pairs"), left), (pairs, vec!["pairs"]));
    }
    a.st.service.shutdown().await;
}

#[tokio::test]
async fn a_night_by_hand_is_for_the_owner_only() {
    let a = by_hand().await;
    let (owner, guest) = (token(&a, "alice").await, token(&a, "bob").await);
    let night = async |token: &str| call(&a, "POST", "/api/v1/night", token, None).await;
    assert_eq!(refusal(night(&guest).await).await.0, StatusCode::FORBIDDEN);
    assert_eq!(night("").await.status(), StatusCode::UNAUTHORIZED);
    old_file(&a).await;
    let answer = json(night(&owner).await).await;
    assert!(answer["done"]["files"].as_i64().unwrap() > 0, "{answer}");
    assert_eq!(answer["left"], json!([]));
    a.st.service.shutdown().await;
    // Nobody is there who could do it.
    let a = app().await;
    assert_eq!(
        refusal(call(&a, "POST", "/api/v1/night", &token(&a, "alice").await, None).await).await.0,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn no_step_reads_a_whole_table() {
    let queries = [
        ("the old runs", "FROM runs r INDEXED BY runs_full", "runs_full"),
        ("the old checks", "FROM runs r INDEXED BY runs_emptied", "runs_emptied"),
        ("the old files", "FROM files f INDEXED BY files_old", "files_old"),
        ("what was received", "FROM received r INDEXED BY received_old", "received_old"),
        ("what was sent", "FROM outbox o INDEXED BY outbox_old", "outbox_old"),
        ("the deleted tasks", "FROM tasks t INDEXED BY tasks_deleted", "tasks_deleted"),
        ("the content of a file", "instr(heard, ?1)", "files_content"),
        ("the copy of a file", "WHERE workspace_path = ?", "files_in_workspace"),
        ("the last message", "ORDER BY julianday(ended_at) DESC LIMIT 1", "runs_full"),
        ("the last month", "AS \"has_gap!: bool\"", "runs_by_end"),
    ];
    // The last row of each table.
    support::assert_plans(
        &queries,
        &[
            "SCAN json_each",
            "SCAN steps",
            "SCAN messages",
            "SCAN checks",
            "SCAN received USING INDEX received_new",
            "SCAN CONSTANT ROW",
            "SCAN nights",
        ],
    )
    .await;
    // Only what is as few as skills, versions, drafts and tasks: `x` is what drafts are made of.
    let needed = [("what is still needed", "SELECT x.run_id AS \"run!: i64\" FROM drafts d", "cases_active")];
    let few = [
        "SCAN x",
        "SCAN skills",
        "SCAN tasks",
        "SCAN s",
        "SCAN v",
        "SCAN t",
        "SCAN j",
        "SCAN skill_runs_after",
        "SCAN tasks_at_hand",
        // What marked dreams were made from.
        "SCAN b",
        "USE TEMP B-TREE FOR ORDER BY",
        "USE TEMP B-TREE FOR LAST TERM OF ORDER BY",
    ];
    support::assert_plans(&needed, &few).await;
}
