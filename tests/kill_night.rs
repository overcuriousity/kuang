//! The real server, ended by a real SIGKILL while it cleans up at night.

#![allow(clippy::unwrap_used)]

mod support;

use std::collections::BTreeSet;
use std::hash::BuildHasher;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use support::model_server::{ModelServer, Reply};
use support::server::{ABREAST, Server, assert_at_rest, database, numbers, texts};
use time::OffsetDateTime;

/// Everything else that asks a model is off, and so are the merges by day, for which there are no vectors.
const NIGHT: &str = "[app.checks]\nanswers = false\nworkers = false\nlearned = false\n\
    [app.memory]\nharvest = false\n[app.skills]\ndraft = false\n";

const OLD_RUNS: u32 = 150;
const OLD_FILES: u32 = 60;
/// Of each two, the first one says all that the second one says.
const SAME: u32 = 8;

/// The parts of a night in which something takes long enough to be killed in it.
const PARTS: [&str; 8] = ["runs", "stale", "memories", "tasks", "sent", "files", "contents", "pairs"];

/// What there must never be, whenever the server is killed.
const HALF_DONE: [(&str, &str); 7] = [
    (
        "a run that has lost only a part of what goes, or has lost it without a note",
        "SELECT 'run ' || id FROM runs r WHERE (emptied_at IS NOT NULL) = EXISTS (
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
    let long_ago = now - time::Duration::days(400);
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

/// The part that the night had come to.
async fn killed_in(part: &'static str) -> String {
    let endpoint = ModelServer::start().await;
    endpoint.follow(model);
    let server = Server::with(&endpoint, NIGHT).await;
    fill(&server).await;
    let mut running = server.start().await;
    let pool = database(&server.file(), true).await;
    let at = "SELECT job FROM nights WHERE ended_at IS NULL";
    let place = |job: &str| ORDER.iter().position(|name| *name == job).unwrap();
    let started = std::time::Instant::now();
    while texts(&pool, at).await.first().is_none_or(|job| place(job) < place(part)) {
        assert!(started.elapsed() < Duration::from_secs(60), "the night does not come to {part}");
        tokio::time::sleep(Duration::from_micros(200)).await;
    }
    pool.close().await;
    tokio::time::sleep(Duration::from_millis(40).mul_f64(chance())).await;
    running.kill().unwrap();
    running.wait().unwrap();

    let pool = server.left_behind(true).await;
    let reached = texts(&pool, "SELECT job FROM nights WHERE day <> 'before'").await.remove(0);
    let about = format!("killed in {reached}");
    assert_whole(&server, &pool, &about).await;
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
        ("runs with their steps", "SELECT COUNT(*) FROM runs WHERE emptied_at IS NULL", 62),
        ("tasks with their text", "SELECT COUNT(*) FROM tasks WHERE content <> ''", 1),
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
    reached
}

/// As `night.rs` goes through them.
const ORDER: [&str; 14] = [
    "questions",
    "runs",
    "checks",
    "stale",
    "memories",
    "skills",
    "tasks",
    "sent",
    "received",
    "files",
    "inbox",
    "contents",
    "notes",
    "pairs",
];

#[tokio::test]
async fn a_night_survives_a_kill_at_any_moment() {
    let reached: BTreeSet<String> =
        futures_util::stream::iter(PARTS).map(killed_in).buffer_unordered(ABREAST).collect().await;
    // Some parts are over before the kill comes, but they are not all the same.
    assert!(reached.len() >= 3, "{reached:?}");
    eprintln!("killed in {reached:?}");
}
