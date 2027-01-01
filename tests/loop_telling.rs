//! What the owner is told once a day of what the loops have changed, and where.

#![allow(clippy::unwrap_used)]

mod support;

use kuang::channels::{Arrived, ChannelName, ChatKind};
use kuang::evolution::loops::telling::{Telling, TellingParts};
use kuang::evolution::night::Window;
use kuang::memory::librarian::{Did, Job};
use kuang::store::Origin;
use serde_json::json;
use support::engine::{Fixture, engine, reply};
use support::model_server::Reply;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const NOON: OffsetDateTime = datetime!(2027-02-01 12:00 UTC);

fn job(f: &Fixture) -> Telling {
    Telling::new(TellingParts {
        store: f.store.store.clone(),
        owner: "Alice".into(),
        engine: f.engine.clone(),
        night: Window::default(),
        timezone: "UTC".into(),
    })
}

/// A memory that a loop has retired, with the change.
async fn retired(f: &Fixture, memory: i64) -> i64 {
    let pool = &f.store.pool;
    let sql = "INSERT INTO changes (what, by, created_at) VALUES ('deleted', 'regulator', ?)";
    let change = sqlx::query(sql).bind(NOON).execute(pool).await.unwrap().last_insert_rowid();
    let measured = json!({"uses": 6, "good": 1.0, "bad": 5.0, "line": 0.5, "certainty": 0.97, "last_run": 1});
    let sql =
        "INSERT INTO acts (loop, item, act, measured, change_id, created_at) VALUES ('memories', ?, 'retire', ?, ?, ?)";
    let query = sqlx::query(sql).bind(memory).bind(measured.to_string()).bind(change).bind(NOON);
    query.execute(pool).await.unwrap();
    change
}

/// The threads and the texts of all notices.
async fn told(f: &Fixture) -> Vec<(i64, String)> {
    let sql = "SELECT m.thread_id, m.content FROM messages m JOIN runs r ON r.id = m.run_id
               WHERE r.kind = 'notice' AND NOT m.hidden ORDER BY m.id";
    sqlx::query_as(sql).fetch_all(&f.store.pool).await.unwrap()
}

async fn written(f: &Fixture, thread: i64, text: &str) {
    f.server.reply(Reply::Text("Yes.".into()));
    let run = f.store.store.enqueue(thread, f.first(text)).await.unwrap();
    f.drive(&run).await;
}

#[tokio::test]
async fn it_is_told_once_a_day_in_the_chat_that_was_used_last() {
    let mut f = engine().await;
    let other = f.store.store.thread(f.store.user, Some("b"), Origin::Web).await.unwrap().id;
    written(&f, other, "Hello").await;
    written(&f, f.thread, "Hello").await;
    assert_eq!(job(&f).next(NOON).await.unwrap(), Did::Nothing);
    assert!(told(&f).await.is_empty());

    retired(&f, 7).await;
    job(&f).next(NOON).await.unwrap();
    let first = told(&f).await;
    assert_eq!((first.len(), first[0].0), (1, f.thread));
    assert!(first[0].1.contains("Memory 7 was retired. Of 6 uses 1 counted for it and 5 against it."), "{first:?}");

    // Neither again after a restart, nor twice on one day.
    f.store.reopen().await;
    f.restart(|_| {});
    job(&f).next(NOON + Duration::hours(1)).await.unwrap();
    retired(&f, 8).await;
    job(&f).next(NOON + Duration::hours(2)).await.unwrap();
    assert_eq!(told(&f).await.len(), 1);
    job(&f).next(NOON + Duration::DAY).await.unwrap();
    let second = told(&f).await;
    assert_eq!(second.len(), 2);
    assert!(second[1].1.contains("Memory 8") && !second[1].1.contains("Memory 7"), "{second:?}");
    job(&f).next(NOON + Duration::days(2)).await.unwrap();
    assert_eq!(told(&f).await.len(), 2);
}

