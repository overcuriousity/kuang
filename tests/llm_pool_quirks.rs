#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use kuang::config::Provider;
use kuang::llm::{LlmError, NamedBackend, Pool, PoolError, Request};
use kuang::store::Role;
use support::llm::{backend, config, message, nowhere};
use support::model_server::{ModelServer, Reply};
use tokio::time::Instant;

async fn call(pool: &Pool) -> Result<String, PoolError> {
    let messages = [message(Role::User, "Hello")];
    let request = Request { system: "", messages: &messages, tools: &[], max_tokens: 100 };
    pool.call(&request, &mut |_| {}).await.map(|(_, name)| name)
}

/// Moves the paused clock in steps, letting the network run in between, until the call ends.
async fn drive(pool: Pool) -> (Result<String, PoolError>, Duration) {
    let started = Instant::now();
    let task = tokio::spawn(async move { call(&pool).await });
    loop {
        let settling = std::time::Instant::now();
        while !task.is_finished() && settling.elapsed() < Duration::from_millis(30) {
            tokio::task::yield_now().await;
        }
        if task.is_finished() {
            return (task.await.unwrap(), started.elapsed());
        }
        tokio::time::advance(Duration::from_secs(1)).await;
    }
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
    let (result, waited) = drive(two(&first, &second)).await;
    assert_eq!(result.unwrap(), "b");
    assert_eq!(first.requests().len(), 6);
    // 2 + 4 + 8 + 16 + 32
    assert!((62..=68).contains(&waited.as_secs()), "{waited:?}");
}

#[tokio::test(start_paused = true)]
async fn a_long_retry_after_moves_on_at_once() {
    let first = ModelServer::start().await;
    let second = ModelServer::start().await;
    busy(&first, 1, "61");
    second.reply(Reply::Text("ok".into()));
    let (result, waited) = drive(two(&first, &second)).await;
    assert_eq!(result.unwrap(), "b");
    assert_eq!(first.requests().len(), 1);
    assert!(waited < Duration::from_secs(2), "{waited:?}");
}

#[tokio::test(start_paused = true)]
async fn the_last_backend_is_waited_for_at_most_a_minute() {
    let server = ModelServer::start().await;
    busy(&server, 1, "3600");
    server.reply(Reply::Text("ok".into()));
    let (result, waited) = drive(Pool::new(vec![backend("a", Provider::Openai, server.url())])).await;
    assert_eq!(result.unwrap(), "a");
    assert!((60..=62).contains(&waited.as_secs()), "{waited:?}");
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
