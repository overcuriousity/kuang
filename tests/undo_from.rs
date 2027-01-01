//! Taking back all that came from one page, one file or one run.

#![allow(clippy::unwrap_used)]

mod support;

use axum::Router;
use axum::routing::get;
use kuang::store::changes::Kind;
use kuang::store::memories::MemoryState;
use kuang::store::memories::Relation;
use kuang::store::origins::Origin;
use kuang::store::{Added, NewTask, TaskChange, TaskMode, TaskStatus};
use serde_json::json;
use support::engine::{Fixture, calls, engine};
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
