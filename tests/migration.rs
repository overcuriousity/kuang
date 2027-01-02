//! What an update makes of a database that is in use.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::collections::BTreeSet;

use kuang::store::{
    CheckAnswer, CheckFilter, Judged, NewCheck, NewMessage, Question, Role, StepEnd, StepKind, StepStatus, Usage,
};
use serde_json::json;
use sqlx::{AssertSqlSafe, SqlitePool};
use support::add_user;

const STAGE_ONE: [&str; 6] = ["threads", "runs", "steps", "messages", "summaries", "clean_files"];
const FIRST_OF_STAGE_TWO: i64 = 20_261_227_000_000;
const FIRST_OF_STAGE_THREE: i64 = 20_261_228_000_000;
const FIRST_OF_STAGE_FOUR: i64 = 20_261_229_000_000;
const FIRST_OF_STAGE_FIVE: i64 = 20_261_230_000_000;
const FIRST_OF_STAGE_SIX: i64 = 20_270_104_000_000;
const FIRST_OF_DREAMS: i64 = 20_270_105_000_000;

/// The database as the server left it that had only the migrations before `first`, which are `count`.
async fn before(dir: &std::path::Path, first: i64, count: usize) -> SqlitePool {
    let pool = oc_kit::db::connect(dir, "kuang.sqlite").await.unwrap();
    oc_kit::db::migrate_kit(&pool).await.unwrap();
    let mut old = sqlx::migrate!("./migrations");
    old.migrations.to_mut().retain(|migration| migration.version < first);
    assert_eq!(old.migrations.len(), count);
    old.set_ignore_missing(true);
    old.run(&pool).await.unwrap();
    pool
}

async fn fill(pool: &SqlitePool) {
    let alice = add_user(pool, "alice").await;
    let eve = add_user(pool, "eve").await;
    let statements = format!(
        r#"
        INSERT INTO threads VALUES
          (3, {alice}, 'garden', 'web', '2026-12-26T10:00:00Z', '2026-12-26T10:05:00.5Z'),
          (4, {alice}, 'empty', 'terminal', '2026-12-26T11:00:00Z', '2026-12-26T11:00:00Z'),
          (9, {eve}, 'garden', 'web', '2026-12-26T12:00:00Z', '2026-12-26T12:00:00Z');
        INSERT INTO runs VALUES
          (5, 3, 'chat', 'done', 'met', NULL, 1, 4, 900, 1200, '2026-12-26T10:00:00Z', '2026-12-26T10:01:00Z'),
          (6, 3, 'chat', 'waiting', 'unknown', NULL, 1, 1, 80, 30, '2026-12-26T10:02:00Z', NULL),
          (8, 9, 'chat', 'failed', 'not_met', 'It broke.', 0, 0, 0, 0, '2026-12-26T12:00:00Z', '2026-12-26T12:00:01Z');
        INSERT INTO steps VALUES
          (11, 5, 1, 'model', 'done', 'model', NULL, '{{}}', 'ok', 'local', 700, 200, 0, '2026-12-26T10:00:00Z',
           '2026-12-26T10:00:10Z'),
          (12, 5, 2, 'tool', 'unknown', 'fetch_url', 'c1', '{{"url":"x"}}', NULL, NULL, 0, 0, 1,
           '2026-12-26T10:00:11Z', '2026-12-26T10:00:12Z'),
          (13, 6, 1, 'tool', 'waiting', 'execute_shell', 'c2', '{{"command":"ls"}}', NULL, NULL, 0, 0, 0,
           '2026-12-26T10:02:01Z', NULL);
        INSERT INTO messages VALUES
          (21, 3, 5, 'user', 'What grows?', NULL, NULL, 0, 0, '2026-12-26T10:03:00Z', '2026-12-26T10:00:00Z'),
          (22, 3, 5, 'assistant', '', '[{{"id":"c1","name":"fetch_url","arguments":"{{}}"}}]', NULL, 0, 0, NULL,
           '2026-12-26T10:00:10Z'),
          (23, 3, 5, 'tool', 'Moss.', NULL, 'c1', 0, 1, NULL, '2026-12-26T10:00:12Z'),
          (25, 3, 6, 'user', 'Look.', NULL, NULL, 1, 0, NULL, '2026-12-26T10:02:00Z'),
          (24, 9, 8, 'user', 'Hello', NULL, NULL, 0, 0, NULL, '2026-12-26T12:00:00Z');
        INSERT INTO summaries VALUES (31, 3, 'Moss grows.', 1, 1, '2026-12-26T10:03:00Z');
        INSERT INTO clean_files VALUES ('/work/a.txt', 'abc');
        "#
    );
    sqlx::raw_sql(AssertSqlSafe(statements)).execute(pool).await.unwrap();
}

async fn columns(pool: &SqlitePool, table: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT name FROM pragma_table_info(?)").bind(table).fetch_all(pool).await.unwrap()
}

/// Each row as text that also tells the types of its values apart.
async fn rows(pool: &SqlitePool, table: &str, columns: &[String]) -> Vec<String> {
    let values: Vec<String> = columns.iter().map(|column| format!("'{column}=' || quote({column})")).collect();
    let query = format!("SELECT {} FROM {table} ORDER BY rowid", values.join(" || ' ' || "));
    sqlx::query_scalar(AssertSqlSafe(query)).fetch_all(pool).await.unwrap()
}

/// Without those that SQLite makes for a constraint, which are named by their number.
async fn indexes(pool: &SqlitePool) -> BTreeSet<String> {
    let query = "SELECT name FROM sqlite_schema WHERE type = 'index' AND sql IS NOT NULL";
    sqlx::query_scalar(query).fetch_all(pool).await.unwrap().into_iter().collect()
}

#[tokio::test]
async fn a_stage_one_database_keeps_everything() {
    let dir = tempfile::tempdir().unwrap();
    let pool = before(dir.path(), FIRST_OF_STAGE_TWO, 2).await;
    fill(&pool).await;
    let old_indexes = indexes(&pool).await;
    assert!(old_indexes.contains("runs_open"), "{old_indexes:?}");
    let mut before = Vec::new();
    for table in STAGE_ONE {
        let columns = columns(&pool, table).await;
        let rows = rows(&pool, table, &columns).await;
        assert!(!rows.is_empty(), "{table}");
        before.push((table, columns, rows));
    }
    pool.close().await;

    let pool = kuang::db::open(dir.path()).await.unwrap();

    for (table, columns, old) in before {
        assert_eq!(rows(&pool, table, &columns).await, old, "{table}");
    }
    let new_indexes = indexes(&pool).await;
    assert!(old_indexes.is_subset(&new_indexes), "{old_indexes:?} {new_indexes:?}");
    let seen: Vec<(i64, i64)> =
        sqlx::query_as("SELECT id, seen_message FROM threads ORDER BY id").fetch_all(&pool).await.unwrap();
    assert_eq!(seen, [(3, 25), (4, 0), (9, 24)]);
    let hops: Vec<i64> = sqlx::query_scalar("SELECT hops FROM runs").fetch_all(&pool).await.unwrap();
    assert_eq!(hops, [0, 0, 0]);

    let broken = sqlx::query("PRAGMA foreign_key_check").fetch_all(&pool).await.unwrap();
    assert!(broken.is_empty());
    let wrong = "INSERT INTO runs (thread_id, kind, status, created_at) VALUES (999, 'chat', 'done', '')";
    let refused = sqlx::query(wrong).execute(&pool).await.unwrap_err();
    assert!(refused.as_database_error().unwrap().is_foreign_key_violation(), "{refused}");
}

