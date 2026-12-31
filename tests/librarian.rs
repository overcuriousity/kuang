//! The loop that keeps the search index up to date, and the commands about it.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kuang::Error;
use kuang::config::Embeddings;
use kuang::memory::embed::Embedder;
use kuang::memory::librarian::{Did, Doubts, Job, LeftWaiting, Librarian, LibrarianParts, Messages, Vectors, boxed};
use kuang::memory::search::Search;
use kuang::store::changes::{Change, Undone, What};
use kuang::store::index::{IndexStatus, Indexed, MessageFilter};
use kuang::store::memories::{Added, MemoryState, NewMemory, Source};
use kuang::store::skills::{AddedVersion, NewVersion, SkillState, SkillVersion, VersionState};
use kuang::store::{Origin, Store};
use kuang::tools::path::marked;
use kuang::tools::redact::Redactor;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use support::engine::{Fixture, engine, engine_with, reply, run_id};
use support::llm::Waits;
use support::model_server::{ModelServer, Reply, Script};
use support::{TestStore, add_user, store};
use time::OffsetDateTime;
use tokio::time::Instant;
use url::Url;

const BOTH: [Indexed; 2] = [Indexed::Memory, Indexed::Skill];

fn embeddings(base_url: Url) -> Embeddings {
    Embeddings {
        base_url,
        api_key: None,
        model: "embeddinggemma-300m".into(),
        dimensions: None,
        batch: 32,
        max_chars: 2000,
        min_similarity: 0.3,
        merge_similarity: 0.8,
        query_prefix: String::new(),
        document_prefix: String::new(),
    }
}

fn vectors_of(store: &Store, settings: &Embeddings) -> Vectors {
    let embedder = Embedder::new(settings, Redactor::new([])).unwrap();
    Vectors::new(store.clone(), Arc::new(embedder), BOTH.to_vec(), Doubts::default())
}

