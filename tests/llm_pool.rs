#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use kuang::config::Provider;
use kuang::llm::{Completion, LlmError, Pool, PoolError, Progress, Request};
use kuang::store::Role;
use support::llm::{Waits, backend, message, nowhere, picture, seeing, until};
use support::model_server::{ModelServer, Reply};

/// The answer, and the progress with `None` standing for `Restarted`.
async fn call(pool: &Pool) -> (Result<(Completion, String), PoolError>, Vec<Option<String>>) {
    let messages = [message(Role::User, "Hello")];
    let request = Request { system: "", messages: &messages, tools: &[], max_tokens: 100, schema: None };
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

#[tokio::test(start_paused = true)]
async fn a_rate_limit_waits_as_long_as_the_server_asks() {
    let waits = Waits::record();
    let server = Arc::new(ModelServer::anthropic().await);
    server.reply(Reply::Status(429, "7".into()));
    server.reply(Reply::Text("ok".into()));
    let pool = Pool::new(vec![backend("a", Provider::Anthropic, server.url())]);
    let task = tokio::spawn(async move { call(&pool).await.0 });
    until(|| !waits.all().is_empty()).await;
    assert_eq!(waits.all(), [Duration::from_secs(7)]);
    assert_eq!(server.requests().len(), 1);
    tokio::time::advance(Duration::from_millis(6900)).await;
    for _ in 0..1000 {
        tokio::task::yield_now().await;
    }
    assert_eq!(server.requests().len(), 1);
    tokio::time::advance(Duration::from_millis(200)).await;
    until(|| server.requests().len() == 2).await;
    until(|| task.is_finished()).await;
    assert_eq!(task.await.unwrap().unwrap().0.content, "ok");
}

#[tokio::test]
async fn a_request_with_an_image_goes_to_a_backend_that_sees_it() {
    let (blind, sighted) = (ModelServer::start().await, ModelServer::anthropic().await);
    sighted.reply(Reply::Text("ok".into()));
    (0..2).for_each(|_| blind.reply(Reply::Text("ok".into())));
    let of = |sighted| {
        Pool::new(vec![
            backend("blind", Provider::Openai, blind.url()),
            seeing("sighted", Provider::Anthropic, sighted),
        ])
    };
    let mut messages = [message(Role::User, "Hello")];
    messages[0].images.push(picture("photo.jpg"));
    let request = Request { system: "", messages: &messages, tools: &[], max_tokens: 100, schema: None };
    assert_eq!(of(sighted.url()).call(&request, &mut |_| {}).await.unwrap().1, "sighted");
    assert_eq!(blind.requests().len(), 0);
    assert_eq!(call(&of(sighted.url())).await.0.unwrap().1, "blind");

    // An answer without the image is better than none.
    assert_eq!(of(nowhere()).call(&request, &mut |_| {}).await.unwrap().1, "blind");
    let sent = blind.requests().pop().unwrap()["messages"][0]["content"].clone();
    assert_eq!(sent, "Hello\n\n[image photo.jpg, saved as inbox/photo.jpg; this model cannot see images]");
}

#[tokio::test]
async fn a_server_that_refuses_an_image_is_asked_once_more_without_it() {
    let log = Waits::record();
    let mut messages = [message(Role::User, "Hello")];
    messages[0].images.push(picture("photo.jpg"));
    let request = Request { system: "", messages: &messages, tools: &[], max_tokens: 100, schema: None };
    let body = || r#"{"error":{"message":"no"}}"#.to_owned();
    for provider in [Provider::Openai, Provider::Anthropic] {
        let start = async || match provider {
            Provider::Openai => ModelServer::start().await,
            Provider::Anthropic => ModelServer::anthropic().await,
        };
        for status in [400, 413, 415, 422] {
            let server = start().await;
            server.reply(Reply::Status(status, body()));
            // The pause of a busy server does not bring the image back.
            if status == 400 {
                server.reply(Reply::Status(429, "0".into()));
            }
            server.reply(Reply::Text("ok".into()));
            let pool = Pool::new(vec![seeing("sighted", provider, server.url())]);
            assert_eq!(pool.call(&request, &mut |_| {}).await.unwrap().0.content, "ok");
            let sent = server.requests();
            assert_eq!(sent.len(), if status == 400 { 3 } else { 2 }, "{status}");
            assert!(sent[0].to_string().contains("YWJj"));
            for sent in &sent[1..] {
                let sent = sent.to_string();
                let text = "[image photo.jpg, saved as inbox/photo.jpg; this model server has refused it]";
                assert!(sent.contains(text) && !sent.contains("YWJj"), "{sent}");
            }
        }
        // Then it was not because of the image.
        let server = start().await;
        [400, 400].into_iter().for_each(|status| server.reply(Reply::Status(status, body())));
        let pool = Pool::new(vec![seeing("sighted", provider, server.url())]);
        assert_eq!(pool.call(&request, &mut |_| {}).await.unwrap_err().error, LlmError::Status(400));
        assert_eq!(server.requests().len(), 2);
        // These say something else, and a model without eyes was sent no image.
        let long = r#"{"error":{"message":"prompt is too long: 9 tokens"}}"#;
        for (images, status, body) in [(true, 503, "{}"), (true, 401, "{}"), (true, 400, long), (false, 400, "{}")] {
            let server = start().await;
            server.reply(Reply::Status(status, body.into()));
            let named = if images { seeing("b", provider, server.url()) } else { backend("b", provider, server.url()) };
            Pool::new(vec![named]).call(&request, &mut |_| {}).await.unwrap_err();
            assert_eq!(server.requests().len(), 1, "{images} {status}");
        }
    }
    assert!(log.text().contains("the model server refused the images"), "{}", log.text());
}

#[tokio::test]
async fn a_server_without_eyes_may_also_say_404_or_500_and_then_the_next_one_that_sees_comes_first() {
    let mut messages = [message(Role::User, "Hello")];
    messages[0].images.push(picture("photo.jpg"));
    let request = Request { system: "", messages: &messages, tools: &[], max_tokens: 100, schema: None };
    let with_image = |server: &ModelServer| -> Vec<bool> {
        server.requests().iter().map(|sent| sent.to_string().contains("YWJj")).collect()
    };
    for status in [404, 500] {
        let (first, second, blind) =
            (ModelServer::start().await, ModelServer::anthropic().await, ModelServer::start().await);
        first.reply(Reply::Status(status, "{}".into()));
        second.reply(Reply::Status(status, "{}".into()));
        second.reply(Reply::Text("ok".into()));
        let pool = Pool::new(vec![
            seeing("first", Provider::Openai, first.url()),
            backend("blind", Provider::Openai, blind.url()),
            seeing("second", Provider::Anthropic, second.url()),
        ]);
        assert_eq!(pool.call(&request, &mut |_| {}).await.unwrap().1, "second");
        assert_eq!(with_image(&first), [true], "{status}");
        assert_eq!(with_image(&second), [true, false], "{status}");
        assert_eq!(blind.requests().len(), 0);
        // One that has gone wrong for another reason is asked twice, not more.
        let server = ModelServer::start().await;
        (0..3).for_each(|_| server.reply(Reply::Status(status, "{}".into())));
        let pool = Pool::new(vec![seeing("only", Provider::Openai, server.url())]);
        assert_eq!(pool.call(&request, &mut |_| {}).await.unwrap_err().error, LlmError::Status(status));
        assert_eq!(server.requests().len(), 2);
    }
}