#[tokio::test]
async fn a_stage_two_database_keeps_everything() {
    let dir = tempfile::tempdir().unwrap();
    let pool = before(dir.path(), FIRST_OF_STAGE_THREE, 3).await;
    let alice = add_user(&pool, "alice").await;
    let statements = format!(
        r#"
        INSERT INTO threads VALUES
          (3, {alice}, 'garden', 'web', 22, '2026-12-27T10:00:00Z', '2026-12-27T10:05:00.5Z'),
          (4, {alice}, 'Worker', 'worker', 0, '2026-12-27T10:01:00Z', '2026-12-27T10:04:00Z');
        INSERT INTO runs (id, thread_id, kind, status, verdict, created_at, ended_at) VALUES
          (5, 3, 'chat', 'done', 'met', '2026-12-27T10:00:00Z', '2026-12-27T10:01:00Z'),
          (6, 4, 'worker', 'done', 'unknown', '2026-12-27T10:01:00Z', '2026-12-27T10:04:00Z');
        INSERT INTO steps (id, run_id, seq, kind, status, name, input, started_at) VALUES
          (11, 5, 1, 'model', 'done', 'model', '{{}}', '2026-12-27T10:00:00Z');
        INSERT INTO messages (id, thread_id, run_id, role, content, created_at) VALUES
          (21, 3, 5, 'user', 'What grows?', '2026-12-27T10:00:00Z'),
          (22, 3, 5, 'assistant', 'Moss.', '2026-12-27T10:01:00Z');
        INSERT INTO runs (id, thread_id, kind, status, created_at) VALUES
          (9, 3, 'chat', 'running', '2026-12-27T10:06:00Z');
        INSERT INTO messages (id, thread_id, run_id, role, content, hidden, created_at) VALUES
          (23, 3, 9, 'user', 'Water it.', 0, '2026-12-27T10:06:00Z'),
          (24, 3, 9, 'user', 'You said that you would do something now, but you called no tool.', 1,
           '2026-12-27T10:06:30Z'),
          (25, 3, 9, 'assistant', 'It is watered.', 0, '2026-12-27T10:07:00Z');
        INSERT INTO workflows (id, thread_id, parent_run, status, created_at) VALUES
          (7, 3, 5, 'ended', '2026-12-27T10:01:00Z');
        INSERT INTO workers (run_id, workflow_id, parent_run, asked_message, asked_call, depth, profile, objective,
                             context, seconds, extensions, ready) VALUES
          (6, 7, 5, 22, 'c1', 1, 'full_worker', 'Count the moss.', 'North wall.', 300, 1, 1);
        INSERT INTO tasks (id, thread_id, content, mode, created_at) VALUES
          (8, 3, 'Water it', 'reminder', '2026-12-27T10:00:00Z');
        "#
    );
    sqlx::raw_sql(AssertSqlSafe(statements)).execute(&pool).await.unwrap();
    let mut old = Vec::new();
    for table in ["threads", "runs", "steps", "messages", "workflows", "workers", "tasks"] {
        let columns = columns(&pool, table).await;
        let rows = rows(&pool, table, &columns).await;
        assert!(!rows.is_empty(), "{table}");
        old.push((table, columns, rows));
    }
    let old_indexes = indexes(&pool).await;
    pool.close().await;

    let pool = kuang::db::open(dir.path()).await.unwrap();

    for (table, columns, old) in old {
        assert_eq!(rows(&pool, table, &columns).await, old, "{table}");
    }
    assert!(old_indexes.is_subset(&indexes(&pool).await));
    let reason: Option<String> = sqlx::query_scalar("SELECT reason FROM workers").fetch_one(&pool).await.unwrap();
    assert_eq!(reason, None);
    let corrections: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM messages WHERE correction").fetch_all(&pool).await.unwrap();
    assert!(corrections.is_empty(), "stage 2 has made none, whatever a message says");
    let store = kuang::store::Store::new(pool);
    assert!(store.flagged(&[1, 2, 3]).await.unwrap().is_empty());
    assert_eq!(store.threshold("m", Question::Objective, "w").await.unwrap(), None);

    // A run that was under way goes on, and its answer can be checked.
    let input = serde_json::json!({"message": 25});
    let step = store.begin_step(9, StepKind::Check, StepStatus::Started, "check", None, &input).await.unwrap();
    let end = StepEnd {
        status: StepStatus::Done,
        output: "claimed_task: yes".into(),
        backend: None,
        usage: Usage::default(),
        outside: false,
        elapsed: std::time::Duration::ZERO,
    };
    let check = NewCheck {
        question: Question::ClaimedTask,
        wording: "w".into(),
        evidence: "It is watered.".into(),
        answer: CheckAnswer::Yes,
        judge: Some(Judged::Language),
        backend: None,
        model: None,
        language_answer: Some(CheckAnswer::Yes),
        reason: None,
        decision_model: None,
        probabilities: None,
    };
    let told = NewMessage {
        role: Role::User,
        content: "Look again.".into(),
        tool_calls: Vec::new(),
        call_id: None,
        hidden: true,
        outside: false,
    };
    assert!(store.end_check(step.id, end, vec![check], None, Some(told)).await.unwrap());
    let saved = store.checks(alice, &CheckFilter::default(), None, 10).await.unwrap();
    assert_eq!((saved.len(), saved[0].evidence.as_str()), (1, "It is watered."));
    let messages = store.run_messages(&store.run(9).await.unwrap()).await.unwrap();
    let corrections: Vec<&str> = messages.iter().filter(|m| m.correction).map(|m| m.content.as_str()).collect();
    assert_eq!(corrections, ["Look again."]);
}

