#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

pub mod api;
pub mod compaction;
pub mod engine;
pub mod fake_channel;
pub mod homeserver;
pub mod llm;
pub mod model_server;
pub mod pages;
pub mod path;
pub mod sandbox;
pub mod server;
pub mod tools;

use std::net::SocketAddr;
use std::sync::{Arc, LazyLock};

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Request, Response, StatusCode, header};
use kuang::checks::Decider;
use kuang::config::{BackendConfig, Checks, LeaveOut, Provider, Settings};
use kuang::dream::Written;
use kuang::llm::{DecisionClient, Pool};
use kuang::memory::librarian::{Job, LeftWaiting};
use kuang::state::AppState;
use kuang::store::Store;
use kuang::store::{
    Added, DreamOf, NewFile, NewMessage, NewTask, Role, StepKind, StepStatus, TaskMode, ToolCall, Usage,
};
use kuang::tools::redact::Redactor;
use oc_kit::config::OcConfig;
use tower::ServiceExt;

pub struct App {
    pub router: Router,
    pub st: AppState,
    pub cookie: String,
    /// As the server knows itself.
    pub host: String,
    /// The data directory.
    pub data: std::path::PathBuf,
    _dir: tempfile::TempDir,
    _place: sandbox::Place,
}

/// Sends what this thread logs to the subscriber, whatever other tests do meanwhile. With only one subscriber in the process,
/// `tracing` asks that of the thread which comes to a line first whether the line is wanted. That can be another test, which
/// has none, and the line would then be missing here too.
pub fn log_to(subscriber: impl Into<tracing::Dispatch>) -> tracing::dispatcher::DefaultGuard {
    static ANOTHER: LazyLock<tracing::Dispatch> =
        LazyLock::new(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new()));
    LazyLock::force(&ANOTHER);
    tracing::dispatcher::set_default(&subscriber.into())
}

/// Without checks and without the jobs of the librarian that ask a model, which are on otherwise: their requests would
/// take the replies that a test has queued for others.
pub fn settings() -> Settings {
    let checks = Checks { answers: false, workers: false, learned: false, afterwards: false, ..Checks::default() };
    let mut s = Settings { owner: "alice".into(), checks, ..Settings::default() };
    s.backends.push(BackendConfig {
        name: "local".into(),
        provider: Provider::Openai,
        base_url: Some("http://127.0.0.1:11434/v1".parse().unwrap()),
        api_key: None,
        model: "m".into(),
        context_size: 32768,
        max_tokens: 4096,
        reasoning: false,
        images: false,
        allowance: None,
    });
    s.roles.base.push("local".into());
    (s.memory.harvest, s.memory.merge, s.skills.draft) = (false, false, false);
    // Chance would make every test about a prompt fail now and then.
    s.evolution.leave_out = LeaveOut::NOTHING;
    (s.evolution.cases, s.evolution.housekeeping, s.evolution.dreams) = (false, false, false);
    s
}

/// That asks the decision model of the settings, if there is one, and these backends.
pub fn decider(settings: &Settings, language: Pool, data: &std::path::Path, store: &Store) -> Arc<Decider> {
    let client = settings.decision.as_ref().map(DecisionClient::new).transpose().unwrap().map(Arc::new);
    let redactor = Redactor::new([path::KEY.to_owned()]);
    Arc::new(Decider::new(client, language, data, settings, store.clone(), redactor).unwrap())
}

/// Saves a memory as a dream does that was made from these.
pub async fn dream(t: &TestStore, text: &str, from: &[i64], now: time::OffsetDateTime) -> i64 {
    dream_in(&t.store, &t.pool, text, from, now).await
}

pub async fn dream_in(
    store: &Store,
    pool: &sqlx::SqlitePool,
    text: &str,
    from: &[i64],
    now: time::OffsetDateTime,
) -> i64 {
    store.add_first_recipes(now).await.unwrap();
    let written = Written::Memory { text: text.to_owned(), from: from.to_vec(), outside: false };
    let of = DreamOf { night: &now.date().to_string(), recipe: 1, material: from, outside: false };
    assert_eq!(store.save_dream(of, "test", Usage::default(), &[written], now).await.unwrap(), 1, "{text}");
    sqlx::query_scalar("SELECT MAX(item) FROM dreamt WHERE kind = 'memory'").fetch_one(pool).await.unwrap()
}

