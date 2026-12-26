#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use axum::Router;
use axum::routing::get;
use kuang::store::{Role, RunStatus, Verdict};
use serde_json::json;
use support::engine::{engine, engine_with, failed};
use support::llm::nowhere;
use support::model_server::Reply;
use support::tools::Site;

fn calls(calls: &[(&str, serde_json::Value)]) -> Reply {
    Reply::Calls(None, calls.iter().map(|(name, args)| ((*name).to_owned(), args.to_string())).collect())
}

#[tokio::test]
async fn a_question_gets_an_answer() {
    let f = engine().await;
    f.server.reply(Reply::Text("Two things.".into()));

    let run = f.ask("what is due today?").await;

    assert_eq!(f.steps(&run).await, ["model done"]);
    assert_eq!((run.status, run.verdict, run.error.clone()), (RunStatus::Done, Verdict::Unknown, None));
    assert_eq!((run.rounds, run.tokens), (1, 18));
    let reply = f.last(&run).await;
    assert_eq!((reply.role, reply.content.as_str(), reply.outside), (Role::Assistant, "Two things.", false));
    let request = &f.server.requests()[0];
    assert_eq!(request["messages"][0]["role"], "system");
    assert_eq!(request["messages"][1], json!({"role": "user", "content": "what is due today?"}));
    assert!(request["tools"].as_array().unwrap().iter().any(|tool| tool["function"]["name"] == "read_file"));
}

#[tokio::test]
async fn a_tool_result_goes_back_to_the_model() {
    let f = engine().await;
    f.server.reply(calls(&[("write_file", json!({"path": "a.txt", "content": "hello"}))]));
    f.server.reply(Reply::Text("Written.".into()));

    let run = f.ask("write hello to a.txt").await;

    assert_eq!(run.status, RunStatus::Done);
    assert_eq!(f.steps(&run).await, ["model done", "tool done", "model done"]);
    assert_eq!(std::fs::read_to_string(f.place.workspace.join("a.txt")).unwrap(), "hello");
    let result = f.messages(&run).await.into_iter().find(|m| m.role == Role::Tool).unwrap();
    let sent = &f.server.requests()[1]["messages"][3];
    assert_eq!((&sent["role"], &sent["content"]), (&json!("tool"), &json!(result.content)));
}

#[tokio::test]
async fn two_calls_in_one_answer_run_one_after_the_other() {
    let f = engine().await;
    f.server.reply(calls(&[
        ("write_file", json!({"path": "a.txt", "content": "hello"})),
        ("read_file", json!({"path": "a.txt"})),
    ]));
    f.server.reply(Reply::Text("Done.".into()));

    let run = f.ask("go").await;

    assert_eq!(f.steps(&run).await, ["model done", "tool done", "tool done", "model done"]);
    let messages = f.messages(&run).await;
    let results: Vec<_> = messages.iter().filter_map(|m| m.call_id.as_deref()).collect();
    assert_eq!(results, ["call_0", "call_1"]);
    assert!(messages[3].content.contains("hello"), "{}", messages[3].content);
}

#[tokio::test]
async fn a_call_written_as_text_is_run() {
    let f = engine().await;
    let call = json!({"name": "write_file", "arguments": {"path": "a.txt", "content": "hello"}});
    f.server.reply(Reply::Text(format!("<tool_call>{call}</tool_call>")));
    f.server.reply(Reply::Text("Written.".into()));

    let run = f.ask("write hello to a.txt").await;

    assert_eq!(f.steps(&run).await, ["model done", "tool done", "model done"]);
    assert_eq!(std::fs::read_to_string(f.place.workspace.join("a.txt")).unwrap(), "hello");
    let messages = f.messages(&run).await;
    assert_eq!((messages[1].content.as_str(), messages[1].tool_calls.len()), ("", 1));
}

#[tokio::test]
async fn endless_truncation_stops_at_the_round_limit() {
    let f = engine().await;
    for _ in 0..40 {
        f.server.reply(Reply::Truncated("and so on".into()));
    }

    let run = f.ask("tell me everything").await;

    assert_eq!(failed(&run), "Stopped after 30 rounds. Send \"continue\" to go on.");
    assert_eq!(f.server.requests().len(), 30);
}

#[tokio::test]
async fn a_run_out_of_tokens_stops() {
    let mut f = engine_with(|s| s.limits.tokens = 10).await;
    f.server.reply(calls(&[("write_file", json!({"path": "a.txt", "content": "hello"}))]));

    let run = f.ask("go").await;

    assert_eq!(failed(&run), "Stopped after 10 tokens. Send \"continue\" to go on.");
    assert_eq!(f.server.requests().len(), 1);
    assert!(!f.place.workspace.join("a.txt").exists());
    // The next message must find a history that the server accepts.
    f.restart(|s| s.limits.tokens = 1000);
    f.server.reply(Reply::Text("Fine.".into()));
    assert_eq!(f.ask("continue").await.status, RunStatus::Done);
}

#[tokio::test]
async fn an_unreachable_model_ends_the_run_with_one_sentence() {
    let mut f = engine().await;
    let (up, down) = (f.server.url(), nowhere());
    let host = format!("127.0.0.1:{}", down.port().unwrap());
    f.restart(|s| s.backends[0].base_url = Some(down));

    let run = f.ask("hello").await;

    assert_eq!(failed(&run), format!("The model server at {host} cannot be reached. Check that it is running."));
    assert_eq!(f.steps(&run).await, ["model failed"]);

    f.restart(|s| s.backends[0].base_url = Some(up));
    f.server.reply(Reply::Text("Here again.".into()));
    let run = f.ask("and now?").await;
    assert_eq!(run.status, RunStatus::Done);
    assert_eq!(f.last(&run).await.content, "Here again.");
}

#[tokio::test]
async fn a_refused_key_names_the_backend() {
    let f = engine().await;
    f.server.reply(Reply::Status(401, "{}".into()));

    let run = f.ask("hello").await;

    assert_eq!(failed(&run), "The model server refused the key for backend local. Check api_key.");
}

#[tokio::test]
async fn a_reply_after_outside_content_is_marked() {
    let f = engine().await;
    let site = Site::start(Router::new().route("/", get(|| async { "a page" }))).await;
    f.server.reply(calls(&[("fetch_url", json!({"url": site.url("/")}))]));
    f.server.reply(Reply::Text("It is a page.".into()));
    f.server.reply(Reply::Text("Still about that page.".into()));

    let run = f.ask("what is there?").await;

    assert!(run.outside);
    let marks: Vec<_> = f.messages(&run).await.iter().map(|m| (m.role, m.outside)).collect();
    assert_eq!(marks, [(Role::User, false), (Role::Assistant, false), (Role::Tool, true), (Role::Assistant, true)]);
    let next = f.ask("and?").await;
    assert!(f.last(&next).await.outside);
}
