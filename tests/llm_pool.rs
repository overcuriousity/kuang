#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use kuang::config::Provider;
use kuang::llm::{Completion, LlmError, Pool, PoolError, Progress, Request};
use kuang::store::Role;
use support::llm::{backend, message, nowhere};
use support::model_server::{ModelServer, Reply};

/// The answer, and the progress with `None` standing for `Restarted`.
async fn call(pool: &Pool) -> (Result<(Completion, String), PoolError>, Vec<Option<String>>) {
    let messages = [message(Role::User, "Hello")];
    let request = Request { system: "", messages: &messages, tools: &[], max_tokens: 100 };
    let mut progress = Vec::new();
    let result = pool
        .call(&request, &mut |p: Progress<'_>| {
            progress.push(match p {
                Progress::Delta(text) => Some(text.to_owned()),
                Progress::Restarted => None,
            });
        })
        .await;
    (result, progress)
}

#[tokio::test]
async fn the_second_backend_answers_when_the_first_is_down() {
    let server = ModelServer::anthropic().await;
    server.reply(Reply::Text("Hi.".into()));
    let pool =
        Pool::new(vec![backend("a", Provider::Openai, nowhere()), backend("b", Provider::Anthropic, server.url())]);
    let (result, progress) = call(&pool).await;
    let (completion, name) = result.unwrap();
    assert_eq!(name, "b");
    assert_eq!(completion.content, "Hi.");
    assert!(!progress.contains(&None));
    assert_eq!(pool.primary().name, "a");
}

#[tokio::test]
async fn text_from_a_failed_backend_is_withdrawn() {
    let first = ModelServer::start().await;
    let second = ModelServer::start().await;
    first.reply(Reply::Status(200, "data: {\"choices\":[{\"delta\":{\"content\":\"Half\"}}]}\n\n".into()));
    second.reply(Reply::Text("Whole answer".into()));
    let pool =
        Pool::new(vec![backend("a", Provider::Openai, first.url()), backend("b", Provider::Openai, second.url())]);
    let (result, progress) = call(&pool).await;
    assert_eq!(result.unwrap().0.content, "Whole answer");
    assert_eq!(progress[..2], [Some("Half".to_owned()), None]);
    assert_eq!(progress[2..].iter().flatten().cloned().collect::<String>(), "Whole answer");
    assert!(!progress[2..].contains(&None));
}

#[tokio::test]
async fn a_full_context_is_reported_not_retried_elsewhere() {
    let first = ModelServer::anthropic().await;
    let second = ModelServer::anthropic().await;
    let full = r#"{"type":"error","error":{"type":"invalid_request_error",
        "message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#;
    first.reply(Reply::Status(400, full.into()));
    let pool = Pool::new(vec![
        backend("a", Provider::Anthropic, first.url()),
        backend("b", Provider::Anthropic, second.url()),
    ]);
    let failure = call(&pool).await.0.unwrap_err();
    assert_eq!(failure.error, LlmError::ContextTooLarge);
    assert_eq!(failure.backend, "a");
    assert_eq!(second.requests().len(), 0);
}

/// Lets the network run without letting the paused clock move by itself.
async fn settle(done: impl Fn() -> bool) {
    let started = std::time::Instant::now();
    while !done() && started.elapsed() < Duration::from_millis(500) {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_rate_limit_waits_as_long_as_the_server_asks() {
    let server = Arc::new(ModelServer::anthropic().await);
    server.reply(Reply::Status(429, "7".into()));
    server.reply(Reply::Text("ok".into()));
    let pool = Pool::new(vec![backend("a", Provider::Anthropic, server.url())]);
    let task = tokio::spawn(async move { call(&pool).await.0 });
    settle(|| false).await;
    assert_eq!(server.requests().len(), 1);
    tokio::time::advance(Duration::from_millis(6900)).await;
    settle(|| false).await;
    assert_eq!(server.requests().len(), 1);
    tokio::time::advance(Duration::from_millis(200)).await;
    settle(|| task.is_finished()).await;
    assert_eq!(server.requests().len(), 2);
    assert_eq!(task.await.unwrap().unwrap().0.content, "ok");
}