/// Puts a memory back into the state that it had before the owner's approval in databases from before an update.
pub async fn make_waiting(pool: &sqlx::SqlitePool, memory: i64) {
    for sql in [
        "UPDATE memories SET state = 'waiting' WHERE id = ?",
        "UPDATE changed SET after = json_set(after, '$.state', 'waiting') WHERE kind = 'memory' AND item = ?",
        "DELETE FROM words_memories WHERE rowid = ?",
    ] {
        sqlx::query(sql).bind(memory).execute(pool).await.unwrap();
    }
}

/// Decides about all that waits as the owner could before an update.
pub async fn approve_waiting(store: &Store, pool: &sqlx::SqlitePool) {
    LeftWaiting::new(store.clone()).next(time::OffsetDateTime::now_utc()).await.unwrap();
    sqlx::query("UPDATE changes SET by = 'owner' WHERE by = 'update'").execute(pool).await.unwrap();
}

/// The same, for a `memory` or a `version` that was not wanted.
pub async fn reject_waiting(pool: &sqlx::SqlitePool, kind: &str, item: i64) {
    let update = if kind == "memory" {
        "UPDATE memories SET state = 'rejected' WHERE id = ? AND state = 'waiting'"
    } else {
        "UPDATE skill_versions SET state = 'rejected' WHERE id = ? AND state = 'waiting'"
    };
    assert_eq!(sqlx::query(update).bind(item).execute(pool).await.unwrap().rows_affected(), 1);
    let change = "INSERT INTO changes (what, by, created_at) VALUES ('rejected', 'owner', ?)";
    let change =
        sqlx::query(change).bind(time::OffsetDateTime::now_utc()).execute(pool).await.unwrap().last_insert_rowid();
    let sql = "INSERT INTO changed (change_id, kind, item, before, after)
               SELECT ?1, kind, item, after, json_set(after, '$.state', 'rejected') FROM changed
               WHERE kind = ?2 AND item = ?3 ORDER BY change_id DESC LIMIT 1";
    sqlx::query(sql).bind(change).bind(kind).bind(item).execute(pool).await.unwrap();
}

/// As [`make_waiting`] for the newest version of a skill: the one before it is in use again, if there is one. Nothing may have
/// changed the skill since.
pub async fn make_version_waiting(pool: &sqlx::SqlitePool, version: i64) {
    let sql = "SELECT v.skill_id, c.change_id, c.before ->> 'state' = 'active', c.before ->> 'version_id'
               FROM skill_versions v JOIN changed c ON c.kind = 'skill' AND c.item = v.skill_id
               WHERE v.id = ? AND c.after ->> 'version_id' = v.id ORDER BY c.change_id DESC LIMIT 1";
    let (skill, change, was_active, before): (i64, i64, Option<bool>, Option<i64>) =
        sqlx::query_as(sql).bind(version).fetch_one(pool).await.unwrap();
    let was_active = was_active.unwrap_or(false);
    let before = before.filter(|_| was_active);
    for sql in [
        "UPDATE skill_versions SET state = 'waiting' WHERE id = ?",
        "UPDATE changed SET after = json_set(after, '$.state', 'waiting') WHERE kind = 'version' AND item = ?",
    ] {
        sqlx::query(sql).bind(version).execute(pool).await.unwrap();
    }
    let sql = if was_active {
        "DELETE FROM changed WHERE kind = 'skill' AND change_id = ?"
    } else {
        "UPDATE changed SET after = json_set(after, '$.version_id', NULL) WHERE kind = 'skill' AND change_id = ?"
    };
    sqlx::query(sql).bind(change).execute(pool).await.unwrap();
    sqlx::query("UPDATE skills SET version_id = ? WHERE id = ?").bind(before).bind(skill).execute(pool).await.unwrap();
    sqlx::query("DELETE FROM words_skills WHERE rowid = ?").bind(skill).execute(pool).await.unwrap();
    let sql = "SELECT s.name || char(10) || v.summary || char(10) || v.documentation
               FROM skills s JOIN skill_versions v ON v.id = s.version_id WHERE s.id = ?";
    if let Some(text) = sqlx::query_scalar::<_, String>(sql).bind(skill).fetch_optional(pool).await.unwrap() {
        let words = kuang::memory::words::indexed(&text);
        let sql = "INSERT INTO words_skills (rowid, text) VALUES (?, ?)";
        sqlx::query(sql).bind(skill).bind(words).execute(pool).await.unwrap();
    }
}

