//! Finds the JSON object in the answer of a model that may have written more than that.

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

/// The first JSON object in a text, without regard to fences and text around it. One in what a model thought does not
/// count. If the first is broken or cut off there is none: what follows may be part of it, such as a quotation.
pub fn object_in(text: &str) -> Option<Value> {
    let mut rest = text;
    loop {
        let start = start_of_object(rest);
        if let Some(thought) = thought_mark(&rest[..start.unwrap_or(rest.len())], true) {
            let thought = &rest[thought.end..];
            // Nothing follows a thought that does not end.
            rest = &thought[thought_mark(thought, false)?.end..];
            continue;
        }
        let from = &rest[start?..];
        let mut objects = serde_json::Deserializer::from_str(from).into_iter::<Map<String, Value>>();
        let object = objects.next()?.ok()?;
        let after = &from[objects.byte_offset()..];
        match thought_mark(after, false) {
            // Some servers swallow the mark that opens a thought and leave the one that ends it.
            Some(ending) if thought_mark(&after[..ending.start], true).is_none() => rest = &after[ending.end..],
            _ => return Some(Value::Object(object)),
        }
    }
}

/// Where the first mark is that opens a thought, or that ends one.
fn thought_mark(text: &str, opens: bool) -> Option<Range<usize>> {
    #[expect(clippy::expect_used, reason = "the pattern is a constant that the tests use")]
    static MARK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)[<\[](/?)think(?:ing)?[>\]]").expect("the pattern is valid"));
    let mark = MARK.captures_iter(text).find(|mark| mark[1].is_empty() == opens)?.get(0)?;
    Some(mark.range())
}

/// Where the first brace is that begins an object, whether it is a right one or not. Other braces are part of the text.
fn start_of_object(text: &str) -> Option<usize> {
    #[expect(clippy::expect_used, reason = "the pattern is a constant that the tests use")]
    static START: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"\{\s*(?:["'“”‘’`\\}]|[\w$-]+\s*:)"#).expect("the pattern is valid"));
    START.find(text).map(|start| start.start())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn fences_and_text_around_the_object_are_ignored() {
        for text in [
            r#"{"a":1}"#,
            " \n{\"a\": 1}\n",
            "```json\n{\"a\": 1}\n```",
            "```\n{\"a\": 1}\n```\nThat is all.",
            "Here is my answer: {\"a\": 1}. I hope it helps {you}.",
            "In {braces}, { or not: {\"a\": 1}",
            "{{\"a\": 1}}",
            "{\"a\": 1} {\"a\": 2}",
            "[{\"a\": 1}, {\"a\": 2}]",
            "Grüße {ä} {\"a\": 1}",
        ] {
            assert_eq!(object_in(text), Some(json!({"a": 1})), "{text}");
        }
        assert_eq!(object_in("x {\"a\": {\"b\": \"} {\"}} y"), Some(json!({"a": {"b": "} {"}})));
    }

    #[test]
    fn an_object_in_a_thought_does_not_count() {
        for text in [
            "<think>Maybe {\"a\": 2}?</think>{\"a\": 1}",
            "Maybe {\"a\": 2}? Or {\"a\": 3}?\n</think>\n\n{\"a\": 1}",
            "[THINK]Maybe {\"a\": 2}?[/THINK]{\"a\": 1}",
            "Maybe {\"a\": 2}?[/THINK]{\"a\": 1}",
            "<Thinking>{\"a\": 2</Thinking>```json\n{\"a\": 1}```",
            "<think>x</think><think>{\"a\": 2}</think>{\"a\": 1}",
            "<think>I must write </think> and {\"a\": 2}</think>{\"a\": 1}",
            "{\"a\": 1}<think>Was {\"a\": 2} better?</think>",
        ] {
            assert_eq!(object_in(text), Some(json!({"a": 1})), "{text}");
        }
        for text in
            ["<think>{\"a\": 2}", "<think>{\"a\": 2}</think>I cannot say.", "{\"a\": 2}</think>", "{\"a\": 2</think>"]
        {
            assert_eq!(object_in(text), None, "{text}");
        }
        let quoted = r#"{"quote": "a </think> b <think>"}"#;
        assert_eq!(object_in(quoted), Some(json!({"quote": "a </think> b <think>"})));
    }

    #[test]
    fn a_broken_or_cut_off_object_gives_nothing_from_its_inside() {
        for text in [
            "",
            "no",
            "[1, 2]",
            "{",
            "{\"a\": {\"b\": 1}",
            "{\"a\": {\"b\": 1}, \"c\": \"d}",
            "{\"a\": {\"b\": 1},}",
            "First {\"b\": } and then {\"a\": 1}",
            r#"{"quote": "say "hi"} {"answer":"yes"}", "answer":"no"}"#,
            r#"{'quote': '{"answer":"yes"}', 'answer': 'no'}"#,
            r#"{quote: "{"answer":"yes"}", answer: "no"}"#,
            r#"{\"quote\": \"{"answer":"yes"}\"}"#,
            r#"{{"quote": "say "hi"} {"answer":"yes"}"}}"#,
            r#"{"quote": "say "hi" </think>{"answer":"yes"}", "answer":"no"}"#,
            r#"{"quote": "say "hi" <think></think>{"answer":"yes"}", "answer":"no"}"#,
            "{\"quote\": \"it says {\"answer\": \"yes\"} here\", \"answer\": \"no\"}",
        ] {
            assert_eq!(object_in(text), None, "{text}");
        }
    }

    #[test]
    fn a_long_text_of_braces_is_read_quickly() {
        let started = std::time::Instant::now();
        assert_eq!(object_in(&"{".repeat(200_000)), None);
        assert_eq!(object_in(&"{\"a\":}".repeat(50_000)), None);
        assert_eq!(object_in(&"{\"a\":1}</think>".repeat(20_000)), None);
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }
}