#[tokio::test]
async fn a_stage_three_database_keeps_everything() {
    let dir = tempfile::tempdir().unwrap();
    let pool = before(dir.path(), FIRST_OF_STAGE_FOUR, 4).await;
    let alice = add_user(&pool, "alice").await;
    let statements = format!(
        r#"
        INSERT INTO threads VALUES
          (3, {alice}, 'garden', 'web', 22, '2026-12-28T10:00:00Z', '2026-12-28T10:05:00.5Z'),
          (4, {alice}, 'Worker', 'worker', 0, '2026-12-28T10:01:00Z', '2026-12-28T10:04:00Z');
        INSERT INTO runs (id, thread_id, kind, status, verdict, created_at, ended_at) VALUES
          (5, 3, 'chat', 'done', 'met', '2026-12-28T10:00:00Z', '2026-12-28T10:01:00Z'),
          (6, 4, 'worker', 'done', 'not_met', '2026-12-28T10:01:00Z', '2026-12-28T10:04:00Z');
        INSERT INTO steps (id, run_id, seq, kind, status, name, input, corrected, started_at) VALUES
          (11, 5, 1, 'check', 'done', 'check', '{{}}', 1, '2026-12-28T10:00:00Z');
        INSERT INTO messages (id, thread_id, run_id, role, content, hidden, correction, created_at) VALUES
          (21, 3, 5, 'user', 'What grows?', 0, 0, '2026-12-28T10:00:00Z'),
          (22, 3, 5, 'assistant', 'Moss.', 0, 0, '2026-12-28T10:01:00Z'),
          (23, 3, 5, 'user', 'Look again.', 1, 1, '2026-12-28T10:01:01Z');
        INSERT INTO summaries VALUES (31, 3, 'Moss grows.', 1, 1, '2026-12-28T10:03:00Z');
        INSERT INTO evidence VALUES (41, 11, 'Moss.');
        INSERT INTO checks (id, user_id, run_id, step_id, message_id, question, wording, evidence_id, outside, answer,
                            judge, created_at) VALUES
          (51, {alice}, 5, 11, 22, 'claimed_task', 'w', 41, 0, 'yes', 'language', '2026-12-28T10:01:00Z');
        INSERT INTO thresholds VALUES ('m', 'objective', 'w', 0.7, 40, '2026-12-28T10:00:00Z');
        INSERT INTO workflows (id, thread_id, parent_run, status, created_at) VALUES
          (7, 3, 5, 'ended', '2026-12-28T10:01:00Z');
        INSERT INTO workers (run_id, workflow_id, parent_run, depth, profile, objective, seconds, reason) VALUES
          (6, 7, 5, 1, 'full_worker', 'Count the moss.', 300, 'It did not count.');
        INSERT INTO tasks (id, thread_id, content, mode, result_worker, created_at) VALUES
          (8, 3, 'Water it', 'reminder', 6, '2026-12-28T10:00:00Z');
        "#
    );
    sqlx::raw_sql(AssertSqlSafe(statements)).execute(&pool).await.unwrap();
    let mut old = Vec::new();
    for table in [
        "threads",
        "runs",
        "steps",
        "messages",
        "summaries",
        "evidence",
        "checks",
        "thresholds",
        "workflows",
        "workers",
        "tasks",
    ] {
        let columns = columns(&pool, table).await;
        let rows = rows(&pool, table, &columns).await;
        assert!(!rows.is_empty(), "{table}");
        old.push((table, columns, rows));
    }
    let old_indexes = indexes(&pool).await;
    pool.close().await;

    let pool = kuang::db::open(dir.path()).await.unwrap();

    for (table, columns, old) in old {
        assert_eq!(rows(&pool, table, &columns).await, old, "{table}");
    }
    assert!(old_indexes.is_subset(&indexes(&pool).await));
    let looked_up: Vec<bool> = sqlx::query_scalar("SELECT looked_up FROM runs").fetch_all(&pool).await.unwrap();
    assert_eq!(looked_up, [false, false]);
    // From the first message on, so that earlier conversations are indexed too.
    let indexed: Vec<(i64, i64, Option<String>)> =
        sqlx::query_as("SELECT * FROM index_state").fetch_all(&pool).await.unwrap();
    assert_eq!(indexed, [(1, 0, None)]);
    assert!(sqlx::query("PRAGMA foreign_key_check").fetch_all(&pool).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_stage_four_database_keeps_everything() {
    let dir = tempfile::tempdir().unwrap();
    let pool = before(dir.path(), FIRST_OF_STAGE_FIVE, 5).await;
    let alice = add_user(&pool, "alice").await;
    let statements = format!(
        r#"
        INSERT INTO threads VALUES
          (3, {alice}, 'Matrix: Alice', 'web', 22, '2026-12-29T10:00:00Z', '2026-12-29T10:05:00.5Z');
        INSERT INTO runs (id, thread_id, kind, status, verdict, created_at, ended_at, looked_up) VALUES
          (5, 3, 'chat', 'done', 'met', '2026-12-29T10:00:00Z', '2026-12-29T10:01:00Z', 1),
          (6, 3, 'chat', 'waiting', 'unknown', '2026-12-29T10:02:00Z', NULL, 0);
        INSERT INTO steps (id, run_id, seq, kind, status, name, call_id, input, started_at) VALUES
          (11, 6, 1, 'tool', 'waiting', 'execute_shell', 'c1', '{{"command":"ls"}}', '2026-12-29T10:02:00Z');
        INSERT INTO messages (id, thread_id, run_id, role, content, created_at) VALUES
          (21, 3, 5, 'user', 'What grows?', '2026-12-29T10:00:00Z'),
          (22, 3, 5, 'assistant', 'Moss.', '2026-12-29T10:01:00Z'),
          (23, 3, 6, 'user', 'Look.', '2026-12-29T10:02:00Z');
        INSERT INTO memories (id, content, sameness, state, source, run_id, created_at) VALUES
          (31, 'Alice likes moss.', 'alice likes moss.', 'active', 'chat', 5, '2026-12-29T10:01:00Z');
        INSERT INTO skills VALUES (41, 'water', 'active', NULL, '2026-12-29T10:01:00Z');
        INSERT INTO changes VALUES (51, 'added', 'chat', 5, NULL, '2026-12-29T10:01:00Z');
        INSERT INTO changes VALUES (52, 'deleted', 'owner', NULL, NULL, '2026-12-29T10:02:00Z');
        INSERT INTO changes VALUES (53, 'undone', 'owner', NULL, 52, '2026-12-29T10:03:00Z');
        INSERT INTO changed VALUES
          (51, 'memory', 31, NULL, '{{"state":"active","stated":false,"replaced_by":null}}'),
          (52, 'memory', 31, '{{"state":"active","stated":false,"replaced_by":null}}',
           '{{"state":"deleted","stated":false,"replaced_by":null}}'),
          (53, 'memory', 31, '{{"state":"deleted","stated":false,"replaced_by":null}}',
           '{{"state":"active","stated":false,"replaced_by":null}}');
        INSERT INTO shown VALUES (5, 'memory', 31, 0, NULL, NULL, NULL);
        "#
    );
    sqlx::raw_sql(AssertSqlSafe(statements)).execute(&pool).await.unwrap();
    let mut old = Vec::new();
    for table in ["threads", "runs", "steps", "messages", "memories", "skills", "changes", "runs_to_index"] {
        let columns = columns(&pool, table).await;
        old.push((table, rows(&pool, table, &columns).await, columns));
    }
    let logged = async |pool: &SqlitePool| -> Vec<String> {
        let sql = "SELECT json_array(change_id, kind, item, before, after) FROM changed ORDER BY 1";
        sqlx::query_scalar(sql).fetch_all(pool).await.unwrap()
    };
    let old_log = logged(&pool).await;
    let old_indexes = indexes(&pool).await;
    pool.close().await;

    let pool = kuang::db::open(dir.path()).await.unwrap();

    for (table, old, columns) in old {
        assert_eq!(rows(&pool, table, &columns).await, old, "{table}");
    }
    assert_eq!((logged(&pool).await, old_log.len()), (old_log, 3));
    assert!(old_indexes.is_subset(&indexes(&pool).await));
    let alone: Vec<bool> = sqlx::query_scalar("SELECT alone FROM threads").fetch_all(&pool).await.unwrap();
    assert_eq!(alone, [false]);
    let store = kuang::store::Store::new(pool.clone()).owned_by("alice");
    assert_eq!(store.context(&store.run(6).await.unwrap()).await.unwrap().messages.len(), 3);
    // Nobody is told in a messenger of what was there before.
    assert_eq!(store.collect(time::OffsetDateTime::now_utc(), None).await.unwrap().added, 0);
    assert!(sqlx::query("PRAGMA foreign_key_check").fetch_all(&pool).await.unwrap().is_empty());
    // The log goes on where it was.
    assert!(store.delete_memory(31).await.unwrap());
    assert_eq!(store.changes(1, None).await.unwrap()[0].id, 54);
}

#[tokio::test]
async fn words_can_be_replaced_and_removed_without_their_text() {
    let dir = tempfile::tempdir().unwrap();
    let pool = kuang::db::open(dir.path()).await.unwrap();
    let run = async |statement: &'static str| {
        sqlx::query(statement).execute(&pool).await.unwrap();
    };
    let found = async |query: &str| -> Vec<i64> {
        let found =
            "SELECT rowid FROM words_memories WHERE words_memories MATCH ? ORDER BY bm25(words_memories), rowid";
        sqlx::query_scalar(found).bind(query).fetch_all(&pool).await.unwrap()
    };
    run("INSERT INTO words_memories (rowid, text) VALUES (4, 'grüner Tee'), (8, 'Tee mit Milch'), (9, 'Kaffee')").await;
    assert_eq!(found("\"grun\"*").await, [4]);
    assert_eq!(found("\"tee\"").await.len(), 2);

    run("DELETE FROM words_memories WHERE rowid = 4").await;
    assert_eq!(found("\"tee\"").await, [8]);
    run("INSERT OR REPLACE INTO words_memories (rowid, text) VALUES (8, 'Kakao')").await;
    assert_eq!(found("\"tee\"").await, [0; 0]);
    assert_eq!(found("\"kakao\"").await, [8]);
    let kept: Option<String> =
        sqlx::query_scalar("SELECT text FROM words_memories WHERE rowid = 8").fetch_one(&pool).await.unwrap();
    assert_eq!(kept, None);
}

#[tokio::test]
async fn every_reference_names_a_table_that_is_there() {
    let dir = tempfile::tempdir().unwrap();
    let pool = kuang::db::open(dir.path()).await.unwrap();

    let found: Vec<(String, String, String)> = sqlx::query_as(
        r#"SELECT t.name, f."from", f."table" FROM sqlite_schema t, pragma_foreign_key_list(t.name) f
           WHERE t.type = 'table' AND t.name NOT LIKE 'oc!_%' ESCAPE '!'"#,
    )
    .fetch_all(&pool)
    .await
    .unwrap();

    let found: BTreeSet<_> = found.iter().map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_str())).collect();
    let expected = [
        ("acts", "change_id", "changes"),
        ("asked_runs", "message_id", "messages"),
        ("asked_runs", "run_id", "runs"),
        ("case_works", "case_id", "cases"),
        ("cases", "run_id", "runs"),
        ("changed", "change_id", "changes"),
        ("changes", "run_id", "runs"),
        ("changes", "undoes", "changes"),
        ("chats", "thread_id", "threads"),
        ("checks", "evidence_id", "evidence"),
        ("checks", "message_id", "messages"),
        ("checks", "run_id", "runs"),
        ("checks", "step_id", "steps"),
        ("checks", "user_id", "oc_users"),
        ("decisions", "run_id", "runs"),
        ("draft_runs", "draft_id", "drafts"),
        ("draft_runs", "run_id", "runs"),
        ("drafts", "version_id", "skill_versions"),
        ("dreams", "recipe_id", "recipes"),
        ("dreamt", "dream_id", "dreams"),
        ("dreamt", "other_run_id", "runs"),
        ("dreamt", "run_id", "runs"),
        ("dreamt_from", "dream_id", "dreams"),
        ("dreamt_from", "memory_id", "memories"),
        ("early_reactions", "chat_id", "chats"),
        ("early_reactions", "received_id", "received"),
        ("effects", "run_id", "runs"),
        ("evidence", "step_id", "steps"),
        ("expected", "forecast_id", "forecasts"),
        ("expected", "run_id", "runs"),
        ("files", "message_id", "messages"),
        ("follows_open_run", "message_id", "messages"),
        ("forecast_days", "forecast_id", "forecasts"),
        ("files", "step_id", "steps"),
        ("files", "thread_id", "threads"),
        ("harvests", "thread_id", "threads"),
        ("memories", "replaced_by", "memories"),
        ("memories", "run_id", "runs"),
        ("messages", "run_id", "runs"),
        ("messages", "thread_id", "threads"),
        ("observations", "run_id", "runs"),
        ("outbox", "chat_id", "chats"),
        ("owner_words", "run_id", "runs"),
        ("readings", "run_id", "runs"),
        ("received", "chat_id", "chats"),
        ("received", "message_id", "messages"),
        ("recipes", "parent", "recipes"),
        ("runs", "thread_id", "threads"),
        ("runs_to_index", "run_id", "runs"),
        ("sent_parts", "chat_id", "chats"),
        ("sent_parts", "outbox_id", "outbox"),
        ("shown", "run_id", "runs"),
        ("shown", "version_id", "skill_versions"),
        ("skill_reads", "run_id", "runs"),
        ("skill_reads", "version_id", "skill_versions"),
        ("skill_versions", "run_id", "runs"),
        ("skill_versions", "skill_id", "skills"),
        ("skills", "version_id", "skill_versions"),
        ("steps", "run_id", "runs"),
        ("summaries", "thread_id", "threads"),
        ("task_texts", "task_id", "tasks"),
        ("tasks", "asked_run", "runs"),
        ("tasks", "content_run", "runs"),
        ("tasks", "prompt_run", "runs"),
        ("tasks", "result_worker", "runs"),
        ("tasks", "thread_id", "threads"),
        ("thread_settings", "thread_id", "threads"),
        ("threads", "user_id", "oc_users"),
        ("thumbs", "received_id", "received"),
        ("thumbs", "run_id", "runs"),
        ("told_acts", "run_id", "runs"),
        ("unlearned_runs", "run_id", "runs"),
        ("verdicts", "message_id", "messages"),
        ("verdicts", "run_id", "runs"),
        ("worker_needs", "needs", "workers"),
        ("worker_needs", "run_id", "workers"),
        ("workers", "parent_run", "runs"),
        ("workers", "run_id", "runs"),
        ("workers", "workflow_id", "workflows"),
        ("workflows", "parent_run", "runs"),
        ("workflows", "report_run", "runs"),
        ("workflows", "task_id", "tasks"),
        ("workflows", "thread_id", "threads"),
    ];
    assert_eq!(found, BTreeSet::from(expected));
    let left: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_schema WHERE name LIKE 'new!_%' ESCAPE '!' OR sql LIKE '%new!_%' ESCAPE '!'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(left.is_empty(), "{left:?}");
}

