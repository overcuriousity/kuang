//! The real server, ended by a real SIGKILL while it cleans up at night.

#![allow(clippy::unwrap_used)]

mod support;

use std::collections::BTreeSet;
use std::hash::BuildHasher;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::{Value, json};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Connection, SqliteConnection, SqlitePool};
use support::model_server::{ModelServer, Reply};
use support::server::{ABREAST, LONGEST, Server, assert_at_rest, database, numbers, texts};
use time::OffsetDateTime;

/// Everything else that asks a model is off, and so are the merges by day, for which there are no vectors.
const NIGHT: &str = "[app.checks]\nanswers = false\nworkers = false\nlearned = false\n\
    [app.memory]\nharvest = false\n[app.skills]\ndraft = false\n";

const OLD_RUNS: u32 = 150;
const OLD_FILES: u32 = 60;
/// Runs with a check, messages that came and went by a messenger, and deleted skills.
const OLD_OTHERS: u32 = 120;
/// Of each two, the first one says all that the second one says.
const SAME: u32 = 8;

/// In each part, what is held after so many of the things that it is about have been dealt with. What only looks at files
/// writes nothing of its own, so there it is the note that the part is done.
const PARTS: [(&str, &str, &str, u32); 15] = [
    ("questions", LEAVES, "", 1),
    ("runs", "UPDATE OF emptied_at ON runs", "(SELECT COUNT(*) FROM runs WHERE emptied_at IS NOT NULL) =", 100),
    ("checks", "DELETE ON checks", "121 - (SELECT COUNT(*) FROM checks) =", 100),
    ("stale", "INSERT ON acts", "(SELECT COUNT(*) FROM acts) =", 35),
    (
        "memories",
        "UPDATE OF purged_at ON memories",
        "(SELECT COUNT(*) FROM memories WHERE purged_at IS NOT NULL) =",
        35,
    ),
    ("skills", "UPDATE OF purged_at ON skills", "(SELECT COUNT(*) FROM skills WHERE purged_at IS NOT NULL) =", 100),
    ("tasks", "UPDATE OF purged_at ON tasks", "(SELECT COUNT(*) FROM tasks WHERE purged_at IS NOT NULL) =", 100),
    ("sent", "DELETE ON outbox", "121 - (SELECT COUNT(*) FROM outbox) =", 100),
    ("received", "DELETE ON received", "121 - (SELECT COUNT(*) FROM received) =", 100),
    ("files", "DELETE ON files", "61 - (SELECT COUNT(*) FROM files) =", 50),
    ("inbox", LEAVES, "", 1),
    ("contents", LEAVES, "", 1),
    ("notes", LEAVES, "", 1),
    ("pairs", "INSERT ON decisions", "(SELECT COUNT(*) FROM decisions WHERE question = 'relation') =", SAME),
    // Nothing of this server dreams yet, so this is the end of the night. What a dream leaves is in `tests/dreams.rs`.
    ("dreams", "UPDATE OF ended_at ON nights", "NEW.job = 'dreams' AND 1 +", 1),
];
const LEAVES: &str = "UPDATE OF job ON nights";

/// Takes longer than the test, in the middle of a transaction. A trigger cannot have the query itself.
fn hold(part: &str, event: &str, count: &str, after: u32) -> String {
    let when =
        if event == LEAVES { format!("OLD.job = '{part}' AND NEW.job <> OLD.job") } else { format!("{count} {after}") };
    format!(
        "CREATE VIEW long_time AS WITH RECURSIVE number(i) AS (
           SELECT 1 UNION ALL SELECT i + 1 FROM number LIMIT 100000000000) SELECT MAX(i) AS i FROM number;
         CREATE TRIGGER hold BEFORE {event} WHEN {when} BEGIN SELECT i FROM long_time; END;"
    )
}

