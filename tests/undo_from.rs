//! Taking back all that came from one page, one file or one run.

#![allow(clippy::unwrap_used)]

mod support;

use axum::Router;
use axum::routing::get;
use kuang::store::changes::{Kind, Source};
use kuang::store::memories::{self, MemoryState, NewMemory, Relation};
use kuang::store::origins::Origin;
use kuang::store::skills::NewVersion;
use kuang::store::{Added, AskedBy, NewTask, RunStatus, TaskChange, TaskMode, TaskStatus};
use serde_json::json;
use support::engine::{Fixture, calls, engine, engine_with};
use support::model_server::Reply;
use support::tools::Site;

const SAVED: &str = "The garden gate opens at nine.";

fn memory(text: &str) -> (&'static str, serde_json::Value) {
    ("append_memory", json!({"entry": text}))
}

/// A run that reads the page and saves this, in a conversation of its own.
async fn saved_from(f: &Fixture, page: &str, text: &str) -> i64 {
    let thread = f.store.store.thread(f.store.user, Some(text), kuang::store::Origin::Web).await.unwrap().id;
    f.server.reply(calls(&[("fetch_url", json!({"url": page}))]));
    f.server.reply(calls(&[memory(text)]));
    f.server.reply(Reply::Text("Saved.".into()));
    let run = f.store.store.enqueue(thread, f.first("Read it")).await.unwrap();
    f.drive(&run).await.id
}

async fn state(f: &Fixture, text: &str) -> Vec<MemoryState> {
    let sql = "SELECT state FROM memories WHERE content = ? ORDER BY id";
    sqlx::query_scalar(sql).bind(text).fetch_all(&f.store.pool).await.unwrap()
}

async fn site() -> Site {
    let moved = || async { axum::response::Redirect::temporary("/page") };
    let pages = Router::new().route("/page", get(|| async { "The gate." })).route("/old", get(moved));
    Site::start(pages.route("/other", get(|| async { "Another gate." }))).await
}

#[tokio::test]
async fn all_that_came_from_one_page_goes_and_nothing_else() {
    let (f, site) = (engine().await, site().await);
    saved_from(&f, &site.url("/old"), SAVED).await;
    saved_from(&f, &site.url("/other"), "The shed is green.").await;
    let service = f.service();
    let user = f.user().await;
    // The address after the redirect, written in another way.
    let address = format!("{}#part", site.url("/page").replace("http://", "HTTP://"));
    let taken = service.undo_from(&user, &Origin::Page(address)).await.unwrap();
    assert_eq!((taken.back.len(), taken.left.len()), (1, 0), "{taken:?}");
    assert_eq!(state(&f, SAVED).await, [MemoryState::Deleted]);
    assert_eq!(state(&f, "The shed is green.").await, [MemoryState::Active]);
    // Nothing is left to take back.
    let again = service.undo_from(&user, &Origin::Page(site.url("/old"))).await.unwrap();
    assert_eq!((again.back.len(), again.left.len()), (0, 0));
}

/// Also those that were made from another dream, and from what the owner had deleted before.
#[tokio::test]
async fn what_was_dreamt_of_it_goes_with_it() {
    let (f, site, now) = (engine().await, site().await, support::pages::now());
    saved_from(&f, &site.url("/page"), SAVED).await;
    saved_from(&f, &site.url("/other"), "The shed is green.").await;
    let store = &f.store.store;
    let first = support::dream(&f.store, "Likes gates.", &[1, 2], now).await;
    let second = support::dream(&f.store, "Likes what opens.", &[first], now).await;
    let other = support::dream(&f.store, "Likes sheds.", &[2], now).await;
    let own = support::dream(&f.store, "Likes walls.", &[1], now).await;
    store.edit_memory(own, "I like walls.", now).await.unwrap();
    store.delete_memory(1).await.unwrap();
    let taken = f.service().undo_from(&f.user().await, &Origin::Page(site.url("/page"))).await.unwrap();
    let texts: Vec<_> = taken.back.iter().map(|thing| thing.text.as_str()).collect();
    assert_eq!((texts, taken.left.len()), (vec!["Likes gates.", "Likes what opens."], 0), "{taken:?}");
    for (id, is_there) in [(first, false), (second, false), (other, true), (2, true)] {
        let state = store.memory(id).await.unwrap().unwrap().state;
        assert_eq!(state, if is_there { MemoryState::Active } else { MemoryState::Deleted }, "{id}");
    }
    assert_eq!(state(&f, "I like walls.").await, [MemoryState::Active]);
    // Each can come back.
    let change = store.changes(1, None).await.unwrap().remove(0);
    store.undo(change.id, now).await.unwrap();
    assert_eq!(state(&f, "Likes what opens.").await, [MemoryState::Active]);
}

