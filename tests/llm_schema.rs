#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use kuang::config::Provider;
use kuang::llm::{Completion, Finish, LlmError, Pool, PoolError, Request};
use kuang::store::Role;
use serde_json::{Value, json};
use support::llm::{Waits, backend, message, nowhere};
use support::model_server::{ModelServer, Reply};

const ANSWER: &str = r#"{"met":"yes"}"#;

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {"met": {"type": "string", "enum": ["yes", "no"]}},
        "required": ["met"],
        "additionalProperties": false,
    })
}

async fn server_of(provider: Provider) -> ModelServer {
    match provider {
        Provider::Openai => ModelServer::start().await,
        Provider::Anthropic => ModelServer::anthropic().await,
    }
}

/// The member of a request that carries the schema.
fn member(provider: Provider) -> &'static str {
    match provider {
        Provider::Openai => "response_format",
        Provider::Anthropic => "output_config",
    }
}

async fn ask(pool: &Pool, schema: Option<&Value>) -> Result<(Completion, String), PoolError> {
    let messages = [message(Role::User, "Was it done?")];
    let request = Request { system: "Judge.", messages: &messages, tools: &[], max_tokens: 100, schema };
    pool.call(&request, &mut |_| {}).await
}

fn refusal(status: u16) -> Reply {
    Reply::Status(status, r#"{"error":{"message":"this field is not supported"}}"#.into())
}

#[tokio::test]
async fn an_openai_server_is_sent_the_schema_as_a_strict_response_format() {
    let server = ModelServer::start().await;
    server.reply(Reply::Text(ANSWER.into()));
    let pool = Pool::new(vec![backend("local", Provider::Openai, server.url())]);
    let (completion, _) = ask(&pool, Some(&schema())).await.unwrap();
    assert_eq!(completion.content, ANSWER);
    let expected = json!({
        "model": "m",
        "messages": [{"role": "system", "content": "Judge."}, {"role": "user", "content": "Was it done?"}],
        "stream": true,
        "stream_options": {"include_usage": true},
        "max_tokens": 100,
        "response_format": {
            "type": "json_schema",
            "json_schema": {"name": "answer", "strict": true, "schema": schema()},
        },
    });
    assert_eq!(server.requests(), [expected]);
}

#[tokio::test]
async fn an_anthropic_server_is_sent_the_schema_as_the_output_format() {
    let server = ModelServer::anthropic().await;
    server.reply(Reply::Text(ANSWER.into()));
    let pool = Pool::new(vec![backend("claude", Provider::Anthropic, server.url())]);
    let (completion, _) = ask(&pool, Some(&schema())).await.unwrap();
    assert_eq!(completion.content, ANSWER);
    let mark = json!({"type": "ephemeral"});
    let expected = json!({
        "model": "m",
        "max_tokens": 100,
        "system": [{"type": "text", "text": "Judge.", "cache_control": mark}],
        "messages": [{"role": "user", "content": [{"type": "text", "text": "Was it done?", "cache_control": mark}]}],
        "stream": true,
        "output_config": {"format": {"type": "json_schema", "schema": schema()}},
    });
    assert_eq!(server.requests(), [expected]);
}

/// Servers have the model write the fields in the order in which the schema names them.
#[tokio::test]
async fn the_fields_of_a_schema_are_sent_in_the_order_they_were_given_in() {
    let text = r#"{"type":"object","properties":{"quote":{"type":"string"},"answer":{"type":"string"}},"required":["quote","answer"],"additionalProperties":false}"#;
    let schema: Value = serde_json::from_str(text).unwrap();
    for provider in [Provider::Openai, Provider::Anthropic] {
        let server = server_of(provider).await;
        server.reply(Reply::Text(ANSWER.into()));
        ask(&Pool::new(vec![backend("b", provider, server.url())]), Some(&schema)).await.unwrap();
        assert!(server.texts()[0].contains(text), "{}", server.texts()[0]);
    }
}

#[tokio::test]
async fn a_refused_schema_is_not_sent_again_after_waiting_for_a_busy_server() {
    for provider in [Provider::Openai, Provider::Anthropic] {
        let server = server_of(provider).await;
        server.reply(refusal(400));
        server.reply(Reply::Status(429, "0".into()));
        server.reply(Reply::Text(ANSWER.into()));
        let pool = Pool::new(vec![backend("b", provider, server.url())]);
        ask(&pool, Some(&schema())).await.unwrap();
        let sent: Vec<bool> = server.requests().iter().map(|r| r.get(member(provider)).is_some()).collect();
        assert_eq!(sent, [true, false, false], "{provider:?}");
    }
}

#[test]
fn a_log_has_a_line_that_a_thread_without_one_was_the_first_to_reach() {
    let say = || tracing::warn!("said");
    let log = Waits::record();
    std::thread::spawn(say).join().unwrap();
    say();
    assert_eq!(log.text().matches("said").count(), 1);
}

#[tokio::test]
async fn the_log_warns_of_a_server_that_takes_no_schemas_and_names_it() {
    let waits = Waits::record();
    let server = ModelServer::start().await;
    server.reply(refusal(400));
    server.reply(Reply::Text(ANSWER.into()));
    let pool = Pool::new(vec![backend("local", Provider::Openai, server.url())]);
    ask(&pool, Some(&schema())).await.unwrap();
    let log = waits.text();
    let host = format!("127.0.0.2:{}", server.url().port().unwrap());
    for said in ["the model server refused a request", "the model server takes no schemas"] {
        let line = log.lines().find(|line| line.contains(said)).unwrap();
        assert!(line.contains("WARN") && line.contains(&host), "{line}");
    }
}

#[tokio::test]
async fn a_request_without_a_schema_says_nothing_about_a_format() {
    for provider in [Provider::Openai, Provider::Anthropic] {
        let server = server_of(provider).await;
        server.reply(Reply::Text("Yes.".into()));
        ask(&Pool::new(vec![backend("b", provider, server.url())]), None).await.unwrap();
        assert!(server.requests()[0].get(member(provider)).is_none());
    }
}

#[tokio::test]
async fn a_server_that_refuses_a_schema_is_asked_once_more_without_it_and_never_sent_one_again() {
    for provider in [Provider::Openai, Provider::Anthropic] {
        for status in [400, 422] {
            let server = server_of(provider).await;
            server.reply(refusal(status));
            for _ in 0..3 {
                server.reply(Reply::Text(ANSWER.into()));
            }
            let named = backend("b", provider, server.url());
            // What one role has learned about a backend holds for the others.
            for pool in [Pool::new(vec![named.clone()]), Pool::new(vec![named.clone()]), Pool::new(vec![named])] {
                assert_eq!(ask(&pool, Some(&schema())).await.unwrap().0.content, ANSWER);
            }
            let mut requests = server.requests();
            let sent: Vec<bool> = requests.iter().map(|r| r.get(member(provider)).is_some()).collect();
            assert_eq!(sent, [true, false, false, false], "{provider:?} {status}");
            requests[0].as_object_mut().unwrap().remove(member(provider));
            assert_eq!(requests[0], requests[1]);
        }
    }
}

#[tokio::test]
async fn one_backend_that_refuses_a_schema_does_not_keep_it_from_another() {
    let (first, second) = (ModelServer::start().await, ModelServer::anthropic().await);
    first.reply(refusal(400));
    first.reply(Reply::Status(500, "{}".into()));
    second.reply(Reply::Text(ANSWER.into()));
    let pool = Pool::new(vec![
        backend("gone", Provider::Openai, nowhere()),
        backend("first", Provider::Openai, first.url()),
        backend("second", Provider::Anthropic, second.url()),
    ]);
    let (completion, name) = ask(&pool, Some(&schema())).await.unwrap();
    assert_eq!((completion.content.as_str(), name.as_str()), (ANSWER, "second"));
    assert_eq!(first.requests().len(), 2);
    assert!(second.requests()[0].get("output_config").is_some());
}

#[tokio::test]
async fn a_server_that_refuses_the_request_for_another_reason_is_still_sent_schemas() {
    let server = ModelServer::start().await;
    for reply in [refusal(400), refusal(400), Reply::Text(ANSWER.into())] {
        server.reply(reply);
    }
    let pool = Pool::new(vec![backend("local", Provider::Openai, server.url())]);
    assert_eq!(ask(&pool, Some(&schema())).await.unwrap_err().error, LlmError::Status(400));
    ask(&pool, Some(&schema())).await.unwrap();
    let sent: Vec<bool> = server.requests().iter().map(|r| r.get("response_format").is_some()).collect();
    assert_eq!(sent, [true, false, true]);
}

#[tokio::test]
async fn a_400_about_the_context_is_not_taken_for_a_refused_schema() {
    for provider in [Provider::Openai, Provider::Anthropic] {
        let server = server_of(provider).await;
        server.reply(Reply::Status(400, r#"{"error":{"message":"prompt is too long: 9 tokens"}}"#.into()));
        let pool = Pool::new(vec![backend("b", provider, server.url())]);
        assert_eq!(ask(&pool, Some(&schema())).await.unwrap_err().error, LlmError::ContextTooLarge);
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn other_failures_are_not_answered_by_leaving_the_schema_out() {
    for status in [401, 404, 500, 501] {
        let server = ModelServer::start().await;
        server.reply(Reply::Status(status, "{}".into()));
        let pool = Pool::new(vec![backend("local", Provider::Openai, server.url())]);
        ask(&pool, Some(&schema())).await.unwrap_err();
        assert_eq!(server.requests().len(), 1, "{status}");
    }
}

#[tokio::test]
async fn an_answer_that_the_limit_cut_off_says_so() {
    let server = ModelServer::start().await;
    server.reply(Reply::Truncated(r#"{"met":"#.into()));
    let pool = Pool::new(vec![backend("local", Provider::Openai, server.url())]);
    assert_eq!(ask(&pool, Some(&schema())).await.unwrap().0.finish, Finish::Length);
}