/// What there must never be, whenever the server is killed.
const HALF_DONE: [(&str, &str); 9] = [
    (
        "a run that has lost only a part of what goes, or has lost it without a note",
        // What the loops have changed is told in a run without steps.
        "SELECT 'run ' || id FROM runs r WHERE kind <> 'notice' AND (emptied_at IS NOT NULL) = EXISTS (
           SELECT 1 FROM steps WHERE run_id = r.id AND output IS NOT NULL)",
    ),
    (
        "a memory without its text that is not noted as gone, or the reverse",
        "SELECT 'memory ' || id FROM memories WHERE (purged_at IS NOT NULL) <> (content = '')",
    ),
    (
        "a task without its text that is not noted as gone, or the reverse",
        "SELECT 'task ' || id FROM tasks WHERE (purged_at IS NOT NULL) <> (content = '')",
    ),
    (
        "a memory that was retired without its act, or the reverse",
        "SELECT 'memory ' || id FROM memories m WHERE (content LIKE '%never used%' AND state = 'deleted') <> EXISTS (
           SELECT 1 FROM acts a JOIN changed c ON c.change_id = a.change_id AND c.item = m.id WHERE a.item = m.id)",
    ),
    (
        "a merge without what the judge has said, or the reverse",
        "SELECT 'pairs' WHERE (SELECT COUNT(*) FROM changes WHERE what = 'merged') <> (
           SELECT COUNT(*) FROM decisions WHERE question = 'relation')",
    ),
    (
        "an answer about a pair that would be asked about again",
        "SELECT 'pair ' || d.item FROM decisions d WHERE about = 'pair' AND NOT EXISTS (
           SELECT 1 FROM asked_pairs WHERE one = MIN(d.item, d.other) AND other = MAX(d.item, d.other) AND done)",
    ),
    (
        "a run without its checks that still has one, or the reverse",
        "SELECT 'run ' || id FROM runs r WHERE thread_id = 2 AND unchecked = EXISTS (SELECT 1 FROM checks WHERE run_id = r.id)",
    ),
    (
        "a skill that has lost only a part of its texts, or has lost them without a note",
        "SELECT 'version ' || v.id FROM skill_versions v JOIN skills s ON s.id = v.skill_id
         WHERE (s.purged_at IS NOT NULL) <> (v.summary = '' AND v.documentation = '' AND s.name LIKE '(deleted%')",
    ),
    ("a row that names one that is gone", "SELECT \"table\" || ' ' || rowid FROM pragma_foreign_key_check"),
];

fn model(request: &Value) -> (Duration, Reply) {
    let form = &request["response_format"]["json_schema"]["schema"]["properties"];
    let answer = if form["relation"].is_null() { json!("yes") } else { json!({"relation": "first_says_all"}) };
    (Duration::from_millis(30), Reply::Text(answer.to_string()))
}

fn content(file: u32) -> String {
    format!("{file:064x}")
}