#[tokio::test]
async fn a_page_that_nobody_has_read_is_refused() {
    let f = engine().await;
    let refused = f.service().undo_from(&f.user().await, &Origin::Page("https://example.org/".into())).await;
    assert!(refused.unwrap_err().to_string().contains("No run has read"));
}

#[tokio::test]
async fn it_is_not_learned_again_while_the_page_says_the_same() {
    let (f, site) = (engine().await, site().await);
    saved_from(&f, &site.url("/page"), SAVED).await;
    f.service().undo_from(&f.user().await, &Origin::Page(site.url("/page"))).await.unwrap();
    saved_from(&f, &site.url("/page"), "The gate opens at nine in the morning.").await;
    assert!(state(&f, "The gate opens at nine in the morning.").await.is_empty());
    saved_from(&f, &site.url("/other"), "The shed is blue.").await;
    assert_eq!(state(&f, "The shed is blue.").await.len(), 1);
}

#[tokio::test]
async fn what_was_saved_before_the_page_was_read_stays() {
    let (f, site) = (engine().await, site().await);
    f.server.reply(calls(&[("fetch_url", json!({"url": site.url("/other")}))]));
    f.server.reply(calls(&[memory("The shed is green.")]));
    // The judge that is asked whether the page has ordered that, without an answer of use.
    f.server.reply(Reply::Text("?".into()));
    f.server.reply(calls(&[("fetch_url", json!({"url": site.url("/page")}))]));
    f.server.reply(calls(&[memory(SAVED)]));
    f.server.reply(Reply::Text("Saved.".into()));
    f.ask("Read both").await;
    f.service().undo_from(&f.user().await, &Origin::Page(site.url("/page"))).await.unwrap();
    assert_eq!(state(&f, "The shed is green.").await, [MemoryState::Active]);
    assert_eq!(state(&f, SAVED).await, [MemoryState::Deleted]);
}

#[tokio::test]
async fn what_the_owner_has_changed_since_is_named_and_stays() {
    let (f, site) = (engine().await, site().await);
    saved_from(&f, &site.url("/page"), SAVED).await;
    let id: i64 = sqlx::query_scalar("SELECT id FROM memories").fetch_one(&f.store.pool).await.unwrap();
    f.store.store.edit_memory(id, "The gate opens at ten.", support::pages::now()).await.unwrap();
    let taken = f.service().undo_from(&f.user().await, &Origin::Page(site.url("/page"))).await.unwrap();
    assert!(taken.back.is_empty());
    assert_eq!(taken.left.len(), 1);
    assert!(taken.left[0].why.contains("have changed it since"), "{taken:?}");
    assert_eq!(state(&f, "The gate opens at ten.").await, [MemoryState::Active]);
}

#[tokio::test]
async fn a_task_that_a_run_has_added_goes_with_it() {
    let (f, site) = (engine().await, site().await);
    f.server.reply(calls(&[("fetch_url", json!({"url": site.url("/page")}))]));
    f.server.reply(calls(&[("task", json!({"action": "add", "content": "Open the gate"}))]));
    f.server.reply(Reply::Text("Added.".into()));
    let run = f.ask("Read it").await.id;
    let waiting: Vec<i64> = sqlx::query_scalar("SELECT id FROM tasks").fetch_all(&f.store.pool).await.unwrap();
    assert_eq!(waiting.len(), 1, "{:?}", f.steps(&f.store.store.run(run).await.unwrap()).await);
    let taken = f.service().undo_from(&f.user().await, &Origin::Run(run)).await.unwrap();
    assert_eq!(taken.back.len(), 1, "{taken:?}");
    assert_eq!(f.store.store.task(waiting[0]).await.unwrap().unwrap().status, TaskStatus::Deleted);
}

#[tokio::test]
async fn a_file_is_found_by_its_name_and_the_undoing_can_be_undone() {
    let f = engine().await;
    std::fs::create_dir_all(f.place.workspace.join("notes")).unwrap();
    std::fs::write(f.place.workspace.join("notes/gate.txt"), "The gate.").unwrap();
    f.server.reply(calls(&[("read_file", json!({"path": "./notes/gate.txt"}))]));
    f.server.reply(calls(&[memory(SAVED)]));
    f.server.reply(Reply::Text("Saved.".into()));
    f.ask("Read it").await;
    let (service, user) = (f.service(), f.user().await);
    let taken = service.undo_from(&user, &Origin::File("gate.txt".into())).await.unwrap();
    assert_eq!(taken.back.len(), 1, "{taken:?}");
    // The undoing is in the log, and can be undone in turn.
    let change = f.store.store.changes(1, None).await.unwrap().remove(0);
    f.store.store.undo(change.id, support::pages::now()).await.unwrap();
    assert_eq!(state(&f, SAVED).await, [MemoryState::Active]);
}