/// A running app with a signed-out browser.
pub async fn app() -> App {
    app_with(OcConfig::default(), |_| {}).await
}

pub async fn app_with(cfg: OcConfig, change: impl FnOnce(&mut Settings)) -> App {
    let dir = tempfile::tempdir().unwrap();
    let pool = kuang::db::open(dir.path()).await.unwrap();
    oc_kit::identity::users::create(&pool, "alice", "Alice", true, Some("pw-alice-12345"), now()).await.unwrap();
    let mut settings = self::settings();
    change(&mut settings);
    let host = cfg.deployment().unwrap().origin.trim_start_matches("http://").to_owned();
    let (settings, place) = (Arc::new(settings), sandbox::place());
    let sandbox = place.sandbox.clone();
    let service = kuang::app::service(&cfg, settings.clone(), dir.path(), pool.clone(), sandbox).unwrap();
    let (router, st) = kuang::app::build(&cfg, settings, pool, service).await.unwrap();
    let router = router.layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
    let data = dir.path().to_owned();
    App { router, st, cookie: String::new(), host, data, _dir: dir, _place: place }
}

pub async fn signed_in() -> App {
    let mut a = app().await;
    a.sign_in("alice").await;
    a
}

pub fn now() -> time::OffsetDateTime {
    time::OffsetDateTime::now_utc()
}

impl App {
    /// Of someone whose password is made like that of the owner.
    pub async fn sign_in(&mut self, name: &str) {
        self.cookie.clear();
        let res = self.post("/auth/sign-in", &format!("username={name}&password=pw-{name}-12345&next=/")).await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        self.cookie = res.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_owned();
    }

    /// Where the tools work, which is not in the data directory of these tests.
    pub fn workspace(&self) -> &std::path::Path {
        &self._place.workspace
    }

    pub fn files(&self) -> kuang::files::Files {
        kuang::files::Files::new(&self.data)
    }

    pub async fn send(&self, r: Request<Body>) -> Response<Body> {
        self.router.clone().oneshot(r).await.unwrap()
    }

    pub fn req(&self, method: &str, uri: &str) -> axum::http::request::Builder {
        let mut b = Request::builder().method(method).uri(uri).header(header::HOST, &self.host);
        if !self.cookie.is_empty() {
            b = b.header(header::COOKIE, &self.cookie);
        }
        if method != "GET" {
            b = b.header(header::ORIGIN, format!("http://{}", self.host));
        }
        b
    }

    pub async fn get(&self, uri: &str) -> Response<Body> {
        self.send(self.req("GET", uri).header(header::ACCEPT, "text/html").body(Body::empty()).unwrap()).await
    }

