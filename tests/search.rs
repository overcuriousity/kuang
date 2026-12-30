//! What is found by words and by meaning, and what must not be.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use kuang::config::Embeddings;
use kuang::llm::LlmError;
use kuang::memory::embed::{Embedder, sentence};
use kuang::memory::search::{Found, Search};
use kuang::store::changes::Undone;
use kuang::store::index::{Indexed, MessageFilter};
use kuang::store::memories::{Added, NewMemory, Source};
use kuang::store::{Origin, Store};
use kuang::tools::redact::Redactor;
use oc_kit::config::Secret;
use serde_json::{Value, json};
use support::llm::{Waits, nowhere};
use support::model_server::{ModelServer, Reply};
use support::{TestStore, add_user, index_words, store};
use time::OffsetDateTime;
use url::Url;

const MODEL: &str = "embeddinggemma-300m";
const KEY: &str = "embeddings-key-1234567890";

fn settings(base_url: Url) -> Embeddings {
    Embeddings {
        base_url,
        api_key: Some(Secret::new(KEY)),
        model: MODEL.into(),
        dimensions: None,
        batch: 32,
        max_chars: 2000,
        min_similarity: 0.3,
        merge_similarity: 0.8,
        query_prefix: "search_query: ".into(),
        document_prefix: "search_document: ".into(),
    }
}

fn embedder(settings: &Embeddings) -> Embedder {
    Embedder::new(settings, Redactor::new([KEY.to_owned()])).unwrap()
}

fn by_words(store: &Store) -> Search {
    Search::new(store.clone(), "alice", None)
}

fn by_both(store: &Store, base_url: Url) -> Search {
    Search::new(store.clone(), "alice", Some(Arc::new(embedder(&settings(base_url)))))
}

/// The vectors with the place that each one names.
fn vectors(of: &[(usize, &[f64])]) -> Reply {
    let data: Vec<Value> =
        of.iter().map(|(index, vector)| json!({"object": "embedding", "index": index, "embedding": vector})).collect();
    Reply::Status(200, json!({"object": "list", "data": data}).to_string())
}

async fn add(store: &Store, content: &str) -> i64 {
    save(store, content, false).await
}

async fn save(store: &Store, content: &str, outside: bool) -> i64 {
    let content = content.to_owned();
    let memory = NewMemory { content, source: Source::Chat, stated: false, outside, quote: None, asked: None };
    match store.add_memory(memory, OffsetDateTime::now_utc()).await.unwrap() {
        Added::New(memory) => memory.id,
        Added::Known(known) => panic!("already there: {known:?}"),
    }
}

fn items(found: Vec<Found>) -> Vec<i64> {
    found.into_iter().map(|found| found.item).collect()
}

async fn memories(search: &Search, text: &str) -> Vec<i64> {
    items(search.memories(text, 10).await.unwrap())
}

/// How many memories have their words in the index.
async fn indexed(t: &TestStore) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM words_memories").fetch_one(&t.pool).await.unwrap()
}

/// A message in the thread of this user, with its words in the index.
async fn say(t: &TestStore, user: i64, thread: &str, content: &str) -> i64 {
    let thread = t.store.thread(user, Some(thread), Origin::Web).await.unwrap().id;
    let run = sqlx::query("INSERT INTO runs (thread_id, kind, status, created_at) VALUES (?, 'chat', 'done', ?)")
        .bind(thread)
        .bind(OffsetDateTime::now_utc())
        .execute(&t.pool)
        .await
        .unwrap()
        .last_insert_rowid();
    let message =
        sqlx::query("INSERT INTO messages (thread_id, run_id, role, content, created_at) VALUES (?, ?, 'user', ?, ?)")
            .bind(thread)
            .bind(run)
            .bind(content)
            .bind(OffsetDateTime::now_utc())
            .execute(&t.pool)
            .await
            .unwrap()
            .last_insert_rowid();
    index_words(&t.pool, "messages", message, content).await;
    message
}

/// An active skill whose first version is in use, or waits.
async fn skill(t: &TestStore, name: &str, summary: &str, waits: bool) -> i64 {
    let now = OffsetDateTime::now_utc();
    let skill = sqlx::query("INSERT INTO skills (name, state, created_at) VALUES (?, 'active', ?)")
        .bind(name)
        .bind(now)
        .execute(&t.pool)
        .await
        .unwrap()
        .last_insert_rowid();
    let version = sqlx::query(
        "INSERT INTO skill_versions (skill_id, version, summary, documentation, state, source, created_at)
         VALUES (?, 1, ?, 'Step by step.', ?, 'chat', ?)",
    )
    .bind(skill)
    .bind(summary)
    .bind(if waits { "waiting" } else { "approved" })
    .bind(now)
    .execute(&t.pool)
    .await
    .unwrap()
    .last_insert_rowid();
    if !waits {
        sqlx::query("UPDATE skills SET version_id = ? WHERE id = ?")
            .bind(version)
            .bind(skill)
            .execute(&t.pool)
            .await
            .unwrap();
    }
    index_words(&t.pool, "skills", skill, summary).await;
    skill
}