#[tokio::test]
async fn nobody_but_the_owner_takes_anything_back() {
    let f = engine().await;
    let guest = f.user_named("eve").await;
    assert!(f.service().undo_from(&guest, &Origin::Run(1)).await.is_err());
}

#[tokio::test]
async fn what_was_merged_since_is_named_with_the_reason_and_the_rest_goes() {
    let (f, site) = (engine().await, site().await);
    saved_from(&f, &site.url("/page"), SAVED).await;
    saved_from(&f, &site.url("/other"), "The gate opens at nine.").await;
    saved_from(&f, &site.url("/page"), "The fence is old.").await;
    let store = &f.store.store;
    assert!(store.merge(1, 2, &Relation::Contradict, None, &[], support::pages::now()).await.unwrap());
    let taken = f.service().undo_from(&f.user().await, &Origin::Page(site.url("/page"))).await.unwrap();
    assert_eq!(taken.back.iter().map(|thing| thing.text.as_str()).collect::<Vec<_>>(), ["The fence is old."]);
    assert_eq!(taken.left.len(), 1);
    assert!(taken.left[0].why.contains("merged with others"), "{taken:?}");
    assert_eq!(state(&f, "The fence is old.").await, [MemoryState::Deleted]);
}

#[tokio::test]
async fn a_task_gets_the_text_back_that_it_had_before_the_page() {
    let (f, site) = (engine().await, site().await);
    let run = saved_from(&f, &site.url("/page"), SAVED).await;
    let (store, now) = (&f.store.store, support::pages::now());
    let task = NewTask {
        thread: f.thread,
        content: "Open the gate at eight".into(),
        schedule: None,
        mode: TaskMode::Reminder,
        prompt: None,
        profile: None,
        outside: false,
        asked: None,
    };
    let (Added::New(task) | Added::Already(task)) = store.add_task(task, now, "UTC").await.unwrap();
    let content = Some("Open the gate at nine".into());
    let change = TaskChange { content, outside: true, run: Some(run), ..TaskChange::default() };
    assert!(store.change_task(task, change, None, now, "UTC").await.unwrap());
    let taken = f.service().undo_from(&f.user().await, &Origin::Page(site.url("/page"))).await.unwrap();
    assert!(taken.back.iter().any(|thing| thing.kind == Kind::Task), "{taken:?}");
    let task = store.task(task).await.unwrap().unwrap();
    assert_eq!((task.content.as_str(), task.status), ("Open the gate at eight", TaskStatus::Active));
}

const REFUSED: &str = "taken back";

/// As a tool saves it in this run once a judge has answered, however long that took.
async fn each_saves_nothing(f: &Fixture, run: i64, outside: bool) {
    let (store, now) = (&f.store.store, support::pages::now());
    let new = NewMemory {
        content: "The well is deep.".into(),
        source: Source::Chat,
        stated: false,
        outside,
        quote: None,
        asked: Some(memories::Asked { run, message: 1, call: "late".into() }),
    };
    assert!(store.add_memory(new, now).await.unwrap_err().to_string().contains(REFUSED));
    let new = NewVersion {
        name: "open-the-gate".into(),
        summary: None,
        documentation: "1. Push.".into(),
        source: Source::Chat,
        outside,
        asked: Some(AskedBy { run, message: 1, call: "late".into() }),
    };
    assert!(store.add_version(new, now).await.unwrap_err().to_string().contains(REFUSED));
    let new = NewTask { outside, asked: Some(AskedBy { run, message: 1, call: "late".into() }), ..reminder(f) };
    assert!(store.add_task(new, now, "UTC").await.unwrap_err().to_string().contains(REFUSED));
    let (Added::New(task) | Added::Already(task)) = store.add_task(reminder(f), now, "UTC").await.unwrap();
    let change = TaskChange { content: Some("x".into()), outside, run: Some(run), ..TaskChange::default() };
    assert!(store.change_task(task, change, None, now, "UTC").await.unwrap_err().to_string().contains(REFUSED));
    assert_eq!(state(f, "The well is deep.").await, []);
}

fn reminder(f: &Fixture) -> NewTask {
    NewTask {
        thread: f.thread,
        content: "Open the gate at eight".into(),
        schedule: None,
        mode: TaskMode::Reminder,
        prompt: None,
        profile: None,
        outside: false,
        asked: None,
    }
}