/// What a year of use has left.
async fn fill(server: &Server) {
    let pool = database(&server.file(), false).await;
    let mut tx = pool.begin().await.unwrap();
    let now = OffsetDateTime::now_utc();
    let (old, recent) = (now - time::Duration::days(100), now - time::Duration::hours(3));
    let run = "INSERT INTO runs (thread_id, kind, status, created_at, ended_at) VALUES (1, 'chat', 'done', ?1, ?1)";
    sqlx::query("INSERT INTO threads (user_id, name, origin, created_at, updated_at) VALUES (1, 't', 'web', ?1, ?1)")
        .bind(old)
        .execute(&mut *tx)
        .await
        .unwrap();
    for at in 0..=OLD_RUNS {
        // The last row of each table stays.
        let at = if at == OLD_RUNS { recent } else { old };
        let run = sqlx::query(run).bind(at).execute(&mut *tx).await.unwrap().last_insert_rowid();
        let sql = "INSERT INTO messages (thread_id, run_id, role, content, created_at) VALUES (1, ?, 'user', 'Hi', ?)";
        sqlx::query(sql).bind(run).bind(at).execute(&mut *tx).await.unwrap();
        for seq in 1..=3 {
            let sql = "INSERT INTO steps (run_id, seq, kind, status, name, input, output, started_at, ended_at)
                       VALUES (?1, ?2, 'tool', 'done', 'x', '{}', 'secret', ?3, ?3)";
            sqlx::query(sql).bind(run).bind(seq).bind(at).execute(&mut *tx).await.unwrap();
        }
        let sql = "INSERT INTO tasks (thread_id, content, status, mode, created_at, deleted_at)
                   VALUES (1, 'A task', 'deleted', 'reminder', ?1, ?1)";
        sqlx::query(sql).bind(at).execute(&mut *tx).await.unwrap();
    }
    let long_ago = now - time::Duration::days(400);
    sqlx::raw_sql(
        "INSERT INTO threads (user_id, name, origin, created_at, updated_at) SELECT 1, 'c', 'web', created_at, created_at FROM threads;
         INSERT INTO chats (id, channel, address, kind, thread_id, told_run, created_at)
         VALUES (1, 'signal', 'x', 'owner', 2, 1000000, '2026-01-01T00:00:00Z')",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    for number in 0..=OLD_OTHERS {
        let at = if number == OLD_OTHERS { recent } else { long_ago };
        let run = "INSERT INTO runs (thread_id, kind, status, created_at, ended_at) VALUES (2, 'chat', 'done', ?1, ?1)";
        let run = sqlx::query(run).bind(at).execute(&mut *tx).await.unwrap().last_insert_rowid();
        for sql in [
            "INSERT INTO messages (thread_id, run_id, role, content, created_at) VALUES (2, ?1, 'user', 'Hi', ?2)",
            "INSERT INTO steps (run_id, seq, kind, status, name, input, output, started_at, ended_at)
             VALUES (?1, 1, 'check', 'done', 'x', '{}', 'secret', ?2, ?2)",
            "INSERT INTO evidence (step_id, text) SELECT id, 'secret' FROM steps WHERE run_id = ?1",
            "INSERT INTO checks (user_id, run_id, step_id, message_id, question, wording, evidence_id, outside, answer,
                                 judge, created_at)
             SELECT 1, ?1, s.id, (SELECT MAX(id) FROM messages), 'claimed_task', 'x', e.id, 0, 'no', 'language', ?2
             FROM steps s JOIN evidence e ON e.step_id = s.id WHERE s.run_id = ?1",
            "INSERT INTO received (channel, event, chat_id, sender, content, state, sent_at, created_at)
             VALUES ('signal', ?1, 1, 'x', '{}', 'done', ?2, ?2)",
            "INSERT INTO outbox (chat_id, kind, item, content, state, created_at)
             VALUES (1, 'answer', ?1, '{}', 'sent', ?2)",
            "INSERT INTO sent_parts (chat_id, event, outbox_id) SELECT 1, ?1, MAX(id) FROM outbox",
            "INSERT INTO skills (name, state, created_at) VALUES ('s' || ?1, 'deleted', ?2)",
            "INSERT INTO skill_versions (skill_id, version, summary, documentation, state, source, created_at)
             SELECT (SELECT MAX(id) FROM skills), value, 'a', 'b', 'approved', 'draft', ?2 FROM json_each('[1, 2, 3]')",
        ] {
            sqlx::query(sql).bind(run).bind(at).execute(&mut *tx).await.unwrap();
        }
    }
    let folder = server.dir.path().join("data/files");
    std::fs::create_dir_all(&folder).unwrap();
    for file in 0..=OLD_FILES {
        let at = if file == OLD_FILES { recent } else { old };
        let sql =
            "INSERT INTO files (thread_id, name, mime, bytes, sha256, created_at) VALUES (1, 'a', 'x/y', 1, ?, ?)";
        sqlx::query(sql).bind(content(file)).bind(at).execute(&mut *tx).await.unwrap();
        let path = folder.join(content(file));
        std::fs::write(&path, "a").unwrap();
        std::fs::File::options().write(true).open(path).unwrap().set_modified(old.into()).unwrap();
    }
    // The first one of all is never made up.
    sqlx::query("INSERT INTO nights (day, job, ended_at) VALUES ('before', 'pairs', ?)")
        .bind(now - time::Duration::days(1))
        .execute(&mut *tx)
        .await
        .unwrap();
    let mut remember = Vec::new();
    for number in 0..40 {
        remember.push((format!("Fact{number} was never used."), "active", false));
        remember.push((format!("Fact{number} is no longer wanted."), "deleted", true));
    }
    for number in 0..SAME {
        // The words of each two are only like those of each other.
        let word = char::from(b'a' + u8::try_from(number).unwrap()).to_string().repeat(5);
        remember.push((format!("{word}one {word}two {word}three"), "active", true));
        remember.push((format!("{word}one {word}two"), "active", true));
    }
    for (content, state, stated) in remember {
        let sql = "INSERT INTO memories (content, sameness, state, source, stated, outside, created_at)
                   VALUES (?1, lower(?1), ?2, 'chat', ?3, 0, ?4)";
        let memory = sqlx::query(sql).bind(content).bind(state).bind(stated).bind(long_ago);
        memory.execute(&mut *tx).await.unwrap();
    }
    // One of them was in use all the time.
    for number in 0..7 * 20 {
        let at = now - time::Duration::days(30 * (number / 20) + 1);
        let run = sqlx::query(run).bind(at).execute(&mut *tx).await.unwrap().last_insert_rowid();
        let sql = "INSERT INTO steps (run_id, seq, kind, status, name, input, output, started_at, ended_at)
                   VALUES (?1, 1, 'tool', 'done', 'x', '{}', 'secret', ?2, ?2)";
        sqlx::query(sql).bind(run).bind(at).execute(&mut *tx).await.unwrap();
        let sql = "INSERT INTO messages (thread_id, run_id, role, content, created_at) VALUES (1, ?, 'user', 'Hi', ?)";
        sqlx::query(sql).bind(run).bind(at).execute(&mut *tx).await.unwrap();
        let sql = "INSERT INTO shown (run_id, kind, item, place) SELECT ?, 'memory', MAX(id), 1 FROM memories";
        sqlx::query(sql).bind(run).execute(&mut *tx).await.unwrap();
    }
    sqlx::query("UPDATE asked_runs SET done = 1").execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    pool.close().await;
}