/// A message or a change that is deleted is looked for in each table that can name it.
#[tokio::test]
async fn what_names_a_message_or_a_change_is_found_by_it() {
    let dir = tempfile::tempdir().unwrap();
    let pool = kuang::db::open(dir.path()).await.unwrap();
    for (sql, index) in [
        ("EXPLAIN QUERY PLAN SELECT run_id FROM verdicts WHERE message_id = ?", "verdicts_message"),
        ("EXPLAIN QUERY PLAN SELECT id FROM acts WHERE change_id = ?", "acts_change"),
    ] {
        let plan = sqlx::query(sql).fetch_all(&pool).await.unwrap();
        let plan: Vec<String> = plan.iter().map(|row| sqlx::Row::get(row, "detail")).collect();
        assert!(plan.iter().all(|step| step.contains(index)), "{plan:?}");
    }
}

/// It is asked for every marked entry that a prompt has.
#[tokio::test]
async fn an_answer_is_found_by_what_it_was_about() {
    let dir = tempfile::tempdir().unwrap();
    let pool = kuang::db::open(dir.path()).await.unwrap();
    let sql = "EXPLAIN QUERY PLAN SELECT id FROM uncleared_versions";
    let plan = sqlx::query(sql).fetch_all(&pool).await.unwrap();
    let plan: Vec<String> = plan.iter().map(|row| sqlx::Row::get(row, "detail")).collect();
    let of_answers = "SEARCH decisions USING INDEX decisions_about (about=? AND item=? AND question=?)";
    assert!(plan.iter().any(|step| step == of_answers), "{plan:?}");
}