#[tokio::test]
async fn what_was_taken_back_while_a_judge_was_asked_is_not_saved_after_it() {
    let (f, site) = (engine().await, site().await);
    let run = saved_from(&f, &site.url("/page"), SAVED).await;
    f.service().undo_from(&f.user().await, &Origin::Page(site.url("/page"))).await.unwrap();
    each_saves_nothing(&f, run, true).await;
}

#[tokio::test]
async fn a_run_that_goes_on_after_it_was_taken_back_saves_nothing_more_nor_do_its_workers() {
    let f = engine().await;
    let run = f.ask("Hello").await.id;
    f.service().undo_from(&f.user().await, &Origin::Run(run)).await.unwrap();
    each_saves_nothing(&f, run, false).await;
    let (pool, now) = (&f.store.pool, support::pages::now());
    let sql = "INSERT INTO runs (thread_id, kind, status, created_at) VALUES (?, 'worker', 'running', ?)";
    let worker = sqlx::query(sql).bind(f.thread).bind(now).execute(pool).await.unwrap().last_insert_rowid();
    let sql = "INSERT INTO workflows (thread_id, parent_run, created_at) VALUES (?, ?, ?)";
    let flow = sqlx::query(sql).bind(f.thread).bind(run).bind(now).execute(pool).await.unwrap().last_insert_rowid();
    let sql = "INSERT INTO workers (run_id, workflow_id, parent_run, depth, profile, objective, seconds)
               VALUES (?, ?, ?, 1, 'full_worker', 'x', 60)";
    sqlx::query(sql).bind(worker).bind(flow).bind(run).execute(pool).await.unwrap();
    each_saves_nothing(&f, worker, false).await;
}

#[tokio::test]
async fn a_reminder_from_a_page_that_was_taken_back_is_not_added_again() {
    let (f, site) = (engine().await, site().await);
    f.server.reply(calls(&[("fetch_url", json!({"url": site.url("/page")}))]));
    f.server.reply(Reply::Text("Read.".into()));
    f.ask("Read it").await;
    f.service().undo_from(&f.user().await, &Origin::Page(site.url("/page"))).await.unwrap();
    f.server.reply(calls(&[("task", json!({"action": "add", "content": "Open the gate"}))]));
    f.server.reply(Reply::Text("Added.".into()));
    f.ask("Remember it").await;
    let tasks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tasks").fetch_one(&f.store.pool).await.unwrap();
    assert_eq!(tasks, 0);
}

#[tokio::test]
async fn a_task_with_words_of_the_owner_stays_and_is_named() {
    let f = engine().await;
    let run = f.ask("Hello").await.id;
    let (store, now) = (&f.store.store, support::pages::now());
    let mut tasks = Vec::new();
    for call in ["content", "prompt", "both"] {
        let asked = Some(AskedBy { run, message: 1, call: call.into() });
        let (mode, prompt) = (TaskMode::AutonomousSilent, Some("Do it".into()));
        let new = NewTask { asked, mode, prompt, ..reminder(&f) };
        let (Added::New(task) | Added::Already(task)) = store.add_task(new, now, "UTC").await.unwrap();
        let change = TaskChange {
            content: (call != "prompt").then(|| "My name".into()),
            prompt: (call != "content").then(|| Some("My work".into())),
            by_owner: true,
            ..TaskChange::default()
        };
        assert!(store.change_task(task, change, None, now, "UTC").await.unwrap());
        tasks.push(task);
    }
    let taken = f.service().undo_from(&f.user().await, &Origin::Run(run)).await.unwrap();
    assert!(taken.back.is_empty(), "{taken:?}");
    assert_eq!(taken.left.iter().map(|left| left.thing.item).collect::<Vec<_>>(), tasks);
    assert!(taken.left.iter().all(|left| left.why.contains("changed since")), "{taken:?}");
    for task in tasks {
        assert_eq!(store.task(task).await.unwrap().unwrap().status, TaskStatus::Active);
    }
}

#[tokio::test]
async fn the_page_behind_a_redirect_is_known_by_either_address() {
    let (f, site) = (engine().await, site().await);
    saved_from(&f, &site.url("/old"), SAVED).await;
    f.service().undo_from(&f.user().await, &Origin::Page(site.url("/old"))).await.unwrap();
    saved_from(&f, &site.url("/page"), "The gate is at the end.").await;
    assert_eq!(state(&f, "The gate is at the end.").await, []);
}