async fn assert_whole(server: &Server, pool: &SqlitePool, about: &str) {
    for (what, sql) in HALF_DONE {
        assert_eq!(texts(pool, sql).await, Vec::<String>::new(), "{what}: {about}");
    }
    for sha256 in texts(pool, "SELECT sha256 FROM files").await {
        assert!(server.dir.path().join("data/files").join(&sha256).exists(), "a file is gone before its row: {about}");
    }
}

/// From 0 to 1.
fn chance() -> f64 {
    let random = std::hash::RandomState::new().hash_one(0);
    f64::from(u32::try_from(random >> 32).unwrap()) / f64::from(u32::MAX)
}

/// So long nobody but the one that is held keeps the database to itself.
const HELD: Duration = Duration::from_millis(500);

async fn killed_in((part, event, count, most): (&'static str, &'static str, &'static str, u32)) {
    let endpoint = ModelServer::start().await;
    endpoint.follow(model);
    let server = Server::with(&endpoint, NIGHT).await;
    fill(&server).await;
    let after = (f64::from(most) * chance()).floor().min(f64::from(most - 1)) as u32;
    let about = format!("killed in {part} after {after}");
    let pool = database(&server.file(), false).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(hold(part, event, count, after))).execute(&pool).await.unwrap();
    pool.close().await;

    let mut running = server.start().await;
    let options = SqliteConnectOptions::new().filename(server.file()).busy_timeout(Duration::ZERO);
    let mut outside = SqliteConnection::connect_with(&options).await.unwrap();
    let started = Instant::now();
    let mut free = Instant::now();
    while free.elapsed() < HELD {
        assert!(started.elapsed() < LONGEST, "nothing is held: {about}");
        let at = sqlx::query_scalar("SELECT job FROM nights WHERE ended_at IS NULL");
        let at: Option<String> = at.fetch_optional(&mut outside).await.unwrap();
        if at.as_deref() != Some(part) {
            free = Instant::now();
        } else if sqlx::raw_sql("BEGIN IMMEDIATE").execute(&mut outside).await.is_ok() {
            sqlx::raw_sql("ROLLBACK").execute(&mut outside).await.unwrap();
            free = Instant::now();
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Before the kill: the last one to leave would put the log of the database in order.
    outside.close().await.unwrap();
    running.kill().unwrap();
    running.wait().unwrap();

    let pool = server.left_behind(true).await;
    assert_eq!(texts(&pool, "SELECT job FROM nights WHERE day <> 'before'").await, [part], "{about}");
    assert_whole(&server, &pool, &about).await;
    if part == "pairs" {
        assert_eq!(numbers(&pool, "SELECT COUNT(*) FROM changes WHERE what = 'merged'").await, [i64::from(after)]);
    }
    pool.close().await;
    let pool = database(&server.file(), false).await;
    sqlx::raw_sql("DROP TRIGGER hold; DROP VIEW long_time").execute(&pool).await.unwrap();
    pool.close().await;

    let mut last = server.start().await;
    let report = server.ask("night", Some(json!({}))).await;
    assert_eq!(report["left"], json!([]), "{about}");
    last.kill().unwrap();
    last.wait().unwrap();
    let pool = database(&server.file(), false).await;
    assert_whole(&server, &pool, &about).await;
    assert_at_rest(&pool, &about).await;
    for (what, sql, left) in [
        ("runs with their steps", "SELECT COUNT(*) FROM runs WHERE emptied_at IS NULL AND kind <> 'notice'", 63),
        ("tasks with their text", "SELECT COUNT(*) FROM tasks WHERE content <> ''", 1),
        ("checks", "SELECT COUNT(*) FROM checks", 1),
        ("skills with their texts", "SELECT COUNT(*) FROM skill_versions WHERE summary <> ''", 3),
        ("sent messages", "SELECT COUNT(*) FROM outbox", 1),
        ("received messages", "SELECT COUNT(*) FROM received", 1),
        ("files", "SELECT COUNT(*) FROM files", 1),
        (
            "memories that nothing used",
            "SELECT COUNT(*) FROM memories WHERE content LIKE '%never%' AND state = 'active'",
            0,
        ),
        ("memories to be deleted", "SELECT COUNT(*) FROM memories WHERE content LIKE '%no longer%'", 0),
        ("merges", "SELECT COUNT(*) FROM changes WHERE what = 'merged'", i64::from(SAME)),
        ("nights that are not done", "SELECT COUNT(*) FROM nights WHERE ended_at IS NULL", 0),
    ] {
        assert_eq!(numbers(&pool, sql).await, [left], "{what}: {about}");
    }
    pool.close().await;
    let names: BTreeSet<_> = std::fs::read_dir(server.dir.path().join("data/files"))
        .unwrap()
        .map(|file| file.unwrap().file_name())
        .collect();
    assert_eq!(names, BTreeSet::from([content(OLD_FILES).into()]), "{about}");
}

#[tokio::test]
async fn a_night_survives_a_kill_in_each_of_its_parts() {
    futures_util::stream::iter(PARTS).map(killed_in).buffer_unordered(ABREAST).collect::<Vec<()>>().await;
}