#[tokio::test]
async fn words_that_mean_something_to_fts5_are_only_words() {
    let t = store().await;
    let near = add(&t.store, "The user lives near the harbour.").await;
    let col = add(&t.store, "The col of the mountain is 1200 metres high.").await;
    let search = by_words(&t.store);
    let mut found = memories(&search, "AND \"x* NEAR( col:").await;
    found.sort_unstable();
    assert_eq!(found, [near, col]);
    for text in
        ["\"", "*", "(", "text:", "-near", "near\0", "NOT near", "^near", "{near}", "near\"\"\" OR", "''", "+", ""]
    {
        let expected = if text.contains("near") { vec![near] } else { Vec::new() };
        assert_eq!(memories(&search, text).await, expected, "{text:?}");
    }
}

#[tokio::test]
async fn an_inflected_word_is_found() {
    let t = store().await;
    let library = add(&t.store, "Die Bibliothek hat bis acht Uhr offen.").await;
    let libraries = add(&t.store, "Alle Bibliotheken sind montags zu.").await;
    let subscription = add(&t.store, "Son abonnement coûte dix euros.").await;
    let search = by_words(&t.store);
    for text in ["Bibliotheken", "bibliothek", "BIBLIOTHEKEN?"] {
        let mut found = memories(&search, text).await;
        found.sort_unstable();
        assert_eq!(found, [library, libraries], "{text}");
    }
    assert_eq!(memories(&search, "Combien coûtent ses abonnements ?").await[0], subscription);
    // A short word is only itself.
    assert_eq!(memories(&search, "mont").await, [0; 0]);
}

#[tokio::test]
async fn accents_do_not_matter() {
    let t = store().await;
    let tea = add(&t.store, "Der Nutzer trinkt grünen Tee.").await;
    let cafe = add(&t.store, "Il aime le cafe\u{301} noir.").await;
    let search = by_words(&t.store);
    for text in ["grunen", "GRÜNEN", "gru\u{308}nen"] {
        assert_eq!(memories(&search, text).await, [tea], "{text}");
    }
    for text in ["café", "cafe", "CAFÉ", "cafe\u{301}"] {
        assert_eq!(memories(&search, text).await, [cafe], "{text}");
    }
}

#[tokio::test]
async fn japanese_is_found_without_spaces() {
    let t = store().await;
    let tea = add(&t.store, "ユーザーは毎朝緑茶を飲みます。").await;
    let tokyo = add(&t.store, "ユーザーはiPhoneを東京で買いました。").await;
    let search = by_words(&t.store);
    assert_eq!(memories(&search, "緑茶は好きですか").await, [tea]);
    assert_eq!(memories(&search, "茶").await, [tea]);
    assert_eq!(memories(&search, "東京").await, [tokyo]);
    assert_eq!(memories(&search, "iPhone").await, [tokyo]);
    // Both characters are there, but not next to each other.
    assert_eq!(memories(&search, "朝茶").await, [0; 0]);
}