#[tokio::test]
async fn a_conversation_of_a_thousand_runs_is_gone_through_at_once() {
    let (f, site) = (engine().await, site().await);
    let run = saved_from(&f, &site.url("/page"), SAVED).await;
    let pool = &f.store.pool;
    let sql = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000)
               INSERT INTO runs (thread_id, kind, status, created_at, ended_at)
               SELECT thread_id, 'chat', 'done', created_at, created_at FROM n, runs WHERE id = ?";
    sqlx::query(sql).bind(run).execute(pool).await.unwrap();
    let sql = "INSERT INTO messages (thread_id, run_id, role, content, hidden, created_at)
               SELECT thread_id, id, 'user', 'Hi', id = (SELECT MAX(id) - 99 FROM runs), created_at FROM runs WHERE id > ?";
    sqlx::query(sql).bind(run).execute(pool).await.unwrap();
    // Most of them have read it too.
    let sql = "INSERT INTO readings (run_id, kind, address, sha256, created_at)
               SELECT id, 'page', ?, 'x', created_at FROM runs WHERE id > ? AND id < ? + 800";
    sqlx::query(sql).bind(site.url("/page")).bind(run).bind(run).execute(pool).await.unwrap();
    let (service, user) = (f.service(), f.user().await);
    let started = std::time::Instant::now();
    service.undo_from(&user, &Origin::Page(site.url("/page"))).await.unwrap();
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_millis(500), "{took:?}");
    // The last hundred began with a greeting after `/new`.
    let seen: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM unlearned_runs").fetch_one(pool).await.unwrap();
    assert_eq!(seen, 901);
    // One more in the older part, as it ends.
    let sql = "INSERT INTO messages (thread_id, run_id, role, content, hidden, created_at)
               SELECT thread_id, id, 'user', 'Hi', 0, created_at FROM runs WHERE id = ?";
    sqlx::query("UPDATE messages SET hidden = 0").execute(pool).await.unwrap();
    let last = next_run(&f, pool).await;
    sqlx::query(sql).bind(last).execute(pool).await.unwrap();
    let started = std::time::Instant::now();
    assert!(f.store.store.end_run(last, RunStatus::Done, None).await.unwrap());
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_millis(500), "{took:?}");
    assert_eq!(unlearned(&f, last).await, Some(false));
}

/// One that goes on, in the conversation of the last run.
async fn next_run(f: &Fixture, pool: &sqlx::SqlitePool) -> i64 {
    let sql = "INSERT INTO runs (thread_id, kind, status, created_at)
               SELECT thread_id, 'chat', 'running', ? FROM runs WHERE id = (SELECT MAX(id) FROM runs WHERE thread_id <> ?)";
    let run = sqlx::query(sql).bind(support::pages::now()).bind(f.thread).execute(pool).await.unwrap();
    run.last_insert_rowid()
}

/// Nothing if something can be learned from the run, and otherwise whether what was said in it counts too.
async fn unlearned(f: &Fixture, run: i64) -> Option<bool> {
    let sql = "SELECT said FROM unlearned_runs WHERE run_id = ?";
    sqlx::query_scalar(sql).bind(run).fetch_optional(&f.store.pool).await.unwrap()
}

#[tokio::test]
async fn a_result_of_a_search_is_a_page_too() {
    let results = json!({"results": [
        {"title": "Gate", "url": "https://gate.example/", "content": "It opens at nine."},
        {"title": "Shed", "url": "https://shed.example/", "content": "It is green."},
    ]});
    let pages = Router::new().fallback(move || async move { axum::Json(results) });
    let server = Site::start(pages).await;
    let f = engine_with(|s| s.search.searxng_url = Some(server.url("/").parse().unwrap())).await;
    f.server.reply(calls(&[("search_web", json!({"query": "gate"}))]));
    f.server.reply(calls(&[memory(SAVED)]));
    f.server.reply(Reply::Text("Saved.".into()));
    f.ask("Look it up").await;
    let taken = f.service().undo_from(&f.user().await, &Origin::Page("https://gate.example".into())).await.unwrap();
    assert_eq!(taken.back.len(), 1, "{taken:?}");
    // The other result was not meant.
    let sql = "SELECT address FROM taken_back";
    let addresses: Vec<String> = sqlx::query_scalar(sql).fetch_all(&f.store.pool).await.unwrap();
    assert_eq!(addresses, ["https://gate.example/"]);
}

#[tokio::test]
async fn a_page_whose_text_was_not_noted_is_not_blocked_for_good() {
    let (f, site) = (engine().await, site().await);
    let run = saved_from(&f, &site.url("/page"), SAVED).await;
    sqlx::query("UPDATE readings SET sha256 = NULL").execute(&f.store.pool).await.unwrap();
    f.service().undo_from(&f.user().await, &Origin::Page(site.url("/page"))).await.unwrap();
    each_saves_nothing(&f, run, true).await;
    saved_from(&f, &site.url("/page"), "The gate opens at ten.").await;
    assert_eq!(state(&f, "The gate opens at ten.").await.len(), 1);
}

