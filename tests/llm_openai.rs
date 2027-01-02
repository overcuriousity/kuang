#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use kuang::config::{BackendConfig, Provider};
use kuang::llm::{Backend, Completion, Finish, LlmError, OpenAi, Request, Timeouts};
use kuang::store::{Message, Role};
use serde_json::json;
use support::llm::{message, picture, seeing};
use support::model_server::{ModelServer, Reply};
use time::OffsetDateTime;

const IDLE: Duration = Duration::from_millis(200);

async fn ask(server: &ModelServer) -> (Result<Completion, LlmError>, Vec<String>) {
    let timeouts = Timeouts { connect: Duration::from_secs(5), idle: IDLE, total: Duration::from_secs(5) };
    let backend = Backend::OpenAi(
        OpenAi::with_timeouts(
            &BackendConfig {
                name: "local".into(),
                provider: Provider::Openai,
                base_url: Some(server.url()),
                api_key: None,
                model: "m".into(),
                context_size: 32768,
                max_tokens: 4096,
                reasoning: false,
                images: false,
                allowance: None,
            },
            timeouts,
        )
        .unwrap(),
    );
    let messages = [Message {
        id: 1,
        thread_id: 1,
        run_id: 1,
        role: Role::User,
        content: "Hello".into(),
        tool_calls: Vec::new(),
        call_id: None,
        hidden: false,
        outside: false,
        correction: false,
        images: Vec::new(),
        created_at: OffsetDateTime::UNIX_EPOCH,
    }];
    let request = Request { system: "Be brief.", messages: &messages, tools: &[], max_tokens: 100, schema: None };
    let mut deltas = Vec::new();
    let result = backend.complete(&request, &mut |d: &str| deltas.push(d.to_owned())).await;
    (result, deltas)
}

#[tokio::test]
async fn text_arrives_in_pieces_and_as_a_whole() {
    let server = ModelServer::start().await;
    let text = "Grüße aus Zürich: 10 € für 日本語.";
    server.reply(Reply::Text(text.into()));
    let (result, deltas) = ask(&server).await;
    let completion = result.unwrap();
    assert!(deltas.len() > 1);
    assert_eq!(deltas.concat(), completion.content);
    assert_eq!(completion.content, text);
    assert_eq!(completion.finish, Finish::Stop);
    assert_eq!((completion.usage.input, completion.usage.output), (11, 7));
    let sent = &server.requests()[0];
    assert_eq!(sent["stream"], true);
    assert_eq!(sent["stream_options"]["include_usage"], true);
    assert_eq!(sent["max_tokens"], 100);
    assert_eq!(sent["messages"][0]["role"], "system");
    assert_eq!(sent["messages"][1]["content"], "Hello");
}

#[tokio::test]
async fn a_tool_call_split_over_chunks_is_put_together() {
    let server = ModelServer::start().await;
    server.reply(Reply::Calls(None, vec![("read_file".into(), r#"{"path":"a.txt"}"#.into())]));
    let completion = ask(&server).await.0.unwrap();
    assert_eq!(completion.finish, Finish::ToolCalls);
    assert_eq!(completion.calls.len(), 1);
    assert_eq!(completion.calls[0].id, "call_0");
    assert_eq!(completion.calls[0].name, "read_file");
    assert_eq!(completion.calls[0].arguments, r#"{"path":"a.txt"}"#);
}

#[tokio::test]
async fn a_server_that_ignores_streaming_still_works() {
    let server = ModelServer::start().await;
    let body = r#"{"choices":[{"message":{"role":"assistant","content":"Hi.","reasoning_content":"A greeting."},
        "finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#;
    server.reply(Reply::Status(200, body.into()));
    let (result, deltas) = ask(&server).await;
    let completion = result.unwrap();
    assert_eq!(completion.content, "Hi.");
    assert_eq!(completion.reasoning.as_deref(), Some("A greeting."));
    assert_eq!(deltas, ["Hi."]);
    assert_eq!((completion.usage.input, completion.usage.output), (3, 2));
}

#[tokio::test]
async fn a_missing_usage_block_is_estimated() {
    let server = ModelServer::start().await;
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"Hello there\"},\"finish_reason\":\"stop\"}]}\n\n";
    server.reply(Reply::Status(200, body.into()));
    let completion = ask(&server).await.0.unwrap();
    assert!(completion.usage.input > 0);
    assert!(completion.usage.output > 0);
}

#[tokio::test]
async fn a_full_context_is_told_apart_from_other_bad_requests() {
    let server = ModelServer::start().await;
    let full = r#"{"error":{"message":"The request exceeds the available context size."}}"#;
    server.reply(Reply::Status(400, full.into()));
    server.reply(Reply::Status(413, "{}".into()));
    server.reply(Reply::Status(400, r#"{"error":{"message":"Unknown model."}}"#.into()));
    assert!(matches!(ask(&server).await.0, Err(LlmError::ContextTooLarge)));
    assert!(matches!(ask(&server).await.0, Err(LlmError::ContextTooLarge)));
    assert!(matches!(ask(&server).await.0, Err(LlmError::Status(400))));
}

#[tokio::test]
async fn a_stream_that_breaks_off_is_an_error_not_a_short_answer() {
    let server = ModelServer::start().await;
    let broke_off = LlmError::BadResponse(
        "The model server's answer could not be read (the connection broke off). Try again.".into(),
    );
    server.reply(Reply::Cut(40));
    server.reply(Reply::Cut(200));
    assert_eq!(ask(&server).await.0, Err(broke_off.clone()));
    assert_eq!(ask(&server).await.0, Err(broke_off));
}

#[tokio::test]
async fn a_connection_lost_after_the_finish_reason_still_gives_the_answer() {
    let server = ModelServer::start().await;
    server.reply(Reply::Cut(usize::MAX));
    let completion = ask(&server).await.0.unwrap();
    assert_eq!(completion.content, "This answer is cut off before it ends.");
    assert_eq!(completion.finish, Finish::Stop);
}

#[tokio::test]
async fn a_slow_start_may_take_longer_than_the_idle_limit() {
    let server = ModelServer::start().await;
    server.reply(Reply::Slow(IDLE * 3));
    assert_eq!(ask(&server).await.0.unwrap().content, "ok");
}

#[tokio::test]
async fn silence_before_the_first_content_is_not_timed() {
    let server = ModelServer::start().await;
    server.reply(Reply::Hold(IDLE * 3));
    assert_eq!(ask(&server).await.0.unwrap().content, "ok");
}

#[tokio::test]
async fn silence_after_the_answer_started_times_out() {
    let server = ModelServer::start().await;
    server.reply(Reply::Stall(IDLE * 3));
    assert_eq!(ask(&server).await.0, Err(LlmError::TimedOut));
}

#[tokio::test]
async fn an_image_is_a_part_of_the_message_of_the_user() {
    let server = ModelServer::start().await;
    server.reply(Reply::Text("ok".into()));
    let mut first = message(Role::User, "What is this?");
    first.images.push(picture("photo.png"));
    let messages = [first, message(Role::User, "Be quick.")];
    let request = Request { system: "", messages: &messages, tools: &[], max_tokens: 100, schema: None };
    let named = seeing("local", Provider::Openai, server.url());
    named.backend.complete(&request, &mut |_: &str| {}).await.unwrap();
    assert_eq!(
        server.requests()[0]["messages"],
        json!([{"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,YWJj"}},
            {"type": "text", "text": "What is this?\n\n[image photo.png, saved as inbox/photo.png]"},
            {"type": "text", "text": "Be quick."},
        ]}])
    );
}
