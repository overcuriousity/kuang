//! Finds the JSON object in the answer of a model that may have written more than that.

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

/// The first complete JSON object in a text, without regard to fences and text around it. One in what a model thought
/// does not count, and neither does one inside an object that is broken or cut off.
pub fn object_in(text: &str) -> Option<Value> {
    let mut rest = text;
    loop {
        let found = first_object(rest);
        let (start, end) = found.as_ref().map_or((rest.len(), 0), |(_, start, end)| (*start, *end));
        if let Some(thought) = thought_mark(&rest[..start], true) {
            let thought = &rest[thought.end..];
            // Nothing follows a thought that does not end.
            rest = &thought[thought_mark(thought, false)?.end..];
        } else if let Some(ending) = thought_mark(&rest[end..], false)
            && thought_mark(&rest[end..][..ending.start], true).is_none()
        {
            // Some servers swallow the mark that opens a thought and leave the one that ends it.
            rest = &rest[end..][ending.end..];
        } else {
            return found.map(|(object, ..)| object);
        }
    }
}

/// Where the first mark is that opens a thought, or that ends one.
fn thought_mark(text: &str, opens: bool) -> Option<Range<usize>> {
    #[expect(clippy::expect_used, reason = "the pattern is a constant that the tests use")]
    static MARK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<(/?)think(?:ing)?>").expect("the pattern is valid"));
    let mark = MARK.captures_iter(text).find(|mark| mark[1].is_empty() == opens)?.get(0)?;
    Some(mark.range())
}

/// With where it starts and ends.
fn first_object(text: &str) -> Option<(Value, usize, usize)> {
    let mut from = 0;
    loop {
        let start = from + text[from..].find('{')?;
        let mut objects = serde_json::Deserializer::from_str(&text[start..]).into_iter::<Map<String, Value>>();
        match objects.next()? {
            Ok(object) => return Some((Value::Object(object), start, start + objects.byte_offset())),
            Err(error) if error.is_eof() => return None,
            // What is inside may be a quotation, so a broken object is skipped as a whole.
            Err(_) if text[start + 1..].trim_start().starts_with('"') => from = start + braces_end(&text[start..])?,
            Err(_) => from = start + 1,
        }
    }
}

/// Where the brace that a text starts with is closed.
fn braces_end(text: &str) -> Option<usize> {
    let mut open = 0_usize;
    for (position, byte) in text.bytes().enumerate() {
        match byte {
            b'{' => open += 1,
            b'}' if open == 1 => return Some(position + 1),
            b'}' => open -= 1,
            _ => {}
        }
    }
    None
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
            "First {\"b\": } and then {\"a\": 1}",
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
            "Maybe {\"a\": or so</think>{\"a\": 1}",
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