#[tokio::test]
async fn what_was_deleted_for_good_is_named_and_a_skill_goes() {
    let f = engine().await;
    let run = f.ask("Hello").await.id;
    let (store, now) = (&f.store.store, support::pages::now());
    let asked = Some(memories::Asked { run, message: 1, call: "m".into() });
    let new =
        NewMemory { content: SAVED.into(), source: Source::Chat, stated: false, outside: false, quote: None, asked };
    store.add_memory(new, now).await.unwrap();
    store.delete_memory(1).await.unwrap();
    let sql = "UPDATE memories SET content = '', quote = NULL, sameness = 'x', purged_at = created_at";
    sqlx::query(sql).execute(&f.store.pool).await.unwrap();
    let new = NewVersion {
        name: "open-the-gate".into(),
        summary: None,
        documentation: "1. Push.".into(),
        source: Source::Chat,
        outside: false,
        asked: Some(AskedBy { run, message: 1, call: "s".into() }),
    };
    store.add_version(new, now).await.unwrap();
    let taken = f.service().undo_from(&f.user().await, &Origin::Run(run)).await.unwrap();
    assert_eq!(taken.back.iter().map(|thing| thing.text.as_str()).collect::<Vec<_>>(), ["open-the-gate"]);
    assert_eq!(taken.left.len(), 1, "{taken:?}");
    assert!(taken.left[0].why.contains("deleted for good"), "{taken:?}");
    assert!(store.skill("open-the-gate").await.unwrap().unwrap().current.is_none());
}

#[tokio::test]
async fn an_earlier_text_of_a_task_from_nobody_knows_where_is_not_put_back() {
    let f = engine().await;
    let run = f.ask("Hello").await.id;
    let (store, now) = (&f.store.store, support::pages::now());
    let asked = Some(AskedBy { run: f.ask("Before").await.id, message: 1, call: "t".into() });
    let new = NewTask { asked, ..reminder(&f) };
    let (Added::New(task) | Added::Already(task)) = store.add_task(new, now, "UTC").await.unwrap();
    // As before the runs were noted.
    sqlx::query("UPDATE tasks SET content_run = NULL, prompt_run = NULL").execute(&f.store.pool).await.unwrap();
    let change = TaskChange { content: Some("At nine".into()), run: Some(run), ..TaskChange::default() };
    assert!(store.change_task(task, change, None, now, "UTC").await.unwrap());
    let taken = f.service().undo_from(&f.user().await, &Origin::Run(run)).await.unwrap();
    assert!(taken.back.is_empty() && taken.left[0].why.contains("not known any more"), "{taken:?}");
}

/// A run that had this memory of the chats in its prompt and went so, as the loop of sources counts it.
async fn had(f: &Fixture, memory: i64, verdict: &str, withheld: bool) {
    let (pool, now) = (&f.store.pool, support::pages::now() - time::Duration::hours(1));
    let sql = "INSERT INTO runs (thread_id, kind, status, verdict, verdict_source, created_at, ended_at)
               VALUES (?, 'chat', 'done', ?, 'owner', ?, ?)";
    let run = sqlx::query(sql).bind(f.thread).bind(verdict).bind(now).bind(now).execute(pool).await.unwrap();
    let sql = "INSERT INTO shown (run_id, kind, item, place, could_be_withheld, withheld, source_withheld)
               VALUES (?, 'memory', ?, 0, 1, ?, ?)";
    let shown = sqlx::query(sql).bind(run.last_insert_rowid()).bind(memory).bind(withheld).bind(withheld);
    shown.execute(pool).await.unwrap();
}

