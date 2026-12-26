#![allow(clippy::unwrap_used)]

use kuang::engine::context::{estimate, fit};
use kuang::engine::prompt::Prompts;
use kuang::store::{Message, Role, ToolCall};
use kuang::tools::path::marked;
use time::OffsetDateTime;

const LEFT_OUT: &str = "[tool output left out to save space]";

fn message(role: Role, content: impl Into<String>) -> Message {
    Message {
        id: 0,
        thread_id: 1,
        run_id: 1,
        role,
        content: content.into(),
        tool_calls: Vec::new(),
        call_id: None,
        hidden: false,
        outside: false,
        created_at: OffsetDateTime::UNIX_EPOCH,
    }
}

fn call(arguments: &str) -> Message {
    let mut message = message(Role::Assistant, "");
    message.tool_calls = vec![ToolCall { id: "a".into(), name: "write_file".into(), arguments: arguments.into() }];
    message
}

#[test]
fn messages_that_fit_are_left_alone() {
    let messages = vec![message(Role::User, "hello"), message(Role::Assistant, "hi")];
    let fitted = fit(messages, 1000);
    assert_eq!((fitted[0].content.as_str(), fitted[1].content.as_str()), ("hello", "hi"));
}

#[test]
fn the_newest_user_message_is_shortened_last() {
    let question = "q".repeat(600);
    let messages = vec![
        message(Role::User, "u".repeat(3000)),
        message(Role::Assistant, "a".repeat(3000)),
        message(Role::User, question.clone()),
    ];
    let fitted = fit(messages.clone(), 500);
    assert_eq!(fitted[2].content, question);
    assert!(fitted[0].content.len() < 3000 && fitted[1].content.len() < 3000);

    let fitted = fit(messages, 210);
    assert!(fitted[0].content.len() < 250 && fitted[1].content.len() < 250);
    assert!(fitted[2].content.len() < question.len());
    assert!(fitted[2].content.starts_with('q') && fitted[2].content.ends_with('q'));
}

#[test]
fn a_result_the_model_has_not_seen_is_shortened_not_left_out() {
    let mut result = message(Role::Tool, format!("<outside source=\"read_file\">{}</outside>", "x".repeat(30_000)));
    result.call_id = Some("a".into());
    let messages = vec![message(Role::User, "read it"), call("{}"), result];
    let fitted = fit(messages, 2000);
    let content = &fitted[2].content;
    assert_ne!(content, LEFT_OUT);
    assert!(content.starts_with("<outside source=\"read_file\">x") && content.ends_with("x</outside>"), "{content}");
    assert!(estimate(content) <= 1000);
}

#[test]
fn shortened_outside_content_stays_marked() {
    let text = format!("{}{}", "🙂".repeat(2000), "a".repeat(20_000));
    let mut result = message(Role::Tool, marked("execute_shell", &text));
    result.call_id = Some("a".into());
    let fitted = fit(vec![call("{}"), result], 0);
    let content = &fitted[1].content;
    assert!(content.starts_with("<outside source=\"execute_shell\">🙂"), "{content}");
    assert!(content.ends_with("a</outside>") && estimate(content) <= 64, "{content}");
}

#[test]
fn an_absurdly_small_budget_still_gives_every_message() {
    let many_keys: serde_json::Map<String, serde_json::Value> = (0..500).map(|i| (format!("k{i}"), i.into())).collect();
    let messages = vec![
        message(Role::User, "日本語のとても長い文章です。🙂".repeat(500)),
        call(&serde_json::Value::Object(many_keys).to_string()),
        call(&format!("not json {}", "é".repeat(4000))),
        message(Role::Assistant, "é🙂".repeat(2000)),
        message(Role::User, "🙂".repeat(2000)),
    ];
    for budget in [0, 1, 100] {
        let fitted = fit(messages.clone(), budget);
        assert_eq!(fitted.len(), messages.len());
        for m in &fitted {
            assert!(estimate(&m.content) <= 64, "{}", m.content);
            for c in &m.tool_calls {
                assert!(estimate(&c.arguments) <= 64);
                assert!(serde_json::from_str::<serde_json::Value>(&c.arguments).unwrap().is_object());
            }
        }
    }
}

#[test]
fn every_language_has_a_greeting_and_others_get_english() {
    let data = tempfile::tempdir().unwrap();
    let prompts = Prompts::load(data.path()).unwrap();
    let mut seen = std::collections::BTreeSet::new();
    for language in ["de", "en", "es", "fr", "it", "ja", "zh"] {
        let seed = prompts.seed(language);
        assert!(seed.starts_with("[SYSTEM EVENT] ") && seed.contains("Kuang"), "{seed}");
        assert!(seen.insert(seed.to_owned()), "{language} repeats another");
    }
    assert_eq!(prompts.seed("nl"), prompts.seed("en"));
    assert!(prompts.compaction("USER: hello").ends_with("USER: hello"));
}

#[test]
fn an_unusable_prompt_file_is_an_error_that_names_it() {
    for (name, bytes) in [
        ("base.txt", b"".as_slice()),
        ("compaction.txt", b" \n"),
        ("seed/ja.txt", b"\xff\xfe"),
        ("compaction.txt", b"No place for it."),
        ("base.txt", b"<!-- section: core requires: always -->\n"),
    ] {
        let data = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(data.path().join("prompts/seed")).unwrap();
        std::fs::write(data.path().join("prompts").join(name), bytes).unwrap();
        let error = Prompts::load(data.path()).err().unwrap().to_string();
        assert!(error.contains(name), "{error}");
    }
}