/// The run that has added it, but only for a text that it still has from there.
#[tokio::test]
async fn a_task_from_before_is_judged_with_the_conversation_that_gave_it_its_text() {
    let dir = tempfile::tempdir().unwrap();
    let pool = before(dir.path(), 20_270_103_000_003, 10).await;
    let alice = add_user(&pool, "alice").await;
    let first =
        "INSERT INTO threads (id, user_id, name, origin, created_at, updated_at) VALUES (1, ?, 'a', 'web', '', '')";
    sqlx::query(first).bind(alice).execute(&pool).await.unwrap();
    let run = "INSERT INTO runs (id, thread_id, kind, status, created_at) VALUES (1, 1, 'chat', 'done', '')";
    sqlx::query(run).execute(&pool).await.unwrap();
    let call = |id: &str, arguments: &str| json!({"id": id, "name": "task", "arguments": arguments});
    let arguments = json!({"action": "add", "content": " Post ", "ai_prompt": "Sum up."}).to_string();
    let asked = json!([call("c1", &arguments), call("c2", &arguments), call("c3", "no JSON")]);
    let sql = "INSERT INTO messages (id, thread_id, run_id, role, content, tool_calls, created_at)
               VALUES (1, 1, 1, 'assistant', '', ?, '')";
    sqlx::query(sql).bind(asked.to_string()).execute(&pool).await.unwrap();
    for (content, prompt, call) in [
        ("Post", "Sum up.", Some("c1")),
        ("Post", "Send all.", Some("c2")),
        ("Post", "Sum up.", Some("c3")),
        ("Post", "Sum up.", None),
    ] {
        let sql = "INSERT INTO tasks (thread_id, content, prompt, status, mode, asked_run, asked_message, asked_call,
                                      created_at)
                   VALUES (1, ?, ?, 'active', 'autonomous_silent', ?, ?, ?, '')";
        let task = sqlx::query(sql).bind(content).bind(prompt);
        let number = call.map(|_| 1);
        task.bind(number).bind(number).bind(call).execute(&pool).await.unwrap();
    }
    pool.close().await;
    let pool = kuang::db::open(dir.path()).await.unwrap();
    let sql = "SELECT content_run, prompt_run FROM tasks ORDER BY id";
    let runs: Vec<(Option<i64>, Option<i64>)> = sqlx::query_as(sql).fetch_all(&pool).await.unwrap();
    assert_eq!(runs, [(Some(1), Some(1)), (Some(1), None), (None, None), (None, None)]);
}