    pub async fn post(&self, uri: &str, form: &str) -> Response<Body> {
        let r = self
            .req("POST", uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("hx-request", "true")
            .body(Body::from(form.to_owned()))
            .unwrap();
        self.send(r).await
    }
}

pub async fn body(res: Response<Body>) -> String {
    String::from_utf8(axum::body::to_bytes(res.into_body(), 8 << 20).await.unwrap().to_vec()).unwrap()
}

fn done() -> kuang::store::StepEnd {
    kuang::store::StepEnd {
        status: kuang::store::StepStatus::Done,
        output: "ok".into(),
        backend: None,
        usage: kuang::store::Usage::default(),
        outside: false,
        elapsed: std::time::Duration::ZERO,
    }
}

/// What a step does when its work is done. False when nothing was saved.
pub async fn end_as_done(store: &kuang::store::Store, step: i64) -> bool {
    store.end_step(step, done(), Vec::new()).await.unwrap()
}

pub fn message(role: Role, content: &str) -> NewMessage {
    NewMessage { role, content: content.into(), tool_calls: Vec::new(), call_id: None, hidden: false, outside: false }
}

/// What a call of `send_file` leaves behind. Gives the id of the file.
/// The chats whose first message is due.
pub async fn chats_with_received(store: &kuang::store::Store, now: time::OffsetDateTime) -> Vec<i64> {
    let due = store.chats_to_answer().await.unwrap().into_iter().filter(|due| due.at.is_none_or(|time| time <= now));
    let mut chats: Vec<i64> = due.map(|due| due.chat).collect();
    chats.sort_unstable();
    chats
}

pub async fn sent_file(store: &kuang::store::Store, run: i64, call: &str, caption: &str, file: NewFile) -> i64 {
    let ask = NewMessage {
        tool_calls: vec![ToolCall { id: call.into(), name: "send_file".into(), arguments: "{}".into() }],
        ..message(Role::Assistant, "")
    };
    let input = serde_json::json!({});
    let model = store.begin_step(run, StepKind::Model, StepStatus::Started, "m", None, &input).await.unwrap();
    store.end_step(model.id, done(), vec![ask]).await.unwrap();
    let input = serde_json::json!({"path": file.name, "caption": caption});
    let step = store.begin_step(run, StepKind::Tool, StepStatus::Started, "send_file", Some(call), &input).await;
    let step = step.unwrap().id;
    let answer = NewMessage { call_id: Some(call.into()), ..message(Role::Tool, "Sent.") };
    assert!(store.end_step_with_file(step, done(), vec![answer], &file).await.unwrap());
    let run = store.run(run).await.unwrap();
    store.files_of_run(&run).await.unwrap().into_iter().find(|file| file.step == Some(step)).unwrap().id
}

pub struct TestStore {
    pub store: kuang::store::Store,
    pub pool: sqlx::SqlitePool,
    pub user: i64,
    _dir: tempfile::TempDir,
}

pub async fn store() -> TestStore {
    let dir = tempfile::tempdir().unwrap();
    let pool = kuang::db::open(dir.path()).await.unwrap();
    let user = add_user(&pool, "alice").await;
    TestStore { store: kuang::store::Store::new(pool.clone()).owned_by("alice"), pool, user, _dir: dir }
}

impl TestStore {
    /// The same database through new connections, as a restarted server has it.
    pub async fn reopen(&mut self) {
        self.pool.close().await;
        self.pool = kuang::db::open(self._dir.path()).await.unwrap();
        self.store = kuang::store::Store::new(self.pool.clone()).owned_by("alice");
    }
}

pub async fn add_user(pool: &sqlx::SqlitePool, name: &str) -> i64 {
    oc_kit::identity::users::create(pool, name, name, false, None, now()).await.unwrap().id
}

/// A run in a hidden thread of its own.
pub async fn worker_run(pool: &sqlx::SqlitePool, user: i64, name: &str, status: &str) -> i64 {
    let thread = sqlx::query(
        "INSERT INTO threads (user_id, name, origin, created_at, updated_at) VALUES (?, ?, 'worker', ?3, ?3)",
    )
    .bind(user)
    .bind(name)
    .bind(now())
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    sqlx::query("INSERT INTO runs (thread_id, kind, status, hops, created_at) VALUES (?, 'worker', ?, 1, ?)")
        .bind(thread)
        .bind(status)
        .bind(now())
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
}

/// Writes the words of one item into the table `words_<kind>` as the index has them, for items that nothing else would
/// put there.
pub async fn index_words(pool: &sqlx::SqlitePool, kind: &str, item: i64, text: &str) {
    let sql = format!("INSERT OR REPLACE INTO words_{kind} (rowid, text) VALUES (?, ?)");
    let words = kuang::memory::words::indexed(text);
    sqlx::query(sqlx::AssertSqlSafe(sql)).bind(item).bind(words).execute(pool).await.unwrap();
}

/// Finds each of the saved queries by a part of it, and looks whether SQLite goes through this index and reads no table from
/// end to end. Each entry is a name for the test, that part, and that index. `fine` are
/// the beginnings of steps that only go through what was found before.
pub async fn assert_plans(queries: &[(&str, &str, &str)], fine: &[&str]) {
    let t = store().await;
    let mut found = Vec::new();
    for file in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.sqlx")).unwrap() {
        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(file.unwrap().path()).unwrap()).unwrap();
        let query = saved["query"].as_str().unwrap();
        let Some((name, _, index)) = queries.iter().find(|(_, part, _)| query.contains(part)) else { continue };
        found.push(*name);
        let plan = sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {query}"));
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(plan).fetch_all(&t.pool).await.unwrap();
        let steps: Vec<String> = plan.into_iter().map(|(.., step)| step).collect();
        assert!(steps.iter().any(|step| step.contains(index)), "{name}: {steps:#?}");
        // They have only the judges that are wrong too often, a single row, and the judges of one answer.
        let is_fine = |step: &str| {
            step.ends_with("USING INDEX judge_rates_poor")
                || step == "SCAN followed"
                || step.starts_with("SCAN named VIRTUAL TABLE")
                || fine.iter().any(|fine| step.starts_with(fine))
        };
        let reads_all = |step: &str| step.starts_with("SCAN") || step.contains("TEMP B-TREE");
        assert!(!steps.iter().any(|step| reads_all(step) && !is_fine(step)), "{name}: {steps:#?}");
    }
    found.sort_unstable();
    let mut wanted = queries.iter().map(|(name, ..)| *name).collect::<Vec<_>>();
    wanted.sort_unstable();
    assert_eq!(found, wanted);
}

