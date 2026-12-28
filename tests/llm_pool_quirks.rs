#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use kuang::config::Provider;
use kuang::llm::{LlmError, NamedBackend, Pool, PoolError, Request};
use kuang::store::Role;
use serde_json::json;
use support::llm::{Waits, backend, config, message, nowhere, until};
use support::model_server::{ModelServer, Reply};

async fn call(pool: &Pool) -> Result<String, PoolError> {
    let messages = [message(Role::User, "Hello")];
    let request = Request { system: "", messages: &messages, tools: &[], max_tokens: 100, schema: None };
    pool.call(&request, &mut |_| {}).await.map(|(_, name)| name)
}

/// Moves the paused clock over each pause the pool begins, and nothing else. Returns the pauses.
async fn drive(pool: Pool) -> (Result<String, PoolError>, Vec<u64>) {
    let waits = Waits::record();
    let task = tokio::spawn(async move { call(&pool).await });
    let mut passed = 0;
    loop {
        until(|| task.is_finished() || waits.all().len() > passed).await;
        let Some(wait) = waits.all().get(passed).copied() else {
            break;
        };
        tokio::time::advance(wait + Duration::from_millis(1)).await;
        passed += 1;
    }
    (task.await.unwrap(), waits.all().iter().map(Duration::as_secs).collect())
}

fn busy(server: &ModelServer, times: usize, retry_after: &str) {
    for _ in 0..times {
        server.reply(Reply::Status(429, retry_after.into()));
    }
}

fn two(first: &ModelServer, second: &ModelServer) -> Pool {
    Pool::new(vec![backend("a", Provider::Openai, first.url()), backend("b", Provider::Openai, second.url())])
}

#[tokio::test(start_paused = true)]
async fn after_five_waits_that_double_the_next_backend_is_asked() {
    let first = ModelServer::start().await;
    let second = ModelServer::start().await;
    busy(&first, 6, "later");
    second.reply(Reply::Text("ok".into()));
    let (result, waits) = drive(two(&first, &second)).await;
    assert_eq!(result.unwrap(), "b");
    assert_eq!(first.requests().len(), 6);
    assert_eq!(waits, [2, 4, 8, 16, 32]);
}

#[tokio::test(start_paused = true)]
async fn a_long_retry_after_moves_on_at_once() {
    let first = ModelServer::start().await;
    let second = ModelServer::start().await;
    busy(&first, 1, "61");
    second.reply(Reply::Text("ok".into()));
    let (result, waits) = drive(two(&first, &second)).await;
    assert_eq!(result.unwrap(), "b");
    assert_eq!(first.requests().len(), 1);
    assert_eq!(waits, [0_u64; 0]);
}

#[tokio::test(start_paused = true)]
async fn the_last_backend_is_waited_for_at_most_a_minute() {
    let server = ModelServer::start().await;
    busy(&server, 1, "3600");
    server.reply(Reply::Text("ok".into()));
    let (result, waits) = drive(Pool::new(vec![backend("a", Provider::Openai, server.url())])).await;
    assert_eq!(result.unwrap(), "a");
    assert_eq!(waits, [60]);
}

#[tokio::test(start_paused = true)]
async fn a_retry_after_of_zero_still_waits_a_second() {
    let server = ModelServer::start().await;
    busy(&server, 1, "0");
    server.reply(Reply::Text("ok".into()));
    let (result, waits) = drive(Pool::new(vec![backend("a", Provider::Openai, server.url())])).await;
    assert_eq!(result.unwrap(), "a");
    assert_eq!(waits, [1]);
}

#[tokio::test]
async fn the_last_failure_names_its_backend() {
    let server = ModelServer::start().await;
    server.reply(Reply::Status(401, "{}".into()));
    let down = nowhere();
    let host = format!("127.0.0.1:{}", down.port().unwrap());
    let pool =
        Pool::new(vec![backend("a", Provider::Openai, down.clone()), backend("b", Provider::Openai, server.url())]);
    let refused = call(&pool).await.unwrap_err();
    assert_eq!(refused.to_string(), "The model server refused the key for backend b. Check api_key.");

    let unreachable = call(&Pool::new(vec![backend("a", Provider::Anthropic, down)])).await.unwrap_err();
    assert_eq!(unreachable.error, LlmError::Unreachable);
    let sentence = format!("The model server at {host} cannot be reached. Check that it is running.");
    assert_eq!(unreachable.to_string(), sentence);
}

#[tokio::test]
async fn a_backend_is_not_asked_for_more_tokens_than_it_is_set_to_give() {
    let server = ModelServer::start().await;
    server.reply(Reply::Text("ok".into()));
    let mut small = config("a", Provider::Openai, server.url());
    small.max_tokens = 7;
    call(&Pool::new(vec![Arc::new(NamedBackend::new(&small).unwrap())])).await.unwrap();
    assert_eq!(server.requests()[0]["max_tokens"], 7);
}

#[tokio::test]
async fn a_refusal_is_logged_without_what_the_server_repeats_of_the_conversation() {
    let log = Waits::record();
    let server = ModelServer::start().await;
    let pool = Pool::new(vec![backend("a", Provider::Openai, server.url())]);
    let messages = [message(Role::User, "Hello")];
    let request = Request { system: "", messages: &messages, tools: &[], max_tokens: 100, schema: None };
    let long = "x".repeat(5000);
    for (status, body) in [
        (400, json!({"error": {"message": "bad\nfield", "type": "invalid_request"}, "input": "my diary"}).to_string()),
        (404, json!({"object": "error", "message": "no such model", "messages": ["my diary"]}).to_string()),
        (403, json!({"detail": [{"msg": "wrong", "input": "my diary"}]}).to_string()),
        (405, "my diary".to_owned()),
        (422, json!({"error": {"message": long, "type": long}}).to_string()),
    ] {
        server.reply(Reply::Status(status, body));
        pool.call(&request, &mut |_| {}).await.unwrap_err();
        assert!(log.text().contains(&format!("status={status}")), "{}", log.text());
    }
    let text = log.text();
    for part in ["bad field", "invalid_request", "no such model"] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(!text.contains("diary"), "{text}");
    assert!(text.contains(&"x".repeat(200)) && !text.contains(&"x".repeat(201)), "{text}");
}