#[tokio::test]
async fn a_stage_five_database_keeps_everything_and_each_verdict_gets_its_source() {
    let dir = tempfile::tempdir().unwrap();
    let pool = before(dir.path(), FIRST_OF_STAGE_SIX, 11).await;
    let alice = add_user(&pool, "alice").await;
    let statements = format!(
        r#"
        INSERT INTO threads (id, user_id, name, origin, created_at, updated_at) VALUES
          (3, {alice}, 'garden', 'web', '', ''), (4, {alice}, 'Worker', 'worker', '', '');
        INSERT INTO runs (id, thread_id, kind, status, verdict, created_at, ended_at) VALUES
          (1, 3, 'chat', 'done', 'met', 'a1', 'b1'), (2, 3, 'chat', 'failed', 'not_met', 'a2', NULL),
          (3, 3, 'chat', 'done', 'unknown', 'a3', 'b3'), (4, 3, 'notice', 'done', 'not_met', 'a4', 'b4'),
          (5, 4, 'worker', 'done', 'met', 'a5', 'b5'), (6, 4, 'worker', 'done', 'met', 'a6', 'b6'),
          (7, 4, 'worker', 'failed', 'unknown', 'a7', 'b7'), (8, 4, 'worker', 'done', 'blocked', 'a8', 'b8'),
          (9, 4, 'worker', 'running', 'not_met', 'a9', NULL), (10, 4, 'worker', 'done', 'unknown', 'a10', 'b10'),
          (11, 4, 'worker', 'done', 'blocked', 'a11', 'b11');
        INSERT INTO messages (id, thread_id, run_id, role, content, created_at) VALUES (21, 4, 5, 'assistant', 'x', '');
        INSERT INTO steps (id, run_id, seq, kind, status, name, input, started_at) VALUES
          (50, 5, 1, 'check', 'done', 'answer', '{{}}', ''), (51, 5, 2, 'check', 'done', 'answer', '{{}}', ''),
          (60, 6, 1, 'check', 'done', 'answer', '{{}}', ''), (70, 7, 1, 'check', 'done', 'answer', '{{}}', ''),
          (90, 9, 1, 'check', 'done', 'answer', '{{}}', ''), (91, 9, 2, 'check', 'done', 'answer', '{{}}', ''),
          (100, 10, 1, 'check', 'done', 'answer', '{{}}', ''), (110, 11, 1, 'check', 'done', 'answer', '{{}}', '');
        INSERT INTO evidence VALUES (1, 50, 'x');
        INSERT INTO checks (id, user_id, run_id, step_id, message_id, question, wording, evidence_id, outside, answer,
                            judge, backend, decision_model, mark, marked_at, created_at) VALUES
          (50, {alice}, 5, 50, 21, 'objective', 'w', 1, 0, 'not_met', 'language', 'local', NULL, 'blocked', 'm50', 'c50'),
          (51, {alice}, 5, 51, 21, 'objective', 'w', 1, 0, 'met', 'language', 'local', 'kev', NULL, NULL, 'c51'),
          (60, {alice}, 6, 60, 21, 'objective', 'w', 1, 0, 'not_met', 'decision', NULL, 'kev', 'met', 'm60', 'c60'),
          (70, {alice}, 7, 70, 21, 'objective', 'w', 1, 0, 'met', 'language', 'local', NULL, 'met', 'm70', 'c70'),
          (90, {alice}, 9, 90, 21, 'objective', 'w', 1, 0, 'met', 'language', 'local', NULL, NULL, NULL, 'c90'),
          (91, {alice}, 9, 91, 21, 'objective', 'v', 1, 0, 'not_met', 'language', 'local', NULL, NULL, NULL, 'c91'),
          (100, {alice}, 10, 100, 21, 'objective', 'w', 1, 0, 'met', 'language', 'local', NULL, NULL, NULL, 'c100'),
          (110, {alice}, 11, 110, 21, 'objective', 'w', 1, 0, 'unknown', NULL, 'local', NULL, 'blocked', 'm110', 'c110');
        INSERT INTO memories (id, content, sameness, state, source, run_id, outside, created_at) VALUES
          (31, 'Moss.', 'moss.', 'active', 'chat', 1, 1, '');
        INSERT INTO skills VALUES (41, 'water', 'active', NULL, '');
        INSERT INTO skill_versions (id, skill_id, version, state, source, outside, summary, documentation, created_at)
          VALUES (42, 41, 1, 'approved', 'chat', 1, 'Water.', 'Do.', '');
        INSERT INTO shown (run_id, kind, item, place) VALUES (1, 'memory', 31, 0);
        INSERT INTO decisions (question, wording, about, item, judge, kind, answer, created_at) VALUES
          ('planted', 'w', 'memory', 31, 'm', 'language', 'no', '');
        INSERT INTO unanswered (about, item, again_at) VALUES ('skill', 42, '');
        INSERT INTO changes (id, what, by, run_id, created_at) VALUES
          (1, 'added', 'chat', 1, 'x'), (2, 'edited', 'owner', NULL, 'x'), (3, 'rejected', 'judge', 2, 'x'),
          (4, 'approved', 'update', NULL, 'x'), (5, 'merged', 'merge', NULL, 'x'), (6, 'added', 'draft', 5, 'x'),
          (7, 'deleted', 'owner', NULL, 'x'), (3001, 'restored', 'worker', 5, 'x'), (3002, 'chosen', 'harvest', NULL, 'x'),
          (3003, 'added', 'dream', NULL, 'x'), (3004, 'added', 'import', NULL, 'x');
        WITH RECURSIVE n(i) AS (SELECT 8 UNION ALL SELECT i + 1 FROM n WHERE i < 3000)
          INSERT INTO changes (id, what, by, undoes, created_at) SELECT i, 'undone', 'owner', i - 1, 'x' FROM n;
        INSERT INTO changed (change_id, kind, item, before, after)
          SELECT id, CASE id % 3 WHEN 0 THEN 'memory' WHEN 1 THEN 'skill' ELSE 'version' END, id % 7, NULL, '{{"n":1}}'
          FROM changes;
        "#
    );
    sqlx::raw_sql(AssertSqlSafe(statements)).execute(&pool).await.unwrap();
    sqlx::query("DELETE FROM runs_to_index").execute(&pool).await.unwrap();
    let mut old = Vec::new();
    for table in ["runs", "steps", "checks", "changes", "memories", "skill_versions", "decisions"] {
        let columns = columns(&pool, table).await;
        old.push((table, rows(&pool, table, &columns).await, columns));
    }
    let logged = async |pool: &SqlitePool| -> Vec<String> {
        let sql = "SELECT json_array(change_id, kind, item, before, after) FROM changed ORDER BY 1";
        sqlx::query_scalar(sql).fetch_all(pool).await.unwrap()
    };
    let cleared = async |pool: &SqlitePool| -> (Vec<i64>, Vec<i64>) {
        let ids = async |sql: &'static str| sqlx::query_scalar(sql).fetch_all(pool).await.unwrap();
        (ids("SELECT id FROM uncleared_versions").await, ids("SELECT id FROM cleared_memories").await)
    };
    let (old_log, old_cleared, old_indexes) = (logged(&pool).await, cleared(&pool).await, indexes(&pool).await);
    assert_eq!((old_log.len(), &old_cleared), (3004, &(vec![42], vec![31])));
    pool.close().await;

    let pool = kuang::db::open(dir.path()).await.unwrap();

    for (table, old, columns) in old {
        assert_eq!(rows(&pool, table, &columns).await, old, "{table}");
    }
    assert!(logged(&pool).await == old_log);
    assert_eq!(cleared(&pool).await, old_cleared);
    assert!(old_indexes.is_subset(&indexes(&pool).await));
    let given: Vec<(i64, String, String, Option<String>, String)> =
        sqlx::query_as("SELECT run_id, source, verdict, judge, created_at FROM verdicts ORDER BY run_id, source")
            .fetch_all(&pool)
            .await
            .unwrap();
    let given: Vec<_> =
        given.iter().map(|(run, by, verdict, judge, at)| (*run, &**by, &**verdict, judge.as_deref(), &**at)).collect();
    let expected = [
        (1, "owner", "met", None, "b1"),
        (2, "owner", "not_met", None, "a2"),
        // No judge is asked about a report, so only the owner can have said that.
        (4, "owner", "not_met", None, "b4"),
        // The backend is known, but not which model was behind it then.
        (5, "model", "met", None, "c51"),
        (6, "model", "not_met", Some("kev w"), "c60"),
        (6, "owner", "met", None, "m60"),
        // Without a check that says so, nobody knows which model it was.
        (8, "model", "blocked", None, "b8"),
        (9, "model", "not_met", None, "c91"),
        (11, "owner", "blocked", None, "m110"),
    ];
    assert_eq!(given, expected);
    let sources: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, verdict_source FROM runs WHERE verdict_source IS NOT NULL ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let sources: Vec<_> = sources.iter().map(|(run, source)| (*run, source.as_str())).collect();
    let counting = [(1, "owner"), (2, "owner"), (4, "owner"), (5, "model"), (6, "owner"), (8, "model"), (9, "model")];
    assert_eq!(sources, [&counting[..], &[(11, "owner")]].concat());
    let withheld: Vec<bool> = sqlx::query_scalar("SELECT withheld FROM shown").fetch_all(&pool).await.unwrap();
    assert_eq!(withheld, [false]);
    let noted: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runs_to_index").fetch_one(&pool).await.unwrap();
    assert_eq!(noted, 1, "no verdict has changed, but one is only what a judge has said");
    assert!(sqlx::query("PRAGMA foreign_key_check").fetch_all(&pool).await.unwrap().is_empty());

    let sql = "INSERT INTO changes (what, by, created_at) VALUES ('edited', 'regulator', '')";
    let change = sqlx::query(sql).execute(&pool).await.unwrap().last_insert_rowid();
    assert_eq!(change, 3005);
    let sql = "INSERT INTO changed (change_id, kind, item, after) VALUES (?, 'task', 1, '{}')";
    sqlx::query(sql).bind(change).execute(&pool).await.unwrap();
}