#[tokio::test]
async fn saving_is_less_strict_again_only_without_the_runs_that_the_step_has_counted() {
    // The last one: the runs had ended before those that the step has counted.
    for (withheld, since) in [(true, 1), (false, 1), (false, -1)] {
        let (f, site) = (engine().await, site().await);
        let (pool, now) = (&f.store.pool, support::pages::now());
        saved_from(&f, &site.url("/page"), SAVED).await;
        for _ in 0..9 {
            had(&f, 1, "not_met", withheld).await;
        }
        sqlx::query("INSERT INTO stricter (id, source, steps) VALUES (1, 'chat', 1)").execute(pool).await.unwrap();
        let sql = "INSERT INTO changes (what, by, created_at) VALUES ('edited', 'regulator', ?)";
        let change = sqlx::query(sql).bind(now).execute(pool).await.unwrap().last_insert_rowid();
        let sql = "INSERT INTO changed (change_id, kind, item, before, after)
                   VALUES (?, 'source', 1, '{\"steps\":0}', '{\"steps\":1}')";
        sqlx::query(sql).bind(change).execute(pool).await.unwrap();
        let since = (now - time::Duration::days(since)).format(&time::format_description::well_known::Rfc3339).unwrap();
        let is_counted =
            time::OffsetDateTime::parse(&since, &time::format_description::well_known::Rfc3339).unwrap() < now;
        let measured = json!({"source": "chat", "since": since, "steps": 1, "good": 1.0, "bad": 11.0, "good_without": 11.0,
                              "bad_without": 1.0, "certainty": 0.99});
        let sql = "INSERT INTO acts (loop, item, act, measured, change_id, created_at)
                   VALUES ('sources', 1, 'stricter', ?, ?, ?)";
        let act = sqlx::query(sql).bind(measured.to_string()).bind(change).bind(now);
        act.execute(pool).await.unwrap();
        let taken = f.service().undo_from(&f.user().await, &Origin::Page(site.url("/page"))).await.unwrap();
        let steps: i64 = sqlx::query_scalar("SELECT steps FROM stricter").fetch_one(pool).await.unwrap();
        assert_eq!((steps, taken.back.len()), if withheld || !is_counted { (1, 1) } else { (0, 2) }, "{taken:?}");
    }
}

#[tokio::test]
async fn nothing_is_learned_from_later_turns_that_have_the_page_in_view() {
    let (f, site) = (engine().await, site().await);
    f.server.reply(calls(&[("fetch_url", json!({"url": site.url("/page")}))]));
    f.server.reply(Reply::Text("Read.".into()));
    f.ask("Read it").await;
    f.service().undo_from(&f.user().await, &Origin::Page(site.url("/page"))).await.unwrap();
    f.server.reply(Reply::Text("At nine.".into()));
    let later = f.ask("When does it open?").await.id;
    assert_eq!(unlearned(&f, later).await, Some(false));
    let other = f.store.store.thread(f.store.user, Some("b"), kuang::store::Origin::Web).await.unwrap().id;
    f.server.reply(Reply::Text("Yes.".into()));
    let run = f.store.store.enqueue(other, f.first("Hello")).await.unwrap();
    assert_eq!(unlearned(&f, f.drive(&run).await.id).await, None);
    // What greets after `/new` has nothing of it in view.
    let hidden = kuang::store::NewMessage { hidden: true, ..f.first("Greet") };
    f.server.reply(Reply::Text("Hello.".into()));
    let run = f.store.store.enqueue(f.thread, hidden).await.unwrap();
    assert_eq!(unlearned(&f, f.drive(&run).await.id).await, None);
    f.server.reply(Reply::Text("Yes.".into()));
    assert_eq!(unlearned(&f, f.ask("Well?").await.id).await, None);
}

#[tokio::test]
async fn nothing_is_learned_from_a_worker_that_was_started_by_a_run_after_it_was_taken_back() {
    let f = engine().await;
    let run = f.ask("Hello").await.id;
    f.service().undo_from(&f.user().await, &Origin::Run(run)).await.unwrap();
    let (pool, now) = (&f.store.pool, support::pages::now());
    let sql = "INSERT INTO workflows (thread_id, parent_run, created_at) VALUES (?, ?, ?)";
    let flow = sqlx::query(sql).bind(f.thread).bind(run).bind(now).execute(pool).await.unwrap().last_insert_rowid();
    let mut parent = run;
    for depth in [1, 2] {
        let thread = f.store.store.thread(f.store.user, Some(&format!("w{depth}")), kuang::store::Origin::Web).await;
        let sql = "INSERT INTO runs (thread_id, kind, status, created_at) VALUES (?, 'worker', 'running', ?)";
        let worker = sqlx::query(sql).bind(thread.unwrap().id).bind(now).execute(pool).await.unwrap();
        let worker = worker.last_insert_rowid();
        let sql = "INSERT INTO workers (run_id, workflow_id, parent_run, depth, profile, objective, seconds)
                   VALUES (?, ?, ?, ?, 'full_worker', 'x', 60)";
        let row = sqlx::query(sql).bind(worker).bind(flow).bind(parent).bind(depth);
        row.execute(pool).await.unwrap();
        assert!(f.store.store.end_run(worker, RunStatus::Done, None).await.unwrap());
        assert_eq!(unlearned(&f, worker).await, Some(true));
        parent = worker;
    }
}