/// Refuses each request with a text that says "unreadable".
fn endpoint(body: &Value) -> (Duration, Reply) {
    let texts: Vec<&str> = body["input"].as_array().unwrap().iter().map(|text| text.as_str().unwrap()).collect();
    if texts.iter().any(|text| text.contains("unreadable")) {
        return (Duration::ZERO, Reply::Status(400, r#"{"error": "cannot be read"}"#.into()));
    }
    let vector = |(index, text): (usize, &&str)| json!({"index": index, "embedding": [text.len(), 1.0]});
    let data: Vec<Value> = texts.iter().enumerate().map(vector).collect();
    (Duration::ZERO, Reply::Status(200, json!({"data": data}).to_string()))
}

fn broken(_: &Value) -> (Duration, Reply) {
    (Duration::ZERO, Reply::Status(500, "{}".into()))
}

async fn remember(store: &Store, content: &str, outside: bool) -> i64 {
    let content = content.to_owned();
    let memory = NewMemory { content, source: Source::Chat, stated: false, outside, quote: None, asked: None };
    match store.add_memory(memory, OffsetDateTime::now_utc()).await.unwrap() {
        Added::New(memory) => memory.id,
        Added::Known(known) => panic!("already there: {known:?}"),
    }
}

async fn skill(pool: &SqlitePool, name: &str, summary: &str) -> i64 {
    let sql = "INSERT INTO skills (name, state, created_at) VALUES (?, 'active', '2026-01-01 00:00:00+00:00')";
    let skill = sqlx::query(sql).bind(name).execute(pool).await.unwrap().last_insert_rowid();
    let sql = "INSERT INTO skill_versions (skill_id, version, summary, documentation, state, source, created_at)
               VALUES (?, 1, ?, 'Step by step.', 'approved', 'chat', '2026-01-01 00:00:00+00:00')";
    let version = sqlx::query(sql).bind(skill).bind(summary).execute(pool).await.unwrap().last_insert_rowid();
    let sql = "UPDATE skills SET version_id = ? WHERE id = ?";
    sqlx::query(sql).bind(version).bind(skill).execute(pool).await.unwrap();
    skill
}

/// Messages of a run in the thread of this user, each as its role, whether it is hidden, and its text.
async fn say(t: &TestStore, user: i64, thread: &str, messages: &[(&str, bool, &str)]) -> Vec<i64> {
    let thread = t.store.thread(user, Some(thread), Origin::Web).await.unwrap().id;
    let sql = "INSERT INTO runs (thread_id, kind, status, created_at) VALUES (?, 'chat', 'done', '')";
    let run = sqlx::query(sql).bind(thread).execute(&t.pool).await.unwrap().last_insert_rowid();
    in_run(&t.pool, thread, run, messages).await
}

async fn in_run(pool: &SqlitePool, thread: i64, run: i64, messages: &[(&str, bool, &str)]) -> Vec<i64> {
    let mut ids = Vec::new();
    for (role, hidden, content) in messages {
        let sql = "INSERT INTO messages (thread_id, run_id, role, hidden, content, created_at)
                   VALUES (?, ?, ?, ?, ?, '')";
        let message = sqlx::query(sql).bind(thread).bind(run).bind(role).bind(hidden).bind(content);
        ids.push(message.execute(pool).await.unwrap().last_insert_rowid());
    }
    ids
}

async fn numbers(pool: &SqlitePool, sql: &'static str) -> Vec<i64> {
    sqlx::query_scalar(sql).fetch_all(pool).await.unwrap()
}

async fn indexed(t: &TestStore) -> Vec<i64> {
    numbers(&t.pool, "SELECT rowid FROM words_messages ORDER BY rowid").await
}

async fn with_vectors(t: &TestStore) -> Vec<i64> {
    numbers(&t.pool, "SELECT item FROM vectors WHERE kind = 'memory' ORDER BY item").await
}

async fn found(store: &Store, text: &str) -> Vec<i64> {
    let search = Search::new(store.clone(), "alice", None);
    search.messages(text, 10, MessageFilter::default()).await.unwrap().into_iter().map(|found| found.item).collect()
}

/// Until the job has nothing left to do; how often it did something.
async fn finish(job: &impl Job) -> usize {
    for times in 0..100 {
        if job.next(OffsetDateTime::now_utc()).await.unwrap() == Did::Nothing {
            return times;
        }
    }
    panic!("the job does not end");
}

/// Until this query gives something else than 0.
async fn until(pool: &SqlitePool, sql: &'static str) {
    let start = std::time::Instant::now();
    while numbers(pool, sql).await == [0] {
        assert!(start.elapsed() < Duration::from_secs(10), "not yet: {sql}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn earlier_messages_are_indexed_once_across_restarts() {
    let mut t = store().await;
    let texts: Vec<String> = (0..1203).map(|n| format!("Message about topic{n}")).collect();
    let messages: Vec<_> = texts.iter().map(|text| ("user", false, text.as_str())).collect();
    let ids = say(&t, t.user, "a", &messages).await;

    let job = Messages::new(t.store.clone(), " Alice ");
    assert_eq!(job.next(OffsetDateTime::now_utc()).await.unwrap(), Did::Something);
    assert_eq!(indexed(&t).await, ids[..500], "500 at a time");

    t.reopen().await;
    assert_eq!(finish(&Messages::new(t.store.clone(), "alice")).await, 2);
    assert_eq!(indexed(&t).await, ids);
    assert_eq!(found(&t.store, "topic1100").await, [ids[1100]]);

    t.reopen().await;
    let new = say(&t, t.user, "a", &[("assistant", false, "An answer about giraffes")]).await;
    assert_eq!(finish(&Messages::new(t.store.clone(), "alice")).await, 1);
    assert_eq!(indexed(&t).await, [ids, new.clone()].concat());
    assert_eq!(found(&t.store, "giraffes").await, new);
}

#[tokio::test]
async fn a_guests_messages_are_not_indexed() {
    let t = store().await;
    let guest = add_user(&t.pool, "guest").await;
    say(&t, guest, "g", &[("user", false, "The guest likes giraffes")]).await;
    let own = [
        ("user", false, "I like giraffes"),
        ("assistant", false, "Giraffes are tall"),
        ("assistant", false, " \n"),
        ("tool", false, "giraffes.txt"),
        ("user", true, "A report about giraffes"),
    ];
    let ids = say(&t, t.user, "a", &own).await;
    let worker = support::worker_run(&t.pool, t.user, "w", "done").await;
    let thread = t.store.run(worker).await.unwrap().thread_id;
    in_run(&t.pool, thread, worker, &[("user", false, "Look for giraffes")]).await;

    finish(&Messages::new(t.store.clone(), "alice")).await;

    assert_eq!(indexed(&t).await, ids[..2]);
}

#[tokio::test]
async fn an_attachment_is_indexed_without_the_mark_around_it() {
    let t = store().await;
    let both = format!("Read this.\n\n{}", marked("attachment", "It is about giraffes."));
    let alone = marked("attachment", "Zebras");
    let ids = say(&t, t.user, "a", &[("user", false, &both), ("user", false, &alone)]).await;
    finish(&Messages::new(t.store.clone(), "alice")).await;
    assert_eq!(found(&t.store, "read").await, [ids[0]]);
    assert_eq!(found(&t.store, "giraffes").await, [ids[0]]);
    assert_eq!(found(&t.store, "zebras").await, [ids[1]]);
    for mark in ["outside", "attachment", "source"] {
        assert_eq!(found(&t.store, mark).await, Vec::<i64>::new(), "{mark}");
    }
}

#[tokio::test]
async fn many_long_messages_are_indexed_in_several_steps() {
    let t = store().await;
    let long = "giraffe ".repeat(50_000);
    let ids = say(&t, t.user, "a", &[("user", false, long.as_str()); 5]).await;
    assert_eq!(finish(&Messages::new(t.store.clone(), "alice")).await, 2);
    assert_eq!(indexed(&t).await, ids);
}

#[tokio::test]
async fn nothing_is_written_when_nothing_is_new() {
    let t = store().await;
    let guest = add_user(&t.pool, "guest").await;
    say(&t, t.user, "a", &[("user", false, "I like giraffes")]).await;
    say(&t, guest, "g", &[("user", false, "Me too")]).await;
    let job = Messages::new(t.store.clone(), "alice");
    finish(&job).await;
    // Of this connection, so it changes when another one has written.
    let mut db = t.pool.acquire().await.unwrap();
    let version = async |db: &mut sqlx::SqliteConnection| -> i64 {
        sqlx::query_scalar("PRAGMA data_version").fetch_one(db).await.unwrap()
    };
    let before = version(&mut db).await;
    assert_eq!(finish(&job).await, 0, "messages of guests are not looked at again");
    assert_eq!(version(&mut db).await, before);
}

#[tokio::test]
async fn a_changed_model_gives_new_vectors() {
    let (t, server) = (store().await, ModelServer::start().await);
    server.follow(endpoint);
    let ids =
        [remember(&t.store, "The user likes tea.", false).await, remember(&t.store, "Tom is a cat.", false).await];
    let waits = remember(&t.store, "This one waits for approval.", true).await;
    support::make_waiting(&t.pool, waits).await;
    let skill = skill(&t.pool, "backup", "Copies the files").await;
    let mut settings = embeddings(server.url());
    finish(&vectors_of(&t.store, &settings)).await;
    assert_eq!(with_vectors(&t).await, ids);
    assert_eq!(server.requests().len(), 2, "one for each kind");
    assert_eq!(finish(&vectors_of(&t.store, &settings)).await, 0);
    assert_eq!(server.requests().len(), 2);

    settings.dimensions = Some(2);
    finish(&vectors_of(&t.store, &settings)).await;

    assert_eq!(server.requests().len(), 4);
    let model = "embeddinggemma-300m@2";
    let items = async |kind, model| -> Vec<i64> {
        t.store.vectors(kind, model).await.unwrap().into_iter().map(|(item, _)| item).collect()
    };
    assert_eq!(items(Indexed::Memory, model).await, ids);
    assert_eq!(items(Indexed::Skill, model).await, [skill]);
    assert_eq!(items(Indexed::Memory, "embeddinggemma-300m").await, Vec::<i64>::new());
}

#[tokio::test]
async fn vectors_are_made_in_batches() {
    let (t, server) = (store().await, ModelServer::start().await);
    server.follow(endpoint);
    for n in 0..5 {
        remember(&t.store, &format!("The user has {n} cats."), false).await;
    }
    let settings = Embeddings { batch: 2, ..embeddings(server.url()) };
    assert_eq!(finish(&vectors_of(&t.store, &settings)).await, 3);
    let sizes: Vec<_> = server.requests().iter().map(|body| body["input"].as_array().unwrap().len()).collect();
    assert_eq!(sizes, [2, 2, 1]);
}

#[tokio::test]
async fn a_recording_that_was_not_heard_says_nothing_of_what_its_run_was_about() {
    let (t, server) = (store().await, ModelServer::start().await);
    server.follow(endpoint);
    for content in ["[Voice message that could not be transcribed]", "Water the moss."] {
        say(&t, t.user, content, &[("user", false, content), ("assistant", false, "Done.")]).await;
    }
    sqlx::query("UPDATE runs SET verdict = 'met'").execute(&t.pool).await.unwrap();
    while t.store.index_runs("alice", 10).await.unwrap() {}
    let embedder = Embedder::new(&embeddings(server.url()), Redactor::new([])).unwrap();
    let vectors = Vectors::new(t.store.clone(), Arc::new(embedder), vec![Indexed::Run], Doubts::default());
    finish(&vectors).await;
    let asked: Vec<Value> = server.requests().iter().map(|body| body["input"].clone()).collect();
    assert_eq!(asked, [json!(["Water the moss."])]);
}

#[tokio::test]
async fn a_refused_text_does_not_stop_the_others() {
    let (t, server) = (store().await, ModelServer::start().await);
    server.follow(endpoint);
    let refused = remember(&t.store, "This is unreadable for it.", false).await;
    let mut good = Vec::new();
    for n in 0..4 {
        good.push(remember(&t.store, &format!("The user has {n} cats."), false).await);
    }
    let settings = Embeddings { batch: 2, ..embeddings(server.url()) };
    let job = vectors_of(&t.store, &settings);
    finish(&job).await;
    assert_eq!(with_vectors(&t).await, good);

    let asked = server.requests().len();
    good.push(remember(&t.store, "The user likes tea.", false).await);
    finish(&job).await;
    assert_eq!(with_vectors(&t).await, good);
    assert_eq!(server.requests().len(), asked + 1, "the refused one is left out");

    job.start_over();
    server.follow(|body| endpoint(&json!({"input": vec!["x"; body["input"].as_array().unwrap().len()]})));
    finish(&job).await;
    assert_eq!(with_vectors(&t).await, [vec![refused], good].concat());
}

#[tokio::test]
async fn an_endpoint_that_refuses_everything_is_no_reason_to_leave_a_text_out() {
    let refuses = |_: &Value| (Duration::ZERO, Reply::Status(400, "{}".into()));
    // After a refusal each text could be the reason, so the probe is sent. A failure can pass.
    for (script, status, requests) in [(refuses as Script, 400, 2), (broken, 500, 1)] {
        let (t, server) = (store().await, ModelServer::start().await);
        server.follow(script);
        let ids =
            [remember(&t.store, "The user likes tea.", false).await, remember(&t.store, "Tom is a cat.", false).await];
        let job = vectors_of(&t.store, &embeddings(server.url()));
        let error = job.next(OffsetDateTime::now_utc()).await.unwrap_err().to_string();
        assert_eq!(error, format!("The embeddings endpoint answered with status {status}. Check its log."));
        assert_eq!(server.requests().len(), requests, "not each text alone");
        for _ in 0..5 {
            job.next(OffsetDateTime::now_utc()).await.unwrap_err();
        }
        server.follow(endpoint);
        finish(&job).await;
        assert_eq!(with_vectors(&t).await, ids);
    }
}

#[tokio::test]
async fn a_text_that_is_too_long_is_left_out_at_once() {
    fn too_large(body: &Value) -> (Duration, Reply) {
        if says(body, "tea") { (Duration::ZERO, Reply::Status(413, "{}".into())) } else { endpoint(body) }
    }
    fn too_many_tokens(body: &Value) -> (Duration, Reply) {
        let error = r#"{"error": {"message": "This model's maximum context length is 512 tokens."}}"#;
        if says(body, "tea") { (Duration::ZERO, Reply::Status(400, error.into())) } else { endpoint(body) }
    }
    for script in [too_large as Script, too_many_tokens] {
        let (t, server) = (store().await, ModelServer::start().await);
        server.follow(script);
        remember(&t.store, "The user likes tea.", false).await;
        let good = remember(&t.store, "Tom is a cat.", false).await;
        let job = vectors_of(&t.store, &embeddings(server.url()));
        assert_eq!(persist(&job).await, 0, "without a pause");
        assert_eq!(with_vectors(&t).await, [good]);
        assert_eq!(server.requests().iter().filter(|body| says(body, "tea")).count(), 2);
    }
}

#[tokio::test]
async fn a_batch_that_is_too_large_is_told_once() {
    fn takes_one(body: &Value) -> (Duration, Reply) {
        let is_large = body["input"].as_array().unwrap().len() > 1;
        if is_large || says(body, "endless") {
            (Duration::ZERO, Reply::Status(413, "{}".into()))
        } else {
            endpoint(body)
        }
    }
    let advice = "Lower max_chars or batch in app.memory.embeddings.";
    let (t, server, log) = (store().await, ModelServer::start().await, Waits::record());
    server.follow(takes_one);
    let job = vectors_of(&t.store, &Embeddings { batch: 2, ..embeddings(server.url()) });
    // Here a text is to blame, and that is said of the text.
    remember(&t.store, "An endless text.", false).await;
    remember(&t.store, "Tom is a cat.", false).await;
    persist(&job).await;
    assert_eq!(log.text().matches("has no vector").count(), 1, "{}", log.text());
    assert_eq!(log.text().matches("a batch of texts").count(), 0, "{}", log.text());

    for n in 0..4 {
        remember(&t.store, &format!("The user has {n} cats."), false).await;
    }
    persist(&job).await;
    assert_eq!(with_vectors(&t).await.len(), 5);
    let told: Vec<String> = log.text().lines().filter(|l| l.contains("a batch of texts")).map(str::to_owned).collect();
    assert!(told.len() == 1 && told[0].contains(advice), "{told:?}");
}

/// As a filter in front of the endpoint does it.
#[tokio::test]
async fn a_text_that_is_forbidden_does_not_stop_the_others() {
    fn forbids(body: &Value) -> (Duration, Reply) {
        if says(body, "tea") { (Duration::ZERO, Reply::Status(403, "{}".into())) } else { endpoint(body) }
    }
    let (t, server) = (store().await, ModelServer::start().await);
    server.follow(forbids);
    remember(&t.store, "The user likes tea.", false).await;
    let good = remember(&t.store, "Tom is a cat.", false).await;
    let job = vectors_of(&t.store, &embeddings(server.url()));
    assert_eq!(persist(&job).await, 4, "in the batch and three times alone");
    assert_eq!(with_vectors(&t).await, [good]);
}

#[tokio::test]
async fn a_refused_key_is_no_reason_to_leave_a_text_out() {
    let (t, server) = (store().await, ModelServer::start().await);
    server.follow(|_| (Duration::ZERO, Reply::Status(403, "{}".into())));
    let id = remember(&t.store, "The user likes tea.", false).await;
    let job = vectors_of(&t.store, &embeddings(server.url()));
    for _ in 0..6 {
        let error = job.next(OffsetDateTime::now_utc()).await.unwrap_err().to_string();
        assert_eq!(error, "The embeddings endpoint refused the key. Check api_key.");
    }
    server.follow(endpoint);
    finish(&job).await;
    assert_eq!(with_vectors(&t).await, [id]);
}

/// Whether one of the texts of the request says this.
fn says(body: &Value, word: &str) -> bool {
    body["input"].as_array().unwrap().iter().any(|text| text.as_str().unwrap().contains(word))
}

/// As the librarian does it after each pause: until nothing is left to do. How often there was an error.
async fn persist(job: &impl Job) -> usize {
    let mut errors = 0;
    for _ in 0..100 {
        match job.next(OffsetDateTime::now_utc()).await {
            Ok(Did::Nothing) => return errors,
            Ok(_) => {}
            Err(_) => errors += 1,
        }
    }
    panic!("the job does not end");
}

/// The first failure is that of the batch, the second that of the text alone.
#[tokio::test]
async fn a_failure_that_passes_leaves_no_text_without_a_vector() {
    const LIMIT: Duration = Duration::from_millis(500);
    fn times_out(body: &Value) -> (Duration, Reply) {
        static TIMES: AtomicUsize = AtomicUsize::new(0);
        let fails = says(body, "tea") && TIMES.fetch_add(1, Ordering::Relaxed) < 2;
        if fails { (LIMIT * 2, Reply::Empty) } else { endpoint(body) }
    }
    fn breaks_off(body: &Value) -> (Duration, Reply) {
        static TIMES: AtomicUsize = AtomicUsize::new(0);
        let fails = says(body, "tea") && TIMES.fetch_add(1, Ordering::Relaxed) < 2;
        if fails { (Duration::ZERO, Reply::Cut(10)) } else { endpoint(body) }
    }
    for script in [times_out as Script, breaks_off] {
        let (t, server) = (store().await, ModelServer::start().await);
        server.follow(script);
        let ids =
            [remember(&t.store, "The user likes tea.", false).await, remember(&t.store, "Tom is a cat.", false).await];
        let embedder = Embedder::with_limit(&embeddings(server.url()), Redactor::new([]), LIMIT).unwrap();
        let job = Vectors::new(t.store.clone(), Arc::new(embedder), BOTH.to_vec(), Doubts::default());
        job.next(OffsetDateTime::now_utc()).await.unwrap_err();
        assert_eq!(server.requests().len(), 1, "the other jobs have their turn first");
        assert_eq!(persist(&job).await, 1);
        assert_eq!(with_vectors(&t).await, ids);
    }
}

#[tokio::test]
async fn a_text_that_fails_again_and_again_is_left_out_in_the_end() {
    fn fails(body: &Value) -> (Duration, Reply) {
        if says(body, "tea") { broken(body) } else { endpoint(body) }
    }
    let (t, server) = (store().await, ModelServer::start().await);
    server.follow(fails);
    remember(&t.store, "The user likes tea.", false).await;
    let good = remember(&t.store, "Tom is a cat.", false).await;
    let job = vectors_of(&t.store, &embeddings(server.url()));
    assert_eq!(persist(&job).await, 4, "in the batch and three times alone");
    assert_eq!(with_vectors(&t).await, [good]);
    assert_eq!(server.requests().iter().filter(|body| says(body, "tea")).count(), 4);
}

#[tokio::test]
async fn a_text_that_crashes_the_endpoint_does_not_stop_the_others() {
    /// The one request after a crash finds the endpoint not ready yet.
    fn crashes(body: &Value) -> (Duration, Reply) {
        static DOWN: AtomicBool = AtomicBool::new(false);
        if DOWN.swap(false, Ordering::Relaxed) {
            return (Duration::ZERO, Reply::Status(503, "{}".into()));
        }
        if says(body, "crash") {
            DOWN.store(true, Ordering::Relaxed);
            return (Duration::ZERO, Reply::Cut(0));
        }
        endpoint(body)
    }
    let (t, server) = (store().await, ModelServer::start().await);
    server.follow(crashes);
    remember(&t.store, "This makes it crash.", false).await;
    let mut good = Vec::new();
    for n in 0..5 {
        good.push(remember(&t.store, &format!("The user has {n} cats."), false).await);
    }
    let job = vectors_of(&t.store, &Embeddings { batch: 3, ..embeddings(server.url()) });
    persist(&job).await;
    assert_eq!(with_vectors(&t).await, good);
    assert_eq!(server.requests().iter().filter(|body| says(body, "crash")).count(), 4);
}

/// Answers so late that something can happen before.
fn late(body: &Value) -> (Duration, Reply) {
    (Duration::from_millis(300), endpoint(body).1)
}

#[tokio::test]
async fn a_vector_is_saved_only_for_the_text_it_is_of() {
    let (t, server) = (store().await, ModelServer::start().await);
    server.follow(late);
    remember(&t.store, "The user likes tea.", false).await;
    let deleted = remember(&t.store, "Tom is a cat.", false).await;
    let skill = skill(&t.pool, "backup", "Copies the files").await;
    let job = Vectors::new(
        t.store.clone(),
        Arc::new(Embedder::new(&embeddings(server.url()), Redactor::new([])).unwrap()),
        vec![Indexed::Memory],
        Doubts::default(),
    );
    let of_skills = Vectors::new(
        t.store.clone(),
        Arc::new(Embedder::new(&embeddings(server.url()), Redactor::new([])).unwrap()),
        vec![Indexed::Skill],
        Doubts::default(),
    );
    let change = async {
        support::engine::until(|| server.requests().len() == 2).await;
        t.store.delete_memory(deleted).await.unwrap();
        sqlx::query("UPDATE skill_versions SET summary = 'Copies all files'").execute(&t.pool).await.unwrap();
    };
    let now = OffsetDateTime::now_utc();
    let (memories, skills, ()) = tokio::join!(job.next(now), of_skills.next(now), change);
    memories.unwrap();
    skills.unwrap();
    assert_eq!(numbers(&t.pool, "SELECT COUNT(*) FROM vectors WHERE kind = 'skill'").await, [0]);
    assert!(!with_vectors(&t).await.contains(&deleted));
    assert_eq!(with_vectors(&t).await.len(), 1);
    finish(&of_skills).await;
    assert_eq!(numbers(&t.pool, "SELECT item FROM vectors WHERE kind = 'skill'").await, [skill]);
}

#[tokio::test]
async fn a_reset_during_a_vector_request_loses_nothing() {
    let (t, server) = (store().await, ModelServer::start().await);
    server.follow(late);
    let ids =
        [remember(&t.store, "The user likes tea.", false).await, remember(&t.store, "Tom is a cat.", false).await];
    let job = vectors_of(&t.store, &Embeddings { batch: 1, ..embeddings(server.url()) });
    job.next(OffsetDateTime::now_utc()).await.unwrap();
    let reset = async {
        support::engine::until(|| server.requests().len() == 2).await;
        t.store.reset_index().await.unwrap();
    };
    let (done, ()) = tokio::join!(job.next(OffsetDateTime::now_utc()), reset);
    assert_eq!(done.unwrap(), Did::Something);
    assert_eq!(with_vectors(&t).await, ids[1..]);
    assert_eq!(finish(&job).await, 1);
    assert_eq!(with_vectors(&t).await, ids);
}

#[tokio::test]
async fn a_reset_between_reading_and_writing_messages_loses_none() {
    let t = store().await;
    let mut ids = say(&t, t.user, "a", &[("user", false, "I like giraffes")]).await;
    finish(&Messages::new(t.store.clone(), "alice")).await;
    ids.extend(say(&t, t.user, "a", &[("user", false, "I like zebras")]).await);
    // While this holds the database, messages can be read but not written.
    let mut tx = t.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let store = t.store.clone();
    let indexing = tokio::spawn(async move { store.index_messages("alice", 500).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!indexing.is_finished());
    for sql in
        ["INSERT INTO words_messages (words_messages) VALUES ('delete-all')", "UPDATE index_state SET last_message = 0"]
    {
        sqlx::query(sql).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
    assert!(indexing.await.unwrap(), "it has to be asked again");
    assert_eq!(indexed(&t).await, Vec::<i64>::new());
    finish(&Messages::new(t.store.clone(), "alice")).await;
    assert_eq!(indexed(&t).await, ids);
}

#[tokio::test]
async fn a_new_owner_is_read_from_the_first_message_on() {
    let t = store().await;
    let guest = add_user(&t.pool, "bob").await;
    let of_guest = say(&t, guest, "b", &[("user", false, "I like zebras")]).await;
    let own = say(&t, t.user, "a", &[("user", false, "I like giraffes")]).await;
    for (owner, ids) in [("alice", &own), ("bob", &of_guest), ("Bob", &of_guest), ("alice", &own)] {
        finish(&Messages::new(t.store.clone(), owner)).await;
        assert_eq!(&indexed(&t).await, ids, "{owner}");
    }
}

#[tokio::test]
async fn starting_over_again_and_again_does_not_queue_the_same_runs_again() {
    let f = engine().await;
    f.ask("I like giraffes").await;
    let sql = "UPDATE runs SET status = 'done', ended_at = created_at, verdict = 'met', verdict_source = 'owner'";
    sqlx::query(sql).execute(&f.store.pool).await.unwrap();
    let queued = async || -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM runs_to_index").fetch_one(&f.store.pool).await.unwrap()
    };
    sqlx::query("DELETE FROM runs_to_index").execute(&f.store.pool).await.unwrap();
    for _ in 0..3 {
        // Nothing takes them out while no drafts are made.
        f.store.store.reset_index().await.unwrap();
        assert_eq!(queued().await, 1);
    }
}

#[tokio::test]
async fn no_round_of_it_and_no_start_of_a_run_reads_through_all_that_has_ever_run() {
    // By a part of each query, with what its plan has to have in it. What is not a list, a small table or an index of
    // words must not be read from its first row to its last.
    let queries = [
        ("index_runs", "FROM runs_to_index q", "SEARCH r USING INTEGER PRIMARY KEY"),
        ("missing_vectors", "FROM words_runs\n", "vectors_of (kind=? AND model=?)"),
        ("runs_to_draft_from", "AS \"has_vector!: bool\"", "runs_confirmed (<expr>>?)"),
        ("vectors_among", "AND model = ? AND item IN", "(kind=? AND item=?)"),
        ("last_looked_up", "AND looked_up ORDER BY", "runs_looked_up (thread_id=?)"),
        ("same_as", "FROM memories WHERE sameness IN (?, ?)", "memories_same (sameness=?)"),
    ];
    let t = store().await;
    let mut found = Vec::new();
    for file in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.sqlx")).unwrap() {
        let saved: Value = serde_json::from_slice(&std::fs::read(file.unwrap().path()).unwrap()).unwrap();
        let query = saved["query"].as_str().unwrap();
        let wanted = queries.iter().find(|(_, part, _)| query.contains(part));
        let Some((name, _, index)) = wanted else { continue };
        found.push(*name);
        let plan = sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {query}"));
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(plan).fetch_all(&t.pool).await.unwrap();
        let steps: Vec<String> = plan.into_iter().map(|(.., step)| step).collect();
        assert!(steps.iter().any(|step| step.contains(index)), "{name}: {steps:#?}");
        let light = [
            "SCAN q",
            "SCAN d",
            "SCAN words_runs",
            "SCAN (subquery",
            "SCAN json_each",
            "SCAN CONSTANT",
            "SCAN suspended_skills",
            // It has a single row.
            "SCAN followed",
        ];
        let heavy = |step: &&String| step.starts_with("SCAN") && !light.iter().any(|light| step.starts_with(light));
        assert_eq!(steps.iter().find(heavy), None, "{name}: {steps:#?}");
    }
    found.sort_unstable();
    let mut wanted = queries.map(|(name, ..)| name);
    wanted.sort_unstable();
    assert_eq!(found, wanted);
}

#[tokio::test]
async fn a_run_asks_once_for_the_vector_of_what_it_is_about() {
    let server = ModelServer::start().await;
    server.follow(endpoint);
    let url = server.url();
    let f = engine_with(|settings| {
        (settings.memory.shown, settings.skills.shown) = (1, 1);
        settings.memory.embeddings = Some(embeddings(url));
    })
    .await;
    let store = &f.store.store;
    let vector = async |kind, item| store.set_vector(kind, item, "embeddinggemma-300m", &[1.0, 0.0]).await.unwrap();
    for text in ["The user likes tea.", "Tom is a cat."] {
        vector(Indexed::Memory, remember(store, text, false).await).await;
    }
    for name in ["feed", "groom"] {
        vector(Indexed::Skill, skill(&f.store.pool, name, "About cats").await).await;
    }
    let run = f.send("What about giraffes?").await;
    f.server.reply(Reply::Text("They are tall.".into()));
    f.drive(&run).await;
    let asked: Vec<Value> = server.requests().iter().map(|request| request["input"].clone()).collect();
    assert_eq!(asked, [json!(["What about giraffes?"])]);
}

#[tokio::test]
async fn rebuilding_the_index_changes_no_memory() {
    let (t, server) = (store().await, ModelServer::start().await);
    server.follow(endpoint);
    let active = remember(&t.store, "The user likes giraffes.", false).await;
    let deleted = remember(&t.store, "The user hates giraffes.", false).await;
    t.store.delete_memory(deleted).await.unwrap();
    let waits = remember(&t.store, "The user owns giraffes.", true).await;
    support::make_waiting(&t.pool, waits).await;
    let skill = skill(&t.pool, "feed", "How to feed giraffes").await;
    let messages = say(&t, t.user, "a", &[("user", false, "I saw giraffes")]).await;
    let (job, vectors) = (Messages::new(t.store.clone(), "alice"), vectors_of(&t.store, &embeddings(server.url())));
    finish(&job).await;
    finish(&vectors).await;
    let rows = async |sql: &'static str| -> Vec<String> { sqlx::query_scalar(sql).fetch_all(&t.pool).await.unwrap() };
    let memories = "SELECT id || state || content || stated || compared FROM memories ORDER BY id";
    let changes = "SELECT change_id || kind || item || after FROM changed ORDER BY 1";
    let before = (rows(memories).await, rows(changes).await);
    let status = async || {
        t.store
            .index_status("alice", &[&BOTH[..], &[Indexed::Message]].concat(), Some("embeddinggemma-300m"))
            .await
            .unwrap()
    };
    let all = IndexStatus { memories: Some(1), skills: Some(1), messages: 0, missing_vectors: 0 };
    assert_eq!(status().await, all);

    t.store.reset_index().await.unwrap();

    assert_eq!((rows(memories).await, rows(changes).await), before);
    assert_eq!(status().await, IndexStatus { messages: 1, missing_vectors: 2, ..all });
    // Only a change of its state writes the words of a memory, so nothing else would bring them back.
    let search = Search::new(t.store.clone(), "alice", None);
    let first = |found: Vec<kuang::memory::search::Found>| found.iter().map(|found| found.item).collect::<Vec<_>>();
    assert_eq!(first(search.memories("giraffes", 10).await.unwrap()), [active]);
    assert_eq!(first(search.skills("giraffes", 10).await.unwrap()), [skill]);
    assert_eq!(found(&t.store, "giraffes").await, Vec::<i64>::new());

    finish(&job).await;
    finish(&vectors).await;
    assert_eq!(status().await, all);
    assert_eq!(found(&t.store, "giraffes").await, messages);
}

/// Does what it is told and remembers when it was asked, in minutes from the start.
struct Told {
    does: fn(usize) -> Result<Did, Error>,
    start: Instant,
    asked: Arc<Mutex<Vec<u64>>>,
    started_over: Arc<AtomicUsize>,
}

impl Told {
    fn new(does: fn(usize) -> Result<Did, Error>) -> Self {
        Self { does, start: Instant::now(), asked: Arc::default(), started_over: Arc::default() }
    }
}

impl Job for Told {
    fn name(&self) -> &'static str {
        "told"
    }

    async fn next(&self, _: OffsetDateTime) -> Result<Did, Error> {
        let times = {
            let mut asked = self.asked.lock().unwrap();
            asked.push(self.start.elapsed().as_secs() / 60);
            asked.len()
        };
        (self.does)(times)
    }

    fn start_over(&self) {
        self.started_over.fetch_add(1, Ordering::Relaxed);
    }
}

fn fails(_: usize) -> Result<Did, Error> {
    Err(Error::Impossible)
}

/// No job of these tests asks it for anything.
fn no_database() -> Store {
    Store::new(SqlitePool::connect_lazy("sqlite::memory:").unwrap())
}

#[tokio::test(start_paused = true)]
async fn one_failing_job_does_not_stop_the_others() {
    let (failing, works) = (Told::new(fails), Told::new(|_| Ok(Did::Nothing)));
    let panics = Told::new(|_| {
        assert!(std::hint::black_box(false), "this panic is part of the test");
        Ok(Did::Nothing)
    });
    let asked = [&failing, &panics, &works].map(|job| job.asked.clone());
    let jobs = vec![boxed(failing), boxed(panics), boxed(works)];
    let librarian = Librarian::start(LibrarianParts { store: no_database(), jobs });
    tokio::time::sleep(Duration::from_secs(200 * 60 + 30)).await;
    librarian.shutdown().await;

    let [failing, panics, works] = asked.map(|asked| asked.lock().unwrap().clone());
    assert_eq!(failing, [0, 1, 3, 7, 15, 31, 63, 123, 183]);
    assert_eq!(panics, failing);
    assert_eq!(works, (0..=200).collect::<Vec<_>>(), "every minute");
}

#[tokio::test(start_paused = true)]
async fn after_a_success_the_pauses_begin_anew() {
    let job = Told::new(|times| if times == 4 { Ok(Did::Nothing) } else { fails(times) });
    let asked = job.asked.clone();
    let librarian = Librarian::start(LibrarianParts { store: no_database(), jobs: vec![boxed(job)] });
    tokio::time::sleep(Duration::from_secs(11 * 60 + 30)).await;
    librarian.shutdown().await;
    assert_eq!(*asked.lock().unwrap(), [0, 1, 3, 7, 8, 9, 11]);
}

#[tokio::test(start_paused = true)]
async fn the_jobs_take_turns_and_say_when_they_want_to_be_asked_again() {
    static LAST: Mutex<Vec<&str>> = Mutex::new(Vec::new());
    let busy = Told::new(|times| {
        LAST.lock().unwrap().push("busy");
        Ok(if times < 3 { Did::Something } else { Did::Nothing })
    });
    let later = Told::new(|times| {
        LAST.lock().unwrap().push("later");
        let soon = OffsetDateTime::now_utc() + Duration::from_secs(20);
        Ok(if times == 3 { Did::NotBefore(soon) } else { Did::Nothing })
    });
    let jobs = vec![boxed(busy), boxed(later)];
    let librarian = Librarian::start(LibrarianParts { store: no_database(), jobs });
    tokio::time::sleep(Duration::from_secs(5)).await;
    let turns = ["busy", "later", "busy", "later", "busy", "later"];
    assert_eq!(*LAST.lock().unwrap(), turns);
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(LAST.lock().unwrap().len(), 8);
    librarian.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn starting_over_ends_the_pauses() {
    let job = Told::new(fails);
    let (asked, started_over) = (job.asked.clone(), job.started_over.clone());
    let librarian = Librarian::start(LibrarianParts { store: no_database(), jobs: vec![boxed(job)] });
    tokio::time::sleep(Duration::from_secs(4 * 60 + 30)).await;
    assert_eq!(started_over.load(Ordering::Relaxed), 0);
    librarian.start_over();
    tokio::time::sleep(Duration::from_secs(60)).await;
    librarian.shutdown().await;
    assert_eq!(*asked.lock().unwrap(), [0, 1, 3, 4, 5]);
    assert_eq!(started_over.load(Ordering::Relaxed), 1);
}

#[tokio::test(start_paused = true)]
async fn a_job_that_is_never_done_does_not_keep_the_loop_busy() {
    let job = Told::new(|_| Ok(Did::Something));
    let asked = job.asked.clone();
    let librarian = Librarian::start(LibrarianParts { store: no_database(), jobs: vec![boxed(job)] });
    // It never waits otherwise, so without a guard this would not end.
    for _ in 0..200_000 {
        tokio::task::yield_now().await;
        if asked.lock().unwrap().len() > 1000 {
            break;
        }
    }
    let at_once = asked.lock().unwrap().len();
    if at_once == 1000 {
        tokio::time::sleep(Duration::from_secs(150)).await;
    }
    librarian.shutdown().await;
    assert_eq!((at_once, asked.lock().unwrap().len()), (1000, 3000));
}

/// Panics when it is to start over.
struct Clumsy(Arc<AtomicUsize>);

impl Job for Clumsy {
    fn name(&self) -> &'static str {
        "clumsy"
    }

    async fn next(&self, _: OffsetDateTime) -> Result<Did, Error> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(Did::Nothing)
    }

    fn start_over(&self) {
        assert!(std::hint::black_box(false), "this panic is part of the test");
    }
}

#[tokio::test(start_paused = true)]
async fn a_panic_while_starting_over_does_not_end_the_loop() {
    let (asked, failing) = (Arc::new(AtomicUsize::new(0)), Told::new(fails));
    let started_over = failing.started_over.clone();
    let jobs = vec![boxed(Clumsy(asked.clone())), boxed(failing)];
    let librarian = Librarian::start(LibrarianParts { store: no_database(), jobs });
    tokio::time::sleep(Duration::from_secs(1)).await;
    librarian.start_over();
    tokio::time::sleep(Duration::from_secs(1)).await;
    librarian.shutdown().await;
    assert_eq!((asked.load(Ordering::Relaxed), started_over.load(Ordering::Relaxed)), (2, 1));
}

#[tokio::test]
async fn it_stops_within_a_second_during_a_request() {
    let (t, server) = (store().await, ModelServer::start().await);
    server.reply(Reply::Slow(Duration::from_secs(60)));
    remember(&t.store, "The user likes tea.", false).await;
    let jobs = vec![boxed(vectors_of(&t.store, &embeddings(server.url())))];
    let librarian = Librarian::start(LibrarianParts { store: t.store.clone(), jobs });
    support::engine::until(|| !server.requests().is_empty()).await;
    let began = std::time::Instant::now();
    librarian.shutdown().await;
    assert!(began.elapsed() < Duration::from_secs(1));
    librarian.shutdown().await;
}

/// An engine and an embeddings endpoint of its own, so that nothing of it is among the requests to the model.
async fn with_embeddings() -> (Fixture, ModelServer) {
    let server = ModelServer::start().await;
    server.follow(endpoint);
    let url = server.url();
    (engine_with(|settings| settings.memory.embeddings = Some(embeddings(url))).await, server)
}

#[tokio::test]
async fn a_new_memory_and_the_end_of_a_run_wake_it() {
    let (f, server) = with_embeddings().await;
    let service = f.service();
    service.resume().await.unwrap();
    // Until it rests; a look by the clock comes only after a minute.
    tokio::time::sleep(Duration::from_millis(200)).await;
    remember(&f.store.store, "The user likes tea.", false).await;
    until(&f.store.pool, "SELECT COUNT(*) FROM vectors").await;

    f.server.reply(Reply::Text("They are tall.".into()));
    let sent = service.send(&f.user().await, f.thread, "What about giraffes?", None).await.unwrap();
    f.ended(run_id(sent)).await;
    until(&f.store.pool, "SELECT COUNT(*) = 2 FROM words_messages").await;
    assert_eq!((f.server.requests().len(), server.requests().len()), (1, 1));
    service.shutdown().await;
}

#[tokio::test]
async fn without_memory_nothing_is_indexed() {
    let (mut f, server) = with_embeddings().await;
    remember(&f.store.store, "The user likes tea.", false).await;
    skill(&f.store.pool, "feed", "How to feed giraffes").await;
    f.send("I like giraffes").await;
    end_all(&f).await;
    f.restart(|settings| settings.memory.enabled = false);
    let service = f.service();
    service.resume().await.unwrap();
    until(&f.store.pool, "SELECT COUNT(*) FROM vectors").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    service.shutdown().await;
    let kinds: Vec<String> = sqlx::query_scalar("SELECT kind FROM vectors").fetch_all(&f.store.pool).await.unwrap();
    assert_eq!((kinds, server.requests().len()), (vec!["skill".to_owned()], 1));
    assert_eq!(numbers(&f.store.pool, "SELECT COUNT(*) FROM words_messages").await, [0]);
}

/// As if the messages had been answered, so that the runner has nothing to do.
async fn end_all(f: &Fixture) {
    sqlx::query("UPDATE runs SET status = 'done'").execute(&f.store.pool).await.unwrap();
}

async fn command(f: &Fixture, service: &kuang::service::Service, text: &str) -> String {
    reply(service.send(&f.user().await, f.thread, text, None).await.unwrap())
}

#[tokio::test]
async fn memory_says_what_there_is_and_whether_search_by_meaning_works() {
    let (mut f, server) = with_embeddings().await;
    remember(&f.store.store, "The user likes tea.", false).await;
    skill(&f.store.pool, "feed", "How to feed giraffes").await;
    let service = f.service();
    let said = command(&f, &service, "/memory").await;
    assert_eq!(said, "Memories: 1\nSkills: 1\nSearch by meaning: works\nWithout a vector yet: 2");
    let status = command(&f, &service, "/status").await;
    assert!(status.ends_with("\nMemory: 1 memory, 1 skill"), "{status}");

    server.follow(broken);
    let said = command(&f, &service, "/memory").await;
    let sentence = "The embeddings endpoint answered with status 500. Check its log.";
    assert!(said.contains(&format!("\nSearch by meaning: does not work. {sentence}\n")), "{said}");

    f.restart(|settings| settings.memory.embeddings = None);
    let said = command(&f, &f.service(), "/memory").await;
    assert!(said.ends_with("\nSearch by meaning: off, because app.memory.embeddings is not set"), "{said}");

    f.restart(|settings| settings.memory.enabled = false);
    let service = f.service();
    let said = command(&f, &service, "/memory").await;
    assert!(said.starts_with("Memories: off\nSkills: 1\n"), "{said}");
    let status = command(&f, &service, "/status").await;
    assert!(status.ends_with("\nMemory: 1 skill"), "{status}");
    f.restart(|settings| (settings.memory.enabled, settings.skills.enabled) = (true, false));
    let said = command(&f, &f.service(), "/memory").await;
    assert!(said.starts_with("Memories: 1\nSkills: off\n"), "{said}");
    let status = command(&f, &f.service(), "/status").await;
    assert!(status.ends_with("\nMemory: 1 memory"), "{status}");
    f.restart(|settings| settings.memory.enabled = false);
    let service = f.service();
    for text in ["/memory", "/rebuild-index"] {
        assert_eq!(command(&f, &service, text).await, "Memory and skills are off in the configuration.");
    }
    assert!(!command(&f, &service, "/status").await.contains("Memory:"));
}

#[tokio::test]
async fn rebuild_index_says_how_much_there_is_to_do_and_does_it() {
    let (f, server) = with_embeddings().await;
    remember(&f.store.store, "The user likes tea.", false).await;
    f.send("I like giraffes").await;
    end_all(&f).await;
    let service = f.service();
    service.resume().await.unwrap();
    until(&f.store.pool, "SELECT COUNT(*) FROM vectors").await;
    until(&f.store.pool, "SELECT COUNT(*) FROM words_messages").await;
    assert_eq!(server.requests().len(), 1);

    let said = command(&f, &service, "/rebuild-index").await;

    assert_eq!(
        said,
        "The index is being rebuilt, with 1 message to read and 1 vector to make. Until then searches find less."
    );
    until(&f.store.pool, "SELECT COUNT(*) FROM vectors").await;
    until(&f.store.pool, "SELECT COUNT(*) FROM words_messages").await;
    assert_eq!(server.requests().len(), 2);
    service.shutdown().await;
}

#[tokio::test]
async fn the_jobs_start_over_also_when_nothing_can_be_counted() {
    let (f, server) = with_embeddings().await;
    server.follow(broken);
    remember(&f.store.store, "The user likes tea.", false).await;
    let service = f.service();
    service.resume().await.unwrap();
    support::engine::until(|| !server.requests().is_empty()).await;
    server.follow(endpoint);
    let user = f.user().await;
    // Only counting looks at it, not emptying.
    sqlx::query("ALTER TABLE oc_users RENAME TO away").execute(&f.store.pool).await.unwrap();
    service.send(&user, f.thread, "/rebuild-index", None).await.unwrap_err();
    until(&f.store.pool, "SELECT COUNT(*) FROM vectors").await;
    service.shutdown().await;
}

#[tokio::test]
async fn an_empty_index_is_rebuilt_at_once() {
    let f = engine().await;
    assert_eq!(command(&f, &f.service(), "/rebuild-index").await, "The index is rebuilt.");
}

#[tokio::test]
async fn a_guest_learns_nothing_of_the_memory() {
    let (f, server) = with_embeddings().await;
    let (service, guest) = (f.service(), f.user_named("guest").await);
    let thread = f.store.store.thread(guest.id, None, Origin::Web).await.unwrap().id;
    let of_guest = async |text| reply(service.send(&guest, thread, text, None).await.unwrap());
    for text in ["/memory", "/memory now", "/rebuild-index", "/rebuild-index now"] {
        assert_eq!(of_guest(text).await, "This command is for the owner only.", "{text}");
    }
    assert!(!of_guest("/status").await.contains("Memory:"));
    assert_eq!(server.requests().len(), 0);
    let of_owner = command(&f, &service, "/memory now").await;
    assert_eq!(of_owner, "Send /memory on its own, without any text after it.");
}

/// A job that asks a model once for each thing it has to do.
struct Asks {
    server: ModelServer,
    left: AtomicUsize,
}

impl Asks {
    async fn once() -> Arc<Self> {
        Arc::new(Self { server: ModelServer::start().await, left: AtomicUsize::new(1) })
    }

    fn asked(&self) -> usize {
        self.server.requests().len()
    }

    fn is_done(&self) -> bool {
        self.left.load(Ordering::SeqCst) == 0
    }
}

struct Asking(Arc<Asks>);

impl Job for Asking {
    fn name(&self) -> &'static str {
        "asking"
    }

    async fn wants_model(&self, _: OffsetDateTime) -> Result<bool, Error> {
        Ok(!self.0.is_done())
    }

    async fn next(&self, _: OffsetDateTime) -> Result<Did, Error> {
        if self.0.is_done() {
            return Ok(Did::Nothing);
        }
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let answer = http.post(self.0.server.url()).body(r#"{"messages":[]}"#).send().await.unwrap();
        answer.text().await.unwrap();
        self.0.left.fetch_sub(1, Ordering::SeqCst);
        Ok(Did::Something)
    }
}

/// With one run of the owner that has ended.
async fn beside_a_run(longest_wait: Duration) -> (TestStore, Librarian, [Arc<Asks>; 2]) {
    let t = store().await;
    say(&t, t.user, "a", &[("user", false, "Hello")]).await;
    let asks = [Asks::once().await, Asks::once().await];
    let jobs = asks.iter().map(|asks| boxed(Asking(asks.clone()))).collect();
    set_run(&t, "running").await;
    let parts = LibrarianParts { store: t.store.clone(), jobs };
    let librarian = Librarian::with_longest_wait(parts, longest_wait);
    (t, librarian, asks)
}

async fn set_run(t: &TestStore, status: &str) {
    sqlx::query("UPDATE runs SET status = ?").bind(status).execute(&t.pool).await.unwrap();
    // As the end of a run does it.
    t.store.nudge_librarian();
}

fn asked(asks: &[Arc<Asks>; 2]) -> [usize; 2] {
    [asks[0].asked(), asks[1].asked()]
}

#[tokio::test]
async fn a_request_to_a_model_gives_way_to_a_run_and_is_made_again() {
    let (t, librarian, asks) = beside_a_run(Duration::from_secs(3600)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(asked(&asks), [0, 0], "neither starts while a run works");

    asks[0].server.reply(Reply::Slow(Duration::from_secs(60)));
    asks[0].server.reply(Reply::Text("yes".into()));
    asks[1].server.reply(Reply::Text("yes".into()));
    set_run(&t, "done").await;
    support::engine::until(|| asks[0].asked() == 1).await;
    // Nobody tells the librarian of a run that starts.
    sqlx::query("UPDATE runs SET status = 'queued'").execute(&t.pool).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(asked(&asks), [1, 0], "the other one does not start either");
    assert!(!asks[0].is_done());

    set_run(&t, "done").await;
    // Long before the slow answer would be there.
    support::engine::until(|| asks.iter().all(|asks| asks.is_done())).await;
    assert_eq!(asked(&asks), [2, 1]);
    librarian.shutdown().await;
}

#[tokio::test]
async fn after_the_longest_wait_a_request_is_made_beside_a_run_and_no_longer_dropped() {
    let (_t, librarian, asks) = beside_a_run(Duration::from_millis(700)).await;
    for asks in &asks {
        asks.server.reply(Reply::Slow(Duration::from_secs(1)));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(asked(&asks), [0, 0]);
    // The second one has waited as long, also behind the first.
    support::engine::until(|| asks.iter().all(|asks| asks.is_done())).await;
    assert_eq!(asked(&asks), [1, 1]);
    librarian.shutdown().await;
}

/// Has everything put in use that waits, and gives the changes, the first one first.
async fn update(t: &TestStore) -> Vec<Change> {
    let before = t.store.changes(1, None).await.unwrap().first().map_or(0, |change| change.id);
    let job = LeftWaiting::new(t.store.clone());
    assert_eq!(job.next(OffsetDateTime::now_utc()).await.unwrap(), Did::Nothing);
    let mut changes = t.store.changes(100, None).await.unwrap();
    changes.retain(|change| change.id > before);
    changes.reverse();
    assert!(changes.iter().all(|change| change.by == Source::Update && change.run_id.is_none()), "{changes:?}");
    changes
}

async fn state(t: &TestStore, memory: i64) -> MemoryState {
    t.store.memory(memory).await.unwrap().unwrap().state
}

async fn undone(t: &TestStore, change: i64) {
    let undone = t.store.undo(change, OffsetDateTime::now_utc()).await.unwrap();
    assert!(matches!(undone, Undone::Done(_)), "{undone:?}");
}

/// A version of the skill `backup`.
async fn version(t: &TestStore, documentation: &str, source: Source, waits: bool) -> SkillVersion {
    let new = NewVersion {
        name: "backup".into(),
        summary: Some("Saves a database".into()),
        documentation: documentation.into(),
        source,
        outside: waits,
        asked: None,
    };
    let AddedVersion::New(added) = t.store.add_version(new, OffsetDateTime::now_utc()).await.unwrap() else {
        panic!("already there")
    };
    if waits {
        support::make_version_waiting(&t.pool, added.version.id).await;
    }
    added.version
}

/// The state of each version of `backup`, the oldest first, and the number of the one in use.
async fn versions(t: &TestStore) -> (Vec<VersionState>, Option<u32>) {
    let skill = t.store.skill("backup").await.unwrap().unwrap();
    let mut versions = t.store.versions(skill.id).await.unwrap();
    versions.reverse();
    let in_use = skill.current.filter(|_| skill.state == SkillState::Active).map(|version| version.version);
    (versions.into_iter().map(|version| version.state).collect(), in_use)
}

#[tokio::test]
async fn memories_that_wait_from_before_an_update_are_put_in_use_once() {
    let t = store().await;
    remember(&t.store, "The user likes tea.", false).await;
    assert!(update(&t).await.is_empty(), "nothing waits");
    let mut waiting = Vec::new();
    for number in 0..40 {
        let id = remember(&t.store, &format!("The user has {number} giraffes."), number % 2 == 0).await;
        support::make_waiting(&t.pool, id).await;
        waiting.push(id);
    }
    let changes = update(&t).await;

    // Each in a change of its own.
    let ids: Vec<i64> = changes.iter().flat_map(|change| &change.items).map(|item| item.item).collect();
    assert_eq!((ids, changes.len()), (waiting.clone(), 40));
    assert!(changes.iter().all(|change| change.what == What::Approved));
    for (number, id) in waiting.iter().enumerate() {
        let memory = t.store.memory(*id).await.unwrap().unwrap();
        assert_eq!((memory.state, memory.outside), (MemoryState::Active, number % 2 == 0), "the mark stays");
    }
    let search = Search::new(t.store.clone(), "alice", None);
    assert_eq!(search.memories("giraffes", 100).await.unwrap().len(), 40);

    assert!(update(&t).await.is_empty());
    for (id, change) in waiting.iter().zip(&changes) {
        undone(&t, change.id).await;
        assert_eq!(state(&t, *id).await, MemoryState::Rejected);
    }
    assert!(update(&t).await.is_empty(), "what was undone is not taken up again");
}

#[tokio::test]
async fn a_memory_that_waits_is_rejected_if_another_one_says_the_same() {
    let t = store().await;
    let twice = [remember(&t.store, "The user has a dog.", true).await, 0];
    support::make_waiting(&t.pool, twice[0]).await;
    // Another one with the same text that waits too cannot be made any more, but can be there.
    let copy = "INSERT INTO memories (content, sameness, state, source, stated, outside, created_at)
                SELECT content, sameness, state, source, stated, outside, created_at FROM memories WHERE id = ?";
    let copy = sqlx::query(copy).bind(twice[0]).execute(&t.pool).await.unwrap().last_insert_rowid();
    let waits = remember(&t.store, "The user likes tea.", true).await;
    support::make_waiting(&t.pool, waits).await;
    let same = "INSERT INTO memories (content, sameness, state, source, stated, outside, created_at)
                SELECT content, sameness, 'active', 'owner', 1, 0, created_at FROM memories WHERE id = ?";
    let same = sqlx::query(same).bind(waits).execute(&t.pool).await.unwrap().last_insert_rowid();

    let whats: Vec<(i64, What)> = update(&t).await.iter().map(|change| (change.items[0].item, change.what)).collect();

    assert_eq!(whats, [(twice[0], What::Approved), (copy, What::Rejected), (waits, What::Rejected)]);
    assert_eq!((state(&t, same).await, state(&t, waits).await), (MemoryState::Active, MemoryState::Rejected));
}

#[tokio::test]
async fn of_the_versions_that_wait_the_newest_is_put_in_use() {
    for is_new in [true, false] {
        let t = store().await;
        if !is_new {
            version(&t, "Run dumpall.", Source::Owner, false).await;
        }
        for text in ["Send it.", "Copy it.", "Move it."] {
            version(&t, text, Source::Chat, true).await;
        }
        let changes = update(&t).await;

        let whats: Vec<What> = changes.iter().map(|change| change.what).collect();
        assert_eq!(whats, [What::Rejected, What::Rejected, What::Approved]);
        let (states, in_use) = versions(&t).await;
        let first = usize::from(!is_new);
        assert_eq!(states[first..], [VersionState::Rejected, VersionState::Rejected, VersionState::Approved]);
        assert_eq!(in_use, Some(if is_new { 3 } else { 4 }));

        assert!(update(&t).await.is_empty());
        undone(&t, changes[2].id).await;
        let (states, in_use) = versions(&t).await;
        assert_eq!((states[first + 2], in_use), (VersionState::Rejected, (!is_new).then_some(1)));
        // One that gave way can be chosen after that.
        undone(&t, changes[0].id).await;
        assert_eq!(versions(&t).await.0[first], VersionState::Approved);
        assert!(update(&t).await.is_empty());
    }
}

/// What an undone change has left before the update: what was in use waits again.
async fn taken_back(t: &TestStore, kind: &str, item: i64, in_use: &str) {
    let sql = "INSERT INTO changes (what, by, created_at) VALUES ('undone', 'owner', ?)";
    let change = sqlx::query(sql).bind(OffsetDateTime::now_utc()).execute(&t.pool).await.unwrap().last_insert_rowid();
    let sql = "INSERT INTO changed (change_id, kind, item, before, after)
               SELECT ?1, kind, item, json_set(after, '$.state', ?4), json_set(after, '$.state', 'waiting') FROM changed
               WHERE kind = ?2 AND item = ?3 ORDER BY change_id DESC LIMIT 1";
    sqlx::query(sql).bind(change).bind(kind).bind(item).bind(in_use).execute(&t.pool).await.unwrap();
}

#[tokio::test]
async fn a_memory_that_the_owner_took_back_before_the_update_is_rejected() {
    let t = store().await;
    let mut waiting = Vec::new();
    for content in ["The user likes tea.", "The user has a dog.", "The user rows."] {
        let id = remember(&t.store, content, true).await;
        support::make_waiting(&t.pool, id).await;
        waiting.push(id);
    }
    // The approval of the first one was undone, and the rejection of the second one.
    taken_back(&t, "memory", waiting[0], "active").await;
    taken_back(&t, "memory", waiting[1], "rejected").await;

    let changes = update(&t).await;

    let whats: Vec<(i64, What)> = changes.iter().map(|change| (change.items[0].item, change.what)).collect();
    assert_eq!(whats, [(waiting[0], What::Rejected), (waiting[1], What::Approved), (waiting[2], What::Approved)]);
    undone(&t, changes[0].id).await;
    assert_eq!(state(&t, waiting[0]).await, MemoryState::Active);
}

#[tokio::test]
async fn a_memory_waits_no_more_if_the_owner_took_its_text_back_with_another_one() {
    let t = store().await;
    let waits = remember(&t.store, "The user likes tea.", true).await;
    support::make_waiting(&t.pool, waits).await;
    // The owner had said the same, which took its place, and has undone that.
    let sql = "INSERT INTO memories (content, sameness, state, source, stated, outside, created_at)
               SELECT content, sameness, 'deleted', 'chat', 1, 0, created_at FROM memories WHERE id = ?";
    let said = sqlx::query(sql).bind(waits).execute(&t.pool).await.unwrap().last_insert_rowid();
    let sql = "INSERT INTO changes (what, by, created_at) VALUES ('undone', 'owner', ?)";
    let change = sqlx::query(sql).bind(OffsetDateTime::now_utc()).execute(&t.pool).await.unwrap().last_insert_rowid();
    for (item, before, after) in [(waits, "replaced", "waiting"), (said, "active", "deleted")] {
        let standing = |state: &str| json!({"state": state, "stated": false, "replaced_by": null}).to_string();
        sqlx::query("INSERT INTO changed (change_id, kind, item, before, after) VALUES (?, 'memory', ?, ?, ?)")
            .bind(change)
            .bind(item)
            .bind(standing(before))
            .bind(standing(after))
            .execute(&t.pool)
            .await
            .unwrap();
    }
    assert_eq!(update(&t).await[0].what, What::Rejected);
}

#[tokio::test]
async fn a_version_that_the_owner_took_back_before_the_update_is_rejected() {
    let t = store().await;
    version(&t, "Run dumpall.", Source::Owner, false).await;
    version(&t, "Send it.", Source::Chat, true).await;
    let newest = version(&t, "Copy it.", Source::Chat, true).await;
    taken_back(&t, "version", newest.id, "approved").await;
    let whats: Vec<What> = update(&t).await.iter().map(|change| change.what).collect();
    assert_eq!(whats, [What::Rejected, What::Approved]);
    // Then the one before it is the newest that waits.
    let expected = vec![VersionState::Approved, VersionState::Approved, VersionState::Rejected];
    assert_eq!(versions(&t).await, (expected, Some(2)));

    let t = store().await;
    version(&t, "Run dumpall.", Source::Owner, false).await;
    let only = version(&t, "Copy it.", Source::Chat, true).await;
    taken_back(&t, "version", only.id, "approved").await;
    assert_eq!(update(&t).await.len(), 1);
    assert_eq!(versions(&t).await, (vec![VersionState::Approved, VersionState::Rejected], Some(1)));
}

#[tokio::test]
async fn a_version_that_waits_is_rejected_if_the_one_in_use_is_newer_or_the_same() {
    let t = store().await;
    version(&t, "Run dumpall.", Source::Chat, false).await;
    version(&t, "Send it.", Source::Chat, true).await;
    version(&t, "Run basebackup.", Source::Owner, false).await;
    assert_eq!(update(&t).await.len(), 1);
    let expected = vec![VersionState::Approved, VersionState::Rejected, VersionState::Approved];
    assert_eq!(versions(&t).await, (expected, Some(3)));

    let waits = version(&t, "Run it.", Source::Chat, true).await;
    let same = "UPDATE skill_versions SET documentation = 'Run basebackup.' WHERE id = ?";
    sqlx::query(same).bind(waits.id).execute(&t.pool).await.unwrap();
    let changes = update(&t).await;
    assert_eq!((changes.len(), changes[0].what), (1, What::Rejected));
    let (states, in_use) = versions(&t).await;
    assert_eq!((states[3], in_use), (VersionState::Rejected, Some(3)));
}

#[tokio::test]
async fn what_waits_for_a_deleted_skill_brings_it_not_back() {
    let t = store().await;
    let waits = version(&t, "Send it.", Source::Chat, true).await;
    t.store.delete_skill(waits.skill_id).await.unwrap();
    assert!(update(&t).await.is_empty());
    assert_eq!(versions(&t).await.1, None);
    // Brought back by the owner, it is as any other.
    assert!(t.store.restore_skill(waits.skill_id).await.unwrap());
    assert_eq!(update(&t).await.len(), 1);
    assert_eq!(versions(&t).await, (vec![VersionState::Approved], Some(1)));
}

#[tokio::test]
async fn what_waits_is_put_in_use_when_the_server_starts_before_anything_else() {
    let (f, server) = with_embeddings().await;
    let store = &f.store.store;
    for number in 0..5 {
        let id = remember(store, &format!("The user has {number} giraffes."), true).await;
        support::make_waiting(&f.store.pool, id).await;
    }
    let service = f.service();
    service.resume().await.unwrap();
    until(&f.store.pool, "SELECT COUNT(*) = 5 FROM vectors").await;
    // All of them were there when the first vectors were made.
    assert_eq!(server.requests()[0]["input"].as_array().unwrap().len(), 5);
    assert!(f.server.requests().is_empty(), "no model is asked");
    service.shutdown().await;
}