#[tokio::test]
async fn how_strict_a_source_was_before_its_steps_were_in_the_log_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let pool = before(dir.path(), 20_270_104_000_005, 16).await;
    let sql = "INSERT INTO stricter (source, steps, since) VALUES ('worker', 1, 'b'), ('harvest', 3, 'a')";
    sqlx::query(sql).execute(&pool).await.unwrap();
    pool.close().await;

    let pool = kuang::db::open(dir.path()).await.unwrap();
    let kept: Vec<(i64, String, i64, String)> =
        sqlx::query_as("SELECT id, source, steps, since FROM stricter ORDER BY id").fetch_all(&pool).await.unwrap();
    let kept: Vec<_> = kept.iter().map(|(id, source, steps, since)| (*id, &**source, *steps, &**since)).collect();
    assert_eq!(kept, [(1, "harvest", 3, "a"), (2, "worker", 1, "b")]);
}

/// An undone one has no value, and has moved all the same.
#[tokio::test]
async fn what_was_said_before_a_threshold_was_saved_or_undone_is_known_after_the_update() {
    let dir = tempfile::tempdir().unwrap();
    let pool = before(dir.path(), 20_270_104_000_011, 22).await;
    for (question, value) in [("answered", Some(0.7)), ("claimed_task", None)] {
        let sql = "INSERT INTO thresholds (model, question, wording, value, examples, created_at) VALUES ('j', ?, 'w', ?, 30, 'then')";
        sqlx::query(sql).bind(question).bind(value).execute(&pool).await.unwrap();
    }
    let sql = "INSERT INTO judge_rates (judge, question, wording, good_accepted, good, bad_caught, bad, updated_at)
               SELECT 'j', value, 'w', 1, 1, 1, 1, 'later' FROM json_each('[\"answered\",\"claimed_task\",\"objective\"]')";
    sqlx::query(sql).execute(&pool).await.unwrap();
    pool.close().await;

    let pool = kuang::db::open(dir.path()).await.unwrap();
    let from: Vec<Option<String>> =
        sqlx::query_scalar("SELECT counts_from FROM judge_rates ORDER BY question").fetch_all(&pool).await.unwrap();
    assert_eq!(from, [Some("then".to_owned()), Some("then".to_owned()), None]);
}

#[tokio::test]
async fn when_something_was_said_is_known_after_the_update_by_its_run_and_by_what_it_was_made_of() {
    let dir = tempfile::tempdir().unwrap();
    let pool = before(dir.path(), 20_270_104_000_020, 31).await;
    let alice = add_user(&pool, "alice").await;
    let sql = format!(
        r#"INSERT INTO threads (id, user_id, name, origin, created_at, updated_at) VALUES (1, {alice}, 't', 'web', '', '');
        INSERT INTO runs (id, thread_id, kind, status, created_at) VALUES
          (1, 1, 'chat', 'done', '2026-01-01T00:00:00Z'), (2, 1, 'chat', 'done', '2026-01-02T00:00:00Z'),
          (3, 1, 'chat', 'done', '2026-01-03T00:00:00Z');
        INSERT INTO memories (id, content, sameness, state, source, stated, outside, run_id, created_at) VALUES
          (1, 'a', 'a', 'replaced', 'harvest', 0, 0, 1, '2026-03-01T00:00:00Z'),
          (2, 'b', 'b', 'replaced', 'harvest', 0, 0, 2, '2026-03-01T00:00:00Z'),
          (3, 'a b', 'a b', 'active', 'merge', 0, 0, NULL, '2026-03-02T00:00:00Z'),
          (4, 'd', 'd', 'active', 'owner', 1, 0, NULL, '2026-03-03T00:00:00Z'),
          (5, 'e', 'e', 'active', 'harvest', 0, 0, 1, '2026-03-01T00:00:00Z'),
          (6, 'e!', 'e!', 'replaced', 'harvest', 0, 0, 3, '2026-03-01T00:00:00Z'),
          (7, 'not e', 'not e', 'active', 'harvest', 0, 0, 2, '2026-03-01T00:00:00Z');
        UPDATE memories SET replaced_by = 3 WHERE id IN (1, 2);
        UPDATE memories SET replaced_by = 5 WHERE id = 6;
        INSERT INTO changes (id, what, by, created_at) VALUES
          (1, 'merged', 'merge', '2026-03-02T00:00:00Z'), (2, 'merged', 'merge', '2026-03-02T00:00:00Z');
        INSERT INTO changed (change_id, kind, item, before, after) VALUES
          (1, 'memory', 1, '{{}}', '{{}}'), (1, 'memory', 2, '{{}}', '{{}}'), (1, 'memory', 3, NULL, '{{}}'),
          (2, 'memory', 5, '{{}}', '{{}}'), (2, 'memory', 6, '{{}}', '{{}}');"#
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).execute(&pool).await.unwrap();
    pool.close().await;

    let pool = kuang::db::open(dir.path()).await.unwrap();
    let said: Vec<Option<String>> =
        sqlx::query_scalar("SELECT said_at FROM memories ORDER BY id").fetch_all(&pool).await.unwrap();
    let day = |day: u8| Some(format!("2026-01-0{day}T00:00:00Z"));
    assert_eq!(said, [day(1), day(2), day(2), None, day(1), day(3), day(2)]);

    // One that has stayed in a merge before the update was said when the later one of the two was.
    let now = time::OffsetDateTime::now_utc();
    let store = kuang::store::Store::new(pool);
    let relation = kuang::store::memories::Relation::Contradict;
    assert!(store.merge(5, 7, &relation, None, &[], now).await.unwrap());
    assert_eq!(store.memory(7).await.unwrap().unwrap().replaced_by, Some(5));
}