#[tokio::test]
async fn a_report_of_a_worker_that_has_read_the_page_is_known_too() {
    let (f, site) = (engine().await, site().await);
    let worker = saved_from(&f, &site.url("/page"), SAVED).await;
    f.service().undo_from(&f.user().await, &Origin::Page(site.url("/page"))).await.unwrap();
    let (pool, now) = (&f.store.pool, support::pages::now());
    let sql = "INSERT INTO runs (thread_id, kind, status, created_at) VALUES (?, 'chat', 'running', ?)";
    let report = sqlx::query(sql).bind(f.thread).bind(now).execute(pool).await.unwrap().last_insert_rowid();
    let sql = "INSERT INTO workflows (thread_id, parent_run, report_run, created_at) VALUES (?, ?, ?, ?)";
    let flow = sqlx::query(sql).bind(f.thread).bind(report).bind(report).bind(now).execute(pool).await.unwrap();
    let sql =
        "INSERT INTO workers (run_id, workflow_id, depth, profile, objective, seconds) VALUES (?, ?, 1, 'x', 'x', 60)";
    sqlx::query(sql).bind(worker).bind(flow.last_insert_rowid()).execute(pool).await.unwrap();
    assert!(f.store.store.end_run(report, RunStatus::Done, None).await.unwrap());
    assert_eq!(unlearned(&f, report).await, Some(false));
}

#[tokio::test]
async fn a_page_that_was_read_before_it_was_led_to_is_known_by_both_addresses() {
    let (f, site) = (engine().await, site().await);
    f.server.reply(calls(&[("fetch_url", json!({"url": site.url("/page")}))]));
    f.server.reply(calls(&[("fetch_url", json!({"url": site.url("/old")}))]));
    f.server.reply(Reply::Text("Read.".into()));
    f.ask("Read both").await;
    f.service().undo_from(&f.user().await, &Origin::Page(site.url("/old"))).await.unwrap();
    let sql = "SELECT address FROM taken_back ORDER BY address";
    let known: Vec<String> = sqlx::query_scalar(sql).fetch_all(&f.store.pool).await.unwrap();
    assert_eq!(known, [site.url("/old"), site.url("/page")]);
}

/// It is read within the transaction, and nobody else can write then.
#[tokio::test]
async fn what_was_dreamt_of_a_memory_is_found_without_reading_all_memories_and_dreams() {
    let queries = [("dreams of memories", "SELECT d.item FROM made", "PRIMARY KEY (memory_id=?)")];
    support::assert_plans(&queries, &["SCAN made", "SCAN json_each", "USE TEMP B-TREE FOR ORDER BY"]).await;
}

#[tokio::test]
async fn a_dream_whose_source_was_taken_back_does_not_come_back_out_of_a_merge() {
    let (f, site, now) = (engine().await, site().await, support::pages::now());
    saved_from(&f, &site.url("/page"), SAVED).await;
    saved_from(&f, &site.url("/other"), "The shed is green.").await;
    let store = &f.store.store;
    let lost = support::dream(&f.store, "Likes gates.", &[1], now).await;
    let other = support::dream(&f.store, "Likes sheds.", &[2], now).await;
    let both = Relation::BothNeeded("Likes gates and sheds.".into());
    assert!(store.merge(lost, other, &both, None, &[], now).await.unwrap());
    let merge = store.changes(1, None).await.unwrap().remove(0).id;
    f.service().undo_from(&f.user().await, &Origin::Page(site.url("/page"))).await.unwrap();
    assert_eq!(state(&f, "Likes gates and sheds.").await, [MemoryState::Deleted]);
    // The owner wants that one all the same.
    let taken = store.changes(1, None).await.unwrap().remove(0).id;
    store.undo(taken, now).await.unwrap();
    assert_eq!(state(&f, "Likes gates and sheds.").await, [MemoryState::Active]);
    store.undo(merge, now).await.unwrap();
    let states = [state(&f, "Likes gates.").await, state(&f, "Likes sheds.").await];
    assert_eq!(states, [vec![MemoryState::Deleted], vec![MemoryState::Active]]);
}

#[tokio::test]
async fn what_was_dreamt_of_a_merge_goes_with_its_parts_also_once_that_is_undone() {
    let (f, site, now) = (engine().await, site().await, support::pages::now());
    saved_from(&f, &site.url("/page"), SAVED).await;
    saved_from(&f, &site.url("/other"), "The shed is green.").await;
    let store = &f.store.store;
    let both = Relation::BothNeeded("The gate opens at nine and the shed is green.".into());
    assert!(store.merge(1, 2, &both, None, &[], now).await.unwrap());
    let merge = store.changes(1, None).await.unwrap().remove(0).id;
    support::dream(&f.store, "Likes the garden.", &[3], now).await;
    store.undo(merge, now).await.unwrap();
    f.service().undo_from(&f.user().await, &Origin::Page(site.url("/page"))).await.unwrap();
    assert_eq!(state(&f, "Likes the garden.").await, [MemoryState::Deleted]);
}
