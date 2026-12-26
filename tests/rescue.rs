#![allow(clippy::unwrap_used, clippy::expect_used)]

use kuang::store::ToolCall;
use kuang::tools::rescue::rescue;
use serde_json::{Value, json};

const KNOWN: &[&str] = &["read_file", "write_file", "worker_delegation", "task"];

fn args_of(call: &ToolCall) -> Value {
    serde_json::from_str(&call.arguments).unwrap()
}

fn wrapped(body: &str) -> Vec<ToolCall> {
    rescue(&format!("<tool_call>{body}</tool_call>"), KNOWN)
}

fn bracketed(args: &str) -> Vec<ToolCall> {
    rescue(&format!("[TOOL_CALL]{{tool => \"task\", args => {{{args}}}}}[/TOOL_CALL]"), KNOWN)
}

fn minimax(body: &str) -> Vec<ToolCall> {
    rescue(&format!("<minimax:tool_call>read_file\n{body}[/read_file]"), KNOWN)
}

fn names(calls: &[ToolCall]) -> Vec<&str> {
    calls.iter().map(|c| c.name.as_str()).collect()
}

#[test]
fn a_json_body_with_arguments_is_a_call() {
    let calls = wrapped(r#"{"name": "read_file", "arguments": {"path": "/tmp/x"}}"#);
    assert_eq!(names(&calls), ["read_file"]);
    assert_eq!(args_of(&calls[0]), json!({"path": "/tmp/x"}));
}

#[test]
fn parameters_are_accepted_in_place_of_arguments() {
    let calls = wrapped(r#"{"name": "read_file", "parameters": {"path": "/tmp/x"}}"#);
    assert_eq!(args_of(&calls[0]), json!({"path": "/tmp/x"}));
}

#[test]
fn a_nested_function_object_is_a_call() {
    let calls = wrapped(r#"{"function": {"name": "read_file", "arguments": {"path": "/tmp/x"}}}"#);
    assert_eq!(names(&calls), ["read_file"]);
    assert_eq!(args_of(&calls[0]), json!({"path": "/tmp/x"}));
}

#[test]
fn an_array_holds_several_calls() {
    let calls = wrapped(
        r#"[{"name": "read_file", "arguments": {"path": "/a"}}, {"name": "write_file", "arguments": {"path": "/b"}}]"#,
    );
    assert_eq!(names(&calls), ["read_file", "write_file"]);
}

#[test]
fn a_json_body_naming_an_unknown_tool_is_ignored() {
    assert!(wrapped(r#"{"name": "definitely_not_a_tool", "arguments": {}}"#).is_empty());
}

#[test]
fn a_json_object_without_an_arguments_field_is_ignored() {
    assert!(wrapped(r#"{"name": "read_file", "description": "a tool that reads files"}"#).is_empty());
}

#[test]
fn a_body_that_is_not_json_is_ignored() {
    assert!(wrapped("{not json at all").is_empty());
}

#[test]
fn an_empty_body_is_ignored() {
    assert!(wrapped("   ").is_empty());
}

#[test]
fn an_invoke_block_is_a_call() {
    let calls = rescue(r#"<invoke name="read_file"><parameter name="path">/tmp/x</parameter></invoke>"#, KNOWN);
    assert_eq!(names(&calls), ["read_file"]);
    assert_eq!(args_of(&calls[0]), json!({"path": "/tmp/x"}));
}

#[test]
fn every_invoke_block_is_a_call() {
    let calls = rescue(
        r#"<invoke name="read_file"><parameter name="path">/a</parameter></invoke><invoke name="write_file"><parameter name="path">/b</parameter></invoke>"#,
        KNOWN,
    );
    assert_eq!(names(&calls), ["read_file", "write_file"]);
}

#[test]
fn an_invoke_block_naming_an_unknown_tool_is_ignored() {
    assert!(rescue(r#"<invoke name="nope"><parameter name="path">/a</parameter></invoke>"#, KNOWN).is_empty());
}

#[test]
fn key_value_pairs_may_be_quoted_or_bare() {
    assert_eq!(args_of(&minimax(r#"path="/tmp/x" limit=10"#)[0]), json!({"path": "/tmp/x", "limit": "10"}));
}

#[test]
fn escaped_quotes_inside_a_value_are_unescaped() {
    assert_eq!(args_of(&minimax(r#"text="say \"hi\"""#)[0]), json!({"text": "say \"hi\""}));
}

#[test]
fn dashed_arguments_keep_quoted_text_and_turn_digits_into_numbers() {
    let calls = bracketed("--operation \"interaction_log\"\n--limit 10");
    assert_eq!(args_of(&calls[0]), json!({"operation": "interaction_log", "limit": 10}));
}

#[test]
fn dashes_in_an_argument_name_become_underscores() {
    assert_eq!(args_of(&bracketed("--sub-session-id abc123")[0]), json!({"sub_session_id": "abc123"}));
}

#[test]
fn a_bare_decimal_becomes_a_number() {
    assert_eq!(args_of(&bracketed("--threshold 0.85")[0]), json!({"threshold": 0.85}));
}

#[test]
fn a_single_quoted_argument_is_accepted() {
    assert_eq!(args_of(&bracketed("--path '/tmp/x'")[0]), json!({"path": "/tmp/x"}));
}

#[test]
fn a_dashed_list_of_names_and_values_is_read() {
    let calls = bracketed(
        "\n- objective: \"Implement GUI functionality\"\n- timeout: 600\n- sub_session_id: \"sub_aa62f3c8\"\n",
    );
    assert_eq!(
        args_of(&calls[0]),
        json!({"objective": "Implement GUI functionality", "timeout": 600, "sub_session_id": "sub_aa62f3c8"})
    );
}

#[test]
fn unquoted_values_after_a_colon_are_read() {
    assert_eq!(args_of(&bracketed("action: list\nlimit: 5")[0]), json!({"action": "list", "limit": 5}));
}

#[test]
fn arrow_notation_with_json_arguments_is_a_call() {
    let calls = rescue(r#"[TOOL_CALL]{tool => "read_file", args => {"path": "/tmp/x"}}[/TOOL_CALL]"#, KNOWN);
    assert_eq!(names(&calls), ["read_file"]);
    assert_eq!(args_of(&calls[0]), json!({"path": "/tmp/x"}));
}

#[test]
fn arrow_notation_naming_an_unknown_tool_is_ignored() {
    let content = r#"[TOOL_CALL]{tool => "not_a_tool", args => {"path": "/tmp/x"}}[/TOOL_CALL]"#;
    assert!(rescue(content, KNOWN).is_empty());
}

#[test]
fn a_call_in_a_tool_call_tag_is_rescued() {
    let calls = wrapped(r#"{"name": "read_file", "arguments": {"path": "/tmp/x"}}"#);
    assert_eq!(names(&calls), ["read_file"]);
}

#[test]
fn a_call_in_a_fenced_json_block_is_rescued() {
    let content = "```json\n{\"name\": \"read_file\", \"arguments\": {\"path\": \"/tmp/x\"}}\n```";
    assert_eq!(names(&rescue(content, KNOWN)), ["read_file"]);
}

#[test]
fn an_invoke_block_after_prose_is_rescued() {
    let content = "Here you go:\n<invoke name=\"read_file\"><parameter name=\"path\">/tmp/x</parameter></invoke>";
    assert_eq!(names(&rescue(content, KNOWN)), ["read_file"]);
}

#[test]
fn identical_calls_are_rescued_once() {
    let one = r#"<tool_call>{"name": "read_file", "arguments": {"path": "/tmp/x"}}</tool_call>"#;
    assert_eq!(rescue(&one.repeat(2), KNOWN).len(), 1);
}

#[test]
fn prose_never_becomes_a_call() {
    assert!(rescue("I read the file and it contained the database configuration.", KNOWN).is_empty());
}

#[test]
fn markup_without_a_known_tool_is_ignored() {
    assert!(wrapped(r#"{"name": "not_a_real_tool", "arguments": {}}"#).is_empty());
}

#[test]
fn empty_content_has_no_calls() {
    assert!(rescue("", KNOWN).is_empty());
}

#[test]
fn nothing_is_rescued_when_no_tools_are_available() {
    let content = r#"<tool_call>{"name": "read_file", "arguments": {"path": "/tmp/x"}}</tool_call>"#;
    assert!(rescue(content, &[]).is_empty());
}

#[test]
fn every_rescued_call_has_its_own_id() {
    let content = concat!(
        r#"<tool_call>{"name": "read_file", "arguments": {"path": "/a"}}</tool_call>"#,
        r#"<tool_call>{"name": "read_file", "arguments": {"path": "/b"}}</tool_call>"#,
    );
    let calls = rescue(content, KNOWN);
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0].id, calls[1].id);
    for call in calls {
        let hex = call.id.strip_prefix("rescue_").unwrap();
        assert!(hex.len() == 12 && hex.chars().all(|c| c.is_ascii_hexdigit()), "{hex}");
    }
}

#[test]
fn a_tag_named_after_a_tool_is_a_call_whatever_its_case() {
    let calls = rescue("<TASK>action: list</TASK> and [read_file]{\"path\": \"ä\"}[/read_file]", KNOWN);
    assert_eq!(names(&calls), ["task", "read_file"]);
    assert_eq!(args_of(&calls[0]), json!({"action": "list"}));
    assert_eq!(args_of(&calls[1]), json!({"path": "ä"}));
}

#[test]
fn a_minimax_block_ends_at_the_tag_of_its_own_tool() {
    let calls = rescue("<minimax:tool_call>task\nnote=\"[/read_file]\" [/TASK]", KNOWN);
    assert_eq!(names(&calls), ["task"]);
}

#[test]
fn long_broken_markup_is_read_quickly() {
    let pieces = [
        "<tool_call>{",
        "<minimax:tool_call>task x ",
        "<task>",
        "[TOOL_CALL]{tool => task, args => {",
        "<invoke name=\"task\"><parameter name=\"a\">",
        "```json\n",
        "ä <invoke name=\"",
    ];
    let mut content: String = pieces.iter().map(|p| p.repeat(20_000)).collect();
    content.push_str("<minimax:tool_call>task ");
    content.push_str(&"a=\"\\\" ".repeat(10_000));
    content.push_str("[/task]");
    let started = std::time::Instant::now();
    rescue(&content, KNOWN);
    assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
}