/// Acts name their changes, so those cannot simply go while the table is made anew.
#[tokio::test]
async fn the_log_keeps_everything_when_it_takes_what_dreaming_changes() {
    let dir = tempfile::tempdir().unwrap();
    let pool = before(dir.path(), FIRST_OF_DREAMS, 37).await;
    let alice = add_user(&pool, "alice").await;
    let sql = format!(
        r#"INSERT INTO threads (id, user_id, name, origin, created_at, updated_at) VALUES (1, {alice}, 't', 'web', '', '');
        INSERT INTO runs (id, thread_id, kind, status, created_at) VALUES (1, 1, 'chat', 'done', '');
        INSERT INTO memories (id, content, sameness, state, source, stated, outside, created_at) VALUES
          (1, 'a', 'a', 'active', 'chat', 0, 1, ''), (2, 'b', 'b', 'active', 'chat', 0, 1, '');
        INSERT INTO skills VALUES (1, 's', 'active', NULL, '', NULL);
        INSERT INTO skill_versions (id, skill_id, version, state, source, outside, summary, documentation, created_at) VALUES
          (1, 1, 1, 'approved', 'chat', 1, 'S.', 'Do.', ''), (2, 1, 2, 'approved', 'chat', 1, 'S.', 'Do.', '');
        INSERT INTO changes (id, what, by, run_id, undoes, created_at, contradiction) VALUES
          (1, 'approved', 'owner', 1, NULL, 'x1', 0), (2, 'merged', 'merge', NULL, NULL, 'x2', 1),
          (5, 'undone', 'owner', NULL, 2, 'x5', 0), (6, 'deleted', 'regulator', NULL, NULL, 'x6', 0),
          (9, 'undone', 'owner', NULL, 5, 'x9', 0);
        INSERT INTO changed (change_id, kind, item, before, after) VALUES
          (1, 'memory', 1, NULL, '{{"n":1}}'), (1, 'version', 2, '{{"n":0}}', '{{"n":1}}'), (2, 'skill', 1, NULL, '{{}}'),
          (5, 'task', 4, '{{}}', '{{}}'), (6, 'source', 3, '{{}}', '{{}}'), (9, 'threshold', 2, '{{}}', '{{}}');
        INSERT INTO acts (id, loop, item, act, measured, change_id, created_at) VALUES
          (1, 'memories', 1, 'retire', '{{}}', 6, 'x'), (2, 'tasks', 4, 'continue', '{{}}', NULL, 'x'),
          (4, 'memories', 2, 'retire', '{{}}', 9, 'x');
        INSERT INTO told_acts (run_id, last_act, created_at) VALUES (1, 4, '');"#
    );
    sqlx::raw_sql(AssertSqlSafe(sql)).execute(&pool).await.unwrap();
    let all = async |pool: &SqlitePool| {
        let mut all = Vec::new();
        for (table, order) in
            [("changes", "id"), ("changed", "change_id, kind, item"), ("acts", "id"), ("told_acts", "id")]
        {
            let columns = columns(pool, table).await;
            let values: Vec<String> = columns.iter().map(|column| format!("'{column}=' || quote({column})")).collect();
            let sql = format!("SELECT {} FROM {table} ORDER BY {order}", values.join(" || ' ' || "));
            let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(sql)).fetch_all(pool).await.unwrap();
            assert!(!rows.is_empty(), "{table}");
            all.push(rows);
        }
        for view in ["uncleared_versions", "cleared_memories"] {
            let sql = format!("SELECT CAST(id AS TEXT) FROM {view} ORDER BY id");
            all.push(sqlx::query_scalar(AssertSqlSafe(sql)).fetch_all(pool).await.unwrap());
        }
        all
    };
    // What belongs to tables, by the table too: an index or a trigger of a table that is made anew goes with it.
    let schema = async |pool: &SqlitePool| -> BTreeSet<(String, String, String)> {
        let sql = "SELECT type, name, tbl_name FROM sqlite_schema WHERE sql IS NOT NULL";
        sqlx::query_as(sql).fetch_all(pool).await.unwrap().into_iter().collect()
    };
    let (old, old_schema) = (all(&pool).await, schema(&pool).await);
    assert_eq!((&old[4], &old[5]), (&vec!["1".to_owned()], &vec!["1".to_owned()]));
    pool.close().await;

    let pool = kuang::db::open(dir.path()).await.unwrap();

    assert_eq!(all(&pool).await, old);
    let new_schema = schema(&pool).await;
    assert!(old_schema.is_subset(&new_schema), "{:?}", old_schema.difference(&new_schema));
    assert!(sqlx::query("PRAGMA foreign_key_check").fetch_all(&pool).await.unwrap().is_empty());
    for kind in ["recipe", "forecast", "goal", "rule", "setting", "experiment"] {
        let sql = "INSERT INTO changed (change_id, kind, item, after) VALUES (9, ?, 1, '{}')";
        sqlx::query(sql).bind(kind).execute(&pool).await.unwrap();
    }
    for refused in [
        "DELETE FROM changes WHERE id = 6",
        "INSERT INTO changes (what, by, undoes, created_at) VALUES ('undone', 'owner', 99, '')",
    ] {
        let error = sqlx::query(refused).execute(&pool).await.unwrap_err();
        assert!(error.as_database_error().unwrap().is_foreign_key_violation(), "{error}");
    }
}