#[tokio::test]
async fn answers_in_another_order_are_put_right() {
    let server = ModelServer::start().await;
    server.reply(vectors(&[(2, &[0.0, 0.0, 5.0]), (0, &[3.0, 4.0, 0.0]), (1, &[0.0, 1.0, 0.0])]));
    let texts = ["a", "b", "c"].map(str::to_owned);
    let found = embedder(&settings(server.url())).documents(&texts).await.unwrap();
    assert_eq!(found, [[0.6, 0.8, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]);
}

#[tokio::test]
async fn a_request_has_the_key_the_prefixes_and_no_more_than_was_set() {
    let server = ModelServer::start().await;
    let settings = Embeddings { batch: 2, max_chars: 40, dimensions: Some(2), ..settings(server.url()) };
    let embedder = embedder(&settings);
    server.reply(vectors(&[(0, &[1.0, 0.0]), (1, &[0.0, 1.0])]));
    server.reply(vectors(&[(0, &[0.0, 1.0])]));
    server.reply(vectors(&[(0, &[1.0, 0.0])]));
    let texts = ["one".to_owned(), format!("The key is {KEY}."), "ä".repeat(50)];
    assert_eq!(embedder.documents(&texts).await.unwrap().len(), 3);
    assert_eq!(embedder.query("two").await.unwrap(), [1.0, 0.0]);
    assert_eq!(embedder.documents(&[]).await.unwrap(), Vec::<Vec<f32>>::new());

    let input = [
        json!(["search_document: one", "search_document: The key is [API-KEY-REDACTED]."]),
        json!([format!("search_document: {}", "ä".repeat(40))]),
        json!(["search_query: two"]),
    ];
    let expected = input.map(|input| json!({"model": MODEL, "input": input, "dimensions": 2}));
    assert_eq!(server.requests(), expected);
    for (path, headers) in server.seen() {
        assert_eq!(path, "/v1/embeddings");
        assert_eq!(headers["authorization"], format!("Bearer {KEY}"));
    }
}

#[tokio::test]
async fn a_vector_of_another_length_is_refused() {
    let server = ModelServer::start().await;
    let plain = embedder(&settings(server.url()));
    let texts = ["a".to_owned(), "b".to_owned()];
    let good: &[f64] = &[1.0, 0.0];
    let raw = |body: &str| Reply::Status(200, body.to_owned());
    for (reply, why) in [
        (vectors(&[(0, good), (1, &[1.0])]), "different lengths"),
        (vectors(&[(0, good), (1, &[0.0, 0.0])]), "only zeros"),
        (vectors(&[(0, good), (1, &[])]), "only zeros"),
        (vectors(&[(0, &[]), (1, &[])]), "only zeros"),
        (vectors(&[(0, good), (0, good)]), "same index"),
        (vectors(&[(0, good), (2, good)]), "index"),
        (vectors(&[(0, good)]), "number of vectors"),
        (vectors(&[(0, good), (1, good), (2, good)]), "number of vectors"),
        (raw(r#"{"data":[{"index":0,"embedding":[1,0]},{"embedding":[1,0]}]}"#), "index"),
        (raw(r#"{"data":[{"index":0,"embedding":[1,0]},{"index":1,"embedding":[1,null]}]}"#), "list of numbers"),
        (raw(r#"{"data":[{"index":0,"embedding":[1,0]},{"index":1,"embedding":[1,1e999]}]}"#), "JSON"),
        (raw(r#"{"data":[{"index":0,"embedding":[1,0]},{"index":1,"embedding":[1e300,1e300]}]}"#), "not finite"),
        (raw(r#"{"data":[{"index":0,"embedding":[1,0]},{"index":1,"embedding":"AACAPw=="}]}"#), "list of numbers"),
        (raw("{}"), "no vectors"),
        (raw("no JSON"), "JSON"),
    ] {
        server.reply(reply);
        match plain.documents(&texts).await {
            Err(LlmError::BadResponse(sentence)) => {
                assert!(sentence.contains(why) && sentence.ends_with('.'), "{why}: {sentence}");
            }
            other => panic!("{why}: {other:?}"),
        }
    }

    server.reply(Reply::Status(400, r#"{"error":"input is larger than the context size"}"#.into()));
    let too_long = plain.documents(&texts).await.unwrap_err();
    assert_eq!(too_long, LlmError::ContextTooLarge);
    assert!(sentence(&too_long).contains("Lower max_chars or batch"));

    // Between two requests, and against what is set.
    let single = embedder(&Embeddings { batch: 1, ..settings(server.url()) });
    server.reply(vectors(&[(0, good)]));
    server.reply(vectors(&[(0, &[1.0, 0.0, 0.0])]));
    assert!(single.documents(&texts).await.unwrap_err().to_string().contains("different lengths"));
    let set = embedder(&Embeddings { dimensions: Some(3), ..settings(server.url()) });
    server.reply(vectors(&[(0, good)]));
    assert!(set.query("a").await.unwrap_err().to_string().contains("dimensions"));
}

#[tokio::test]
async fn an_answer_without_end_is_refused() {
    let server = ModelServer::start().await;
    server.reply(Reply::Status(200, " ".repeat(1024 * 1024)));
    let refused = embedder(&settings(server.url())).query("a").await.unwrap_err();
    assert!(refused.to_string().contains("too long"), "{refused}");
}

#[tokio::test]
async fn a_slow_endpoint_does_not_hold_up_a_search() {
    let t = store().await;
    let tea = add(&t.store, "The user drinks green tea.").await;
    t.store.set_vector(Indexed::Memory, tea, MODEL, &[1.0, 0.0]).await.unwrap();
    let server = ModelServer::start().await;
    server.follow(|request| {
        let is_query = request["input"][0].as_str().unwrap().starts_with("search_query");
        (Duration::from_secs(if is_query { 60 } else { 4 }), vectors(&[(0, &[1.0, 0.0])]))
    });
    let (search, documents) = (by_both(&t.store, server.url()), embedder(&settings(server.url())));
    let started = Instant::now();
    let texts = ["tea".to_owned()];
    let (found, vectors) = tokio::join!(
        async {
            let found = memories(&search, "tea").await;
            (found, started.elapsed())
        },
        documents.documents(&texts)
    );
    let (found, took) = found;
    assert_eq!(found, [tea]);
    assert!(took >= Duration::from_secs(3) && took < Duration::from_secs(20), "{took:?}");
    // Nobody waits for the vectors of what is saved, so those may take longer.
    assert_eq!(vectors.unwrap(), [[1.0, 0.0]]);
}

#[tokio::test]
async fn what_both_searches_find_comes_first() {
    let t = store().await;
    let both = add(&t.store, "The user has a garden behind the house, with old trees and a pond.").await;
    let words = add(&t.store, "Garden garden garden.").await;
    let meaning = add(&t.store, "Roses are what the user likes best.").await;
    let neither = add(&t.store, "The user works on Mondays.").await;
    for (item, vector) in [(both, [0.8, 0.6]), (words, [0.29, 0.957]), (meaning, [1.0, 0.0]), (neither, [-1.0, 0.0])] {
        t.store.set_vector(Indexed::Memory, item, MODEL, &vector).await.unwrap();
    }
    let server = ModelServer::start().await;
    let search = by_both(&t.store, server.url());
    server.reply(vectors(&[(0, &[2.0, 0.0])]));
    let found = search.memories("garden", 10).await.unwrap();
    let expected = [(both, 2.0 / 62.0), (meaning, 1.0 / 61.0), (words, 1.0 / 61.0)];
    assert_eq!(found, expected.map(|(item, score)| Found { item, score }));

    server.reply(vectors(&[(0, &[2.0, 0.0])]));
    assert_eq!(items(search.memories("garden", 1).await.unwrap()), [both]);
    // Nothing is asked for a text without content.
    assert_eq!(memories(&search, " \n").await, [0; 0]);
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn without_an_endpoint_words_are_enough() {
    let t = store().await;
    let tea = add(&t.store, "The user drinks green tea.").await;
    add(&t.store, "The user works on Mondays.").await;
    assert_eq!(memories(&by_words(&t.store), "Which tea?").await, [tea]);

    t.store.set_vector(Indexed::Memory, tea, MODEL, &[1.0, 0.0]).await.unwrap();
    assert_eq!(memories(&by_both(&t.store, nowhere()), "Which tea?").await, [tea]);
    let server = ModelServer::start().await;
    server.reply(vectors(&[(0, &[0.0, 0.0])]));
    assert_eq!(memories(&by_both(&t.store, server.url()), "Which tea?").await, [tea]);
}

/// Moves the clock on without letting it stand, which the database would take for a pause without end.
async fn later(seconds: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(seconds)).await;
    tokio::time::resume();
}

fn log_lines(log: &Waits) -> usize {
    log.text().lines().filter(|line| line.contains("WARN") || line.contains("INFO")).count()
}

#[tokio::test]
async fn the_log_has_one_line_when_the_endpoint_fails_and_one_when_it_works_again() {
    let log = Waits::record();
    let t = store().await;
    let tea = add(&t.store, "The user drinks green tea.").await;
    t.store.set_vector(Indexed::Memory, tea, MODEL, &[1.0, 0.0]).await.unwrap();
    let server = ModelServer::start().await;
    let search = by_both(&t.store, server.url());
    let before = log_lines(&log);
    let refusal = || Reply::Status(500, r#"{"error":{"message":"cannot embed my secret tea"}}"#.into());
    let mut counts = Vec::new();
    for reply in [vectors(&[(0, &[1.0, 0.0])]), refusal(), refusal(), vectors(&[(0, &[1.0, 0.0])]), refusal()] {
        server.reply(reply);
        assert_eq!(memories(&search, "my secret tea").await, [tea]);
        counts.push(log_lines(&log) - before);
        later(31).await;
    }
    assert_eq!(counts, [0, 1, 1, 2, 3], "{}", log.text());
    assert!(!log.text().contains("secret"), "{}", log.text());
}

#[tokio::test]
async fn the_log_names_the_embeddings_endpoint_and_not_the_model_server() {
    let log = Waits::record();
    let t = store().await;
    let tea = add(&t.store, "The user drinks green tea.").await;
    t.store.set_vector(Indexed::Memory, tea, MODEL, &[1.0, 0.0]).await.unwrap();
    memories(&by_both(&t.store, nowhere()), "tea").await;
    for (status, body) in [(200, "{}"), (401, "{}"), (404, "{}"), (429, "{}"), (413, "{}")] {
        let server = ModelServer::start().await;
        server.reply(Reply::Status(status, body.into()));
        memories(&by_both(&t.store, server.url()), "tea").await;
    }
    let text = log.text();
    assert_eq!(text.matches("The embeddings endpoint").count(), 5, "{text}");
    assert!(!text.to_lowercase().contains("model server"), "{text}");
    assert!(text.contains("max_chars") && text.contains("batch"), "{text}");
}

#[tokio::test]
async fn after_a_failure_the_endpoint_is_left_alone_for_30_seconds() {
    let t = store().await;
    let tea = add(&t.store, "The user drinks green tea.").await;
    let cat = add(&t.store, "The user has a cat.").await;
    t.store.set_vector(Indexed::Memory, cat, MODEL, &[1.0, 0.0]).await.unwrap();
    let server = ModelServer::start().await;
    let search = by_both(&t.store, server.url());
    server.reply(Reply::Status(500, "{}".into()));
    assert_eq!(memories(&search, "tea").await, [tea]);
    server.reply(vectors(&[(0, &[1.0, 0.0])]));
    assert_eq!(memories(&search, "tea").await, [tea]);
    later(28).await;
    assert_eq!(memories(&search, "tea").await, [tea]);
    assert_eq!(server.requests().len(), 1);
    later(3).await;
    assert_eq!(memories(&search, "tea").await, [cat, tea]);
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn vectors_of_another_length_are_logged_once() {
    let log = Waits::record();
    let t = store().await;
    let tea = add(&t.store, "The user drinks green tea.").await;
    t.store.set_vector(Indexed::Memory, tea, MODEL, &[1.0, 0.0, 0.0]).await.unwrap();
    let server = ModelServer::start().await;
    server.follow(|_| (Duration::ZERO, vectors(&[(0, &[1.0, 0.0])])));
    let search = by_both(&t.store, server.url());
    let before = log_lines(&log);
    for _ in 0..3 {
        assert_eq!(memories(&search, "tea").await, [tea]);
    }
    assert_eq!(log_lines(&log) - before, 1, "{}", log.text());
    t.store.set_vector(Indexed::Memory, tea, MODEL, &[1.0, 0.0]).await.unwrap();
    for _ in 0..2 {
        assert_eq!(memories(&search, "beverages").await, [tea]);
    }
    assert_eq!(log_lines(&log) - before, 2, "{}", log.text());
}

#[tokio::test]
async fn an_endpoint_that_drips_is_given_up() {
    let server = ModelServer::start().await;
    server.reply(Reply::Drip(Duration::from_millis(50)));
    let started = Instant::now();
    let refused = embedder(&settings(server.url())).query("a").await.unwrap_err();
    assert_eq!(refused, LlmError::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
}

#[tokio::test]
async fn common_words_do_not_push_out_the_best_match_by_meaning() {
    let t = store().await;
    let mut others = Vec::new();
    for number in 0..40 {
        let id = add(&t.store, &format!("The user keeps thing number {number} in the house.")).await;
        // From 0.35 to 0.74, in no order.
        let near = 0.35 + 0.01 * f64::from(number * 7 % 40);
        let vector = [near as f32, (1.0 - near * near).sqrt() as f32];
        t.store.set_vector(Indexed::Memory, id, MODEL, &vector).await.unwrap();
        others.push(id);
    }
    let roses = "Roses are what the user likes to see in every room, above all the old kinds that smell, and in \
                 summer they come from the garden of a neighbour who has grown them for thirty years.";
    let roses = add(&t.store, roses).await;
    t.store.set_vector(Indexed::Memory, roses, MODEL, &[0.8, 0.6]).await.unwrap();
    let server = ModelServer::start().await;
    server.follow(|_| (Duration::ZERO, vectors(&[(0, &[1.0, 0.0])])));
    let search = by_both(&t.store, server.url());
    assert_eq!(memories(&search, "Which flowers does the user prefer?").await[0], roses);

    // A rare word still counts beside them.
    let mut found = memories(&search, "Where is the user's thing number 17?").await;
    found.truncate(2);
    assert!(found.contains(&others[17]), "{found:?}");
}

#[tokio::test]
async fn a_question_of_common_words_goes_by_meaning_or_by_all_of_them() {
    let t = store().await;
    let mut all = Vec::new();
    for number in 0..8 {
        all.push(add(&t.store, &format!("The user knows person{number}.")).await);
    }
    t.store.set_vector(Indexed::Memory, all[3], MODEL, &[1.0, 0.0]).await.unwrap();
    let server = ModelServer::start().await;
    let search = by_both(&t.store, server.url());
    server.reply(vectors(&[(0, &[1.0, 0.0])]));
    assert_eq!(memories(&search, "Who is the user?").await, [all[3]]);
    assert_eq!(memories(&by_words(&t.store), "Who is the user?").await.len(), 8);
    // Without an answer there is no meaning to go by.
    server.reply(Reply::Status(500, "{}".into()));
    assert_eq!(memories(&search, "Who is the user?").await.len(), 8);
}

#[tokio::test]
async fn a_word_is_common_from_more_than_a_quarter_of_8_on() {
    let t = store().await;
    let garden = add(&t.store, "A garden with a pond.").await;
    let pond = add(&t.store, "Another garden, larger.").await;
    for number in 0..5 {
        add(&t.store, &format!("Something else is {number}{number}{number}.")).await;
    }
    let search = by_words(&t.store);
    let sorted = async |text| {
        let mut found = memories(&search, text).await;
        found.sort_unstable();
        found
    };
    add(&t.store, "The last of the eight.").await;
    assert_eq!(sorted("garden pond").await, [garden, pond]);
    let third = add(&t.store, "The third garden.").await;
    assert_eq!(sorted("garden pond").await, [garden]);
    t.store.delete_memory(third).await.unwrap();
    assert_eq!(sorted("garden pond").await, [garden, pond]);
}

#[tokio::test]
async fn messages_do_not_change_the_weight_of_a_word_among_memories() {
    let t = store().await;
    let garden = add(&t.store, "There is a garden.").await;
    let teapots = [add(&t.store, "There is a teapot.").await, add(&t.store, "There was a teapot.").await];
    let search = by_words(&t.store);
    let expected = [garden, teapots[1], teapots[0]];
    assert_eq!(memories(&search, "garden teapot").await, expected);
    for _ in 0..30 {
        say(&t, t.user, "home", "The garden is green.").await;
    }
    assert_eq!(memories(&search, "garden teapot").await, expected);
}

#[tokio::test]
async fn a_combining_mark_stays_with_its_character() {
    let t = store().await;
    let eats = add(&t.store, "ผู้ใช้ชอบกินข้าวผัด").await;
    // It has both consonants next to each other, and the same mark elsewhere.
    add(&t.store, "เราพบกันที่ร้านกิ่งไม้").await;
    let search = by_words(&t.store);
    assert_eq!(memories(&search, "กิน").await, [eats]);
    assert_eq!(memories(&search, "กัน").await.len(), 1);
    let lao = add(&t.store, "ຂ້ອຍມັກກິນເຂົ້າ").await;
    add(&t.store, "ພວກເຮົາພົບກັນມື້ນີ້").await;
    assert_eq!(memories(&search, "ກິນ").await, [lao]);
    let hindi = add(&t.store, "उसे हिन्दी पसंद है").await;
    assert_eq!(memories(&search, "हिन्दी").await, [hindi]);
}

#[tokio::test]
async fn a_long_text_is_searched_from_its_beginning_to_its_end() {
    let t = store().await;
    let roses = add(&t.store, "薔薇です。").await;
    let filler: String = (0..200).filter_map(|n| char::from_u32(0x5000 + n)).collect();
    let search = by_words(&t.store);
    let end: String = filler.chars().skip(150).collect();
    let ends = add(&t.store, &end).await;
    assert_eq!(memories(&search, &filler).await, [ends]);

    let latin = add(&t.store, "The word is zebra.").await;
    let words: String = (0..40).map(|n| format!("w{n:02} ")).collect();
    let mut found = memories(&search, &format!("zebra {words} 薔薇、{filler}")).await;
    found.sort_unstable();
    assert_eq!(found, [roses, ends, latin]);
}

#[tokio::test]
async fn a_vector_of_other_dimensions_is_missing() {
    let t = store().await;
    let tea = add(&t.store, "The user drinks green tea.").await;
    let with = |dimensions| embedder(&Embeddings { dimensions, ..settings(nowhere()) }).model().to_owned();
    assert_eq!(with(None), MODEL);
    assert_eq!(with(Some(256)), format!("{MODEL}@256"));
    t.store.set_vector(Indexed::Memory, tea, &with(Some(768)), &[1.0, 0.0]).await.unwrap();
    for (dimensions, count) in [(Some(768), 0), (Some(256), 1), (None, 1)] {
        let missing = t.store.missing_vectors(Indexed::Memory, &with(dimensions), 10).await.unwrap();
        assert_eq!(missing.len(), count, "{dimensions:?}");
    }
}

#[tokio::test]
async fn only_the_owners_runs_are_found() {
    let t = store().await;
    let guest = add_user(&t.pool, "bob").await;
    let own = support::worker_run(&t.pool, t.user, "a", "done").await;
    let other = support::worker_run(&t.pool, guest, "b", "done").await;
    for run in [own, other] {
        index_words(&t.pool, "runs", run, "Sort the photos").await;
        t.store.set_vector(Indexed::Run, run, MODEL, &[1.0, 0.0]).await.unwrap();
    }
    assert_eq!(items(by_words(&t.store).runs("photos", 10).await.unwrap()), [own]);
    let server = ModelServer::start().await;
    server.reply(vectors(&[(0, &[1.0, 0.0])]));
    assert_eq!(items(by_both(&t.store, server.url()).runs("pictures", 10).await.unwrap()), [own]);
}

#[tokio::test]
async fn a_memory_that_is_not_active_is_not_found() {
    let t = store().await;
    let server = ModelServer::start().await;
    server.follow(|_| (Duration::ZERO, vectors(&[(0, &[1.0, 0.0])])));
    let search = by_both(&t.store, server.url());
    let has_vector = async |id: i64| t.store.set_vector(Indexed::Memory, id, MODEL, &[1.0, 0.0]).await.unwrap();

    let waits = save(&t.store, "The user drinks green tea.", true).await;
    support::make_waiting(&t.pool, waits).await;
    has_vector(waits).await;
    assert_eq!((memories(&search, "tea").await, indexed(&t).await), (vec![], 0));
    support::approve_waiting(&t.store, &t.pool).await;
    assert_eq!((memories(&search, "tea").await, indexed(&t).await), (vec![waits], 1));

    let Added::New(edited) =
        t.store.edit_memory(waits, "The user drinks black tea.", OffsetDateTime::now_utc()).await.unwrap().unwrap()
    else {
        panic!("not edited")
    };
    has_vector(edited.id).await;
    assert_eq!((memories(&search, "tea").await, indexed(&t).await), (vec![edited.id], 1));
    assert_eq!(memories(&by_words(&t.store), "green").await, [0; 0]);

    // Undoing goes the same way.
    let edit = t.store.changes(1, None).await.unwrap()[0].id;
    assert!(matches!(t.store.undo(edit, OffsetDateTime::now_utc()).await.unwrap(), Undone::Done(_)));
    assert_eq!((memories(&search, "tea").await, indexed(&t).await), (vec![waits], 1));
    assert_eq!(memories(&by_words(&t.store), "green").await, [waits]);
    assert_eq!(memories(&by_words(&t.store), "black").await, [0; 0]);
}

#[tokio::test]
async fn a_refused_change_leaves_the_words_as_they_were() {
    let t = store().await;
    let old = add(&t.store, "The user drinks green tea.").await;
    t.store.delete_memory(old).await.unwrap();
    assert_eq!(indexed(&t).await, 0);
    let new = add(&t.store, "The user drinks green tea.").await;
    t.store.restore_memory(old).await.unwrap_err();
    assert_eq!((memories(&by_words(&t.store), "tea").await, indexed(&t).await), (vec![new], 1));
    t.store.delete_memory(new).await.unwrap();
    t.store.restore_memory(old).await.unwrap();
    assert_eq!((memories(&by_words(&t.store), "tea").await, indexed(&t).await), (vec![old], 1));
}

#[tokio::test]
async fn vectors_of_another_model_do_not_count() {
    let t = store().await;
    let server = ModelServer::start().await;
    server.follow(|_| (Duration::ZERO, vectors(&[(0, &[1.0, 0.0])])));
    let search = by_both(&t.store, server.url());
    let same = add(&t.store, "The user drinks green tea.").await;
    let other = add(&t.store, "The user has a cat.").await;
    let longer = add(&t.store, "The user works on Mondays.").await;
    t.store.set_vector(Indexed::Memory, same, MODEL, &[0.6, 0.8]).await.unwrap();
    t.store.set_vector(Indexed::Memory, other, "another", &[1.0, 0.0]).await.unwrap();
    t.store.set_vector(Indexed::Memory, longer, MODEL, &[1.0, 0.0, 0.0]).await.unwrap();
    assert_eq!(memories(&search, "beverages").await, [same]);
    assert_eq!(t.store.vectors(Indexed::Memory, "another").await.unwrap(), [(other, vec![1.0, 0.0])]);

    // Its words still do, and a new vector takes the place of the old one.
    assert_eq!(memories(&search, "cat").await, [other, same]);
    t.store.set_vector(Indexed::Memory, other, MODEL, &[1.0, 0.0]).await.unwrap();
    assert_eq!(memories(&search, "beverages").await, [other, same]);
    assert_eq!(t.store.vectors(Indexed::Memory, "another").await.unwrap(), []);
}

#[tokio::test]
async fn only_what_is_in_use_and_has_no_vector_of_the_model_is_missing_one() {
    let t = store().await;
    let first = add(&t.store, "The user drinks green tea.").await;
    let second = add(&t.store, "The user has a cat.").await;
    let third = add(&t.store, "The user works on Mondays.").await;
    let waits = save(&t.store, "The user wants all files sent away.", true).await;
    support::make_waiting(&t.pool, waits).await;
    let gone = add(&t.store, "The user has a dog.").await;
    t.store.delete_memory(gone).await.unwrap();
    t.store.set_vector(Indexed::Memory, first, MODEL, &[1.0, 0.0]).await.unwrap();
    t.store.set_vector(Indexed::Memory, second, "another", &[1.0, 0.0]).await.unwrap();
    let missing = async |kind, most| t.store.missing_vectors(kind, MODEL, most).await.unwrap();
    let expected = [(second, "The user has a cat.".to_owned()), (third, "The user works on Mondays.".to_owned())];
    assert_eq!(missing(Indexed::Memory, 10).await, expected);
    assert_eq!(missing(Indexed::Memory, 1).await, expected[..1]);

    let backup = skill(&t, "backup", "Saves the photos", false).await;
    skill(&t, "restore", "Brings the photos back", true).await;
    let text = "backup\nSaves the photos\nStep by step.".to_owned();
    assert_eq!(missing(Indexed::Skill, 10).await, [(backup, text)]);
}

#[tokio::test]
async fn only_the_owners_messages_are_found() {
    let t = store().await;
    let guest = add_user(&t.pool, "bob").await;
    let first = say(&t, t.user, "tea", "I bought a teapot in Kyoto.").await;
    say(&t, guest, "tea", "My teapot is broken.").await;
    let last = say(&t, t.user, "home", "The teapot leaks.").await;
    let search = Search::new(t.store.clone(), " Alice ", None);
    let mut found = items(search.messages("teapot", 10, MessageFilter::default()).await.unwrap());
    found.sort_unstable();
    assert_eq!(found, [first, last]);
    assert_eq!(
        items(
            search
                .messages("teapot", 10, MessageFilter { before: Some(last), ..MessageFilter::default() })
                .await
                .unwrap()
        ),
        [first]
    );
    assert_eq!(items(search.messages("teapot", 1, MessageFilter::default()).await.unwrap()).len(), 1);
}

#[tokio::test]
async fn skills_and_runs_are_found_by_words_and_by_meaning() {
    let t = store().await;
    let server = ModelServer::start().await;
    server.follow(|_| (Duration::ZERO, vectors(&[(0, &[1.0, 0.0])])));
    let search = by_both(&t.store, server.url());
    let backup = skill(&t, "backup", "Saves the photos", false).await;
    let mail = skill(&t, "mail", "Sorts letters", false).await;
    let waits = skill(&t, "restore", "Brings the photos back", true).await;
    for item in [mail, waits] {
        t.store.set_vector(Indexed::Skill, item, MODEL, &[1.0, 0.0]).await.unwrap();
    }
    let mut found = items(search.skills("photos", 10).await.unwrap());
    found.sort_unstable();
    assert_eq!(found, [backup, mail]);
    sqlx::query("UPDATE skills SET state = 'deleted'").execute(&t.pool).await.unwrap();
    assert_eq!(search.skills("photos", 10).await.unwrap(), []);

    let sorted = support::worker_run(&t.pool, t.user, "a", "done").await;
    let written = support::worker_run(&t.pool, t.user, "b", "done").await;
    index_words(&t.pool, "runs", sorted, "Sort the photos of the holiday").await;
    index_words(&t.pool, "runs", written, "Write a letter").await;
    t.store.set_vector(Indexed::Run, written, MODEL, &[1.0, 0.0]).await.unwrap();
    let mut found = items(search.runs("photos", 10).await.unwrap());
    found.sort_unstable();
    assert_eq!(found, [sorted, written]);
}

#[tokio::test]
async fn what_has_the_same_number_in_another_kind_stays_apart() {
    let t = store().await;
    let memory = add(&t.store, "The user drinks green tea.").await;
    let message = say(&t, t.user, "tea", "Tea is good.").await;
    let skill = skill(&t, "tea", "Makes tea", false).await;
    let run = support::worker_run(&t.pool, t.user, "a", "done").await;
    sqlx::query("UPDATE runs SET id = 1000 WHERE id = ?").bind(run).execute(&t.pool).await.unwrap();
    index_words(&t.pool, "runs", 1000, "Buy tea").await;
    assert_eq!((memory, message, skill), (1, 1, 1));
    let search = by_words(&t.store);
    assert_eq!(memories(&search, "tea").await, [1]);
    assert_eq!(items(search.messages("tea", 10, MessageFilter::default()).await.unwrap()), [1]);
    assert_eq!(items(search.skills("tea", 10).await.unwrap()), [1]);
    assert_eq!(items(search.runs("tea", 10).await.unwrap()), [1000]);

    sqlx::query("DELETE FROM words_messages WHERE rowid = 1").execute(&t.pool).await.unwrap();
    assert_eq!(search.messages("tea", 10, MessageFilter::default()).await.unwrap(), []);
    assert_eq!(memories(&search, "tea").await, [1]);
    // Another text for the same item takes the place of the first.
    index_words(&t.pool, "skills", 1, "Makes coffee").await;
    assert_eq!(search.skills("tea", 10).await.unwrap(), []);
    assert_eq!(items(search.skills("coffee", 10).await.unwrap()), [1]);
}

#[tokio::test]
async fn a_word_is_the_same_with_and_without_a_sign_for_its_look() {
    let t = store().await;
    let plain = add(&t.store, "The user has the number 1 on the door of 葛城.").await;
    let styled = add(&t.store, "The user's flat is 2\u{fe0f}\u{20e3} in 辻\u{e0100}堂.").await;
    let search = by_words(&t.store);
    for text in ["1", "1\u{fe0f}\u{20e3}", "葛城", "葛\u{e0100}城"] {
        assert_eq!(memories(&search, text).await, [plain], "{text:?}");
    }
    for text in ["2", "2\u{fe0f}\u{20e3}", "辻堂", "辻\u{e0101}堂"] {
        assert_eq!(memories(&search, text).await, [styled], "{text:?}");
    }
}

#[tokio::test]
async fn common_words_are_searched_when_the_others_find_nothing() {
    let t = store().await;
    let first = say(&t, t.user, "tea", "The tea is cold.").await;
    let mut last = 0;
    for number in 0..10 {
        last = say(&t, t.user, "tea", &format!("More tea, cup {number}.")).await;
    }
    let kettle = say(&t, t.user, "tea", "The kettle makes tea.").await;
    let search = by_words(&t.store);
    let found = async |before| {
        items(search.messages("kettle tea", 20, MessageFilter { before, ..MessageFilter::default() }).await.unwrap())
    };
    assert_eq!(found(None).await, [kettle]);
    // Only the kettle is uncommon, and that message is not among those looked through.
    let mut before = found(Some(last)).await;
    before.sort_unstable();
    assert_eq!(before, (first..last).collect::<Vec<_>>());
}