#[tokio::test]
async fn a_dream_that_nothing_has_used_goes_without_a_word_and_a_new_recipe_does_not() {
    let f = engine().await;
    written(&f, f.thread, "Hello").await;
    retired(&f, 7).await;
    sqlx::query("UPDATE acts SET loop = 'dreams'").execute(&f.store.pool).await.unwrap();
    job(&f).next(NOON).await.unwrap();
    assert!(told(&f).await.is_empty());
    let change = retired(&f, 12).await;
    let measured = json!({"phase": "schema", "gone": 4, "best": 5, "good": 0.0, "bad": 12.0, "best_good": 6.0,
                          "best_bad": 2.0, "certainty": 0.99});
    let sql = "UPDATE acts SET loop = 'dreams', act = 'replace', measured = ? WHERE change_id = ?";
    sqlx::query(sql).bind(measured.to_string()).bind(change).execute(&f.store.pool).await.unwrap();
    job(&f).next(NOON).await.unwrap();
    let told = told(&f).await;
    let wanted = "For rules, recipe 12 took the place of recipe 4, made from recipe 5. Of what it has dreamt 0 of 12 was of \
                  use, and of recipe 5 6 of 8.";
    assert!(told.len() == 1 && told[0].1.contains(wanted), "{told:?}");
    assert!(!told[0].1.contains("Memory 7"), "{told:?}");
}

#[tokio::test]
async fn good_and_bad_after_it_rate_nothing() {
    let f = engine().await;
    written(&f, f.thread, "Hello").await;
    retired(&f, 7).await;
    job(&f).next(NOON).await.unwrap();
    assert_eq!(told(&f).await.len(), 1);
    let said = f.service().send(&f.user().await, f.thread, "/bad", None).await.unwrap();
    assert!(reply(said).contains("so there is nothing to rate"));
    let rated: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM verdicts").fetch_one(&f.store.pool).await.unwrap();
    assert_eq!(rated, 0);
}

#[tokio::test]
async fn nothing_is_told_at_night_or_of_what_was_undone_since() {
    let f = engine().await;
    written(&f, f.thread, "Hello").await;
    let change = retired(&f, 7).await;
    let night = datetime!(2027-02-01 03:00 UTC);
    assert_eq!(job(&f).next(night).await.unwrap(), Did::NotBefore(datetime!(2027-02-01 06:00 UTC)));
    let sql = "INSERT INTO changes (what, by, undoes, created_at) VALUES ('undone', 'owner', ?, ?)";
    sqlx::query(sql).bind(change).bind(NOON).execute(&f.store.pool).await.unwrap();
    job(&f).next(NOON).await.unwrap();
    assert!(told(&f).await.is_empty());
}

#[tokio::test]
async fn a_guest_who_has_written_last_is_told_nothing() {
    let f = engine().await;
    written(&f, f.thread, "Hello").await;
    let guest = f.user_named("eve").await;
    let theirs = f.store.store.thread(guest.id, None, Origin::Web).await.unwrap().id;
    written(&f, theirs, "Hello").await;
    retired(&f, 7).await;
    job(&f).next(NOON).await.unwrap();
    assert_eq!(told(&f).await.iter().map(|(thread, _)| *thread).collect::<Vec<_>>(), [f.thread]);
}

#[tokio::test]
async fn a_chat_of_a_messenger_gets_it_once_through_the_outbox() {
    let f = engine().await;
    let store = &f.store.store;
    let arrived = Arrived {
        event: "first".into(),
        address: "!own:example.org".into(),
        chat_name: "Alice".into(),
        sender: "@alice:example.org".into(),
        kind: ChatKind::Owner,
        text: "Hello".into(),
        quoted: None,
        forwarded: false,
        media: Vec::new(),
        reaction: None,
        sent_at: support::pages::now(),
    };
    store.receive(ChannelName::Matrix, &[arrived], None).await.unwrap();
    let chat = support::chats_with_received(store, support::pages::now()).await[0];
    let thread: i64 = sqlx::query_scalar("SELECT thread_id FROM chats WHERE id = ?")
        .bind(chat)
        .fetch_one(&f.store.pool)
        .await
        .unwrap();
    written(&f, thread, "Hello").await;
    store.collect(NOON, None).await.unwrap();
    retired(&f, 7).await;
    job(&f).next(NOON).await.unwrap();
    store.collect(NOON, None).await.unwrap();
    store.collect(NOON, None).await.unwrap();
    let sent: Vec<String> = sqlx::query_scalar("SELECT content FROM outbox WHERE content LIKE '%Memory 7%'")
        .fetch_all(&f.store.pool)
        .await
        .unwrap();
    assert_eq!(sent.len(), 1, "{sent:?}");
}

#[tokio::test]
async fn what_became_of_a_task_was_told_in_its_own_chat_and_is_not_told_again() {
    let f = engine().await;
    written(&f, f.thread, "Hello").await;
    retired(&f, 7).await;
    sqlx::query("UPDATE acts SET loop = 'tasks', act = 'pause'").execute(&f.store.pool).await.unwrap();
    job(&f).next(NOON).await.unwrap();
    assert!(told(&f).await.is_empty());
}