/// As if this judge had said yes to everything that it was asked in the wording `w`.
pub async fn is_poor(pool: &sqlx::SqlitePool, judge: &str) {
    let sql =
        "INSERT INTO judge_rates (judge, question, wording, good_accepted, good, bad_caught, bad, updated_at, is_poor)
               VALUES (?, 'answered', 'w', 10, 10, 0, 10, '2026-01-01T00:00:00Z', 1)";
    sqlx::query(sql).bind(judge).execute(pool).await.unwrap();
}

/// A task whose text Kuang has rewritten, as the loop of tasks leaves it, with the change in the log.
pub async fn rewritten_task(store: &Store, pool: &sqlx::SqlitePool, thread: i64) -> i64 {
    let task = NewTask {
        thread,
        content: "Look after the files".into(),
        schedule: None,
        mode: TaskMode::AutonomousSilent,
        prompt: Some("Read the new text.".into()),
        profile: None,
        outside: false,
        asked: None,
    };
    let now = time::OffsetDateTime::now_utc();
    let (Added::New(task) | Added::Already(task)) = store.add_task(task, now, "UTC").await.unwrap();
    let sql = "INSERT INTO changes (what, by, created_at) VALUES ('edited', 'regulator', ?)";
    let change = sqlx::query(sql).bind(now).execute(pool).await.unwrap().last_insert_rowid();
    let standing = |text: &str| {
        serde_json::json!({"status": "active", "reason": null, "content": "Look after the files", "prompt": text,
                           "outside": false, "cleared": false, "content_run": null, "prompt_run": null})
    };
    sqlx::query("INSERT INTO changed (change_id, kind, item, before, after) VALUES (?, 'task', ?, ?, ?)")
        .bind(change)
        .bind(task)
        .bind(standing("Read the old text.").to_string())
        .bind(standing("Read the new text.").to_string())
        .execute(pool)
        .await
        .unwrap();
    task
}

/// As the loop of skills leaves one that it has given up.
pub async fn suspend(pool: &sqlx::SqlitePool, name: &str) {
    let sql = "INSERT INTO acts (loop, item, act, measured, created_at)
               SELECT 'skills', id, 'suspend', '{\"uses\": 6, \"bad\": 5}', ? FROM skills WHERE name = ?";
    sqlx::query(sql).bind(time::OffsetDateTime::now_utc()).bind(name).execute(pool).await.unwrap();
    sqlx::query("UPDATE skills SET version_id = NULL WHERE name = ?").bind(name).execute(pool).await.unwrap();
}
