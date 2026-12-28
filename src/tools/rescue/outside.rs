//! Whether a call that was read from a reply is one that a text from outside had in it.

use std::sync::LazyLock;

use regex::Regex;

use super::{Rescued, pattern};

patterns! {
    FUNCTION_OR_INVOKE = r#"(?i)^<\s*(?:(function)\s*=|invoke\s)[^<>]*>\s*(?:<\s*parameter[^<>]*>)?"#;
    TAG = r#"(?i)^[<\[]\s*(?:\w+:)?\s*(?:tool_call\s*>\s*)?\w+[>\]\s]\s*(?:\{\s*"?\w+"?\s*:\s*"?|-?\s*\w+\s*[:=]\s*"?)?"#;
    OBJECT = r#"(?i)^(?:<[^<>]*>|```\w*|\[\w+\])\s*\[?\s*\{\s*"name"\s*:\s*"\w+"\s*,\s*"(?:arguments|parameters)"\s*:\s*\{\s*"\w+"\s*:\s*"?"#;
    END_OF_FUNCTION = r"(?i)<\s*/\s*function\s*>";
    END_OF_INVOKE = r"(?i)<\s*/\s*invoke\s*>";
    ANY_END = r"<\s*/\s*[\w:]+\s*>|\[/\w+\]";
    OPENING_WRAPPERS = r"(?i)(?:\s|<\s*(?:\w+:)?\s*(?:tool|function)_calls?\s*>|\[TOOL_CALL\]|```\w*)+$";
    END_OF_VALUE = r#"<\s*/|\[/|"\s*\}"#;
}

/// Of what stands before a call. A page has at least as much there if it ends the call around it, to begin one of its
/// own.
const BEFORE: usize = 6;
/// Of the first value of a call that has no end on the page.
const OF_VALUE: usize = 16;
/// Enough for an opening tag and the name of a tool.
const OPENING: usize = 200;

/// Text from outside, prepared once to be searched for the sources of many calls.
pub struct Outside(String);

impl Outside {
    pub fn new(text: &str) -> Self {
        Self(without_space(text))
    }

    /// Whether `source` stands in this text, however either one is wrapped or indented.
    pub fn quotes(&self, source: &str) -> bool {
        let source = without_space(source);
        !source.is_empty() && self.0.contains(&source)
    }
}

fn without_space(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// [`Outside::quotes`] for a single call.
pub fn quoted_from(source: &str, outside: &str) -> bool {
    Outside::new(outside).quotes(source)
}

impl Rescued {
    /// Whether the call was not made by the model but copied from this text, even if the text has only its beginning.
    pub fn is_from(&self, outside: &Outside) -> bool {
        outside.quotes(&self.source)
            || outside.quotes(&self.shortest)
            || self.begins.iter().any(|begin| outside.quotes(begin))
    }
}

/// The block up to the first tag that could end it.
pub(super) fn shortest(source: &str) -> &str {
    let end = match FUNCTION_OR_INVOKE.captures(source) {
        Some(opening) if opening.get(1).is_some() => &END_OF_FUNCTION,
        Some(_) => &END_OF_INVOKE,
        None => &ANY_END,
    };
    end.find(source).map_or(source, |end| &source[..end.end()])
}

/// What a page has in it if it has the beginning of this block: the opening with what stands before it, and the opening
/// with the beginning of its first value.
pub(super) fn begins(content: &str, source: &str, tool: &str) -> Vec<String> {
    let mut begins = Vec::new();
    let named =
        source.as_bytes().windows(tool.len().max(1)).position(|part| part.eq_ignore_ascii_case(tool.as_bytes()));
    let named = named.map_or(0, |at| at + tool.len());
    let opening: String = source[..named].chars().take(OPENING).collect();
    let before = &content[..super::start_in(content, source)];
    // The pattern is searched for from every place, so in no more than wrappers take.
    let near = before.char_indices().rev().nth(OPENING).map_or(0, |(at, _)| at);
    let wrappers = OPENING_WRAPPERS.find(&before[near..]).map_or(before.len(), |found| near + found.start());
    let visible = before[..wrappers].char_indices().rev().filter(|(_, c)| !c.is_whitespace());
    if let Some((at, _)) = visible.take(BEFORE).nth(BEFORE - 1) {
        begins.push(format!("{}{opening}", &before[at..]));
    }
    if let Some(opening) = [&FUNCTION_OR_INVOKE, &OBJECT, &TAG].iter().find_map(|form| form.find(source)) {
        let rest = &source[opening.end()..];
        let value = &rest[..END_OF_VALUE.find(rest).map_or(rest.len(), |end| end.start())];
        // What looks like the end of the value can be a part of it, so what follows counts as well.
        for text in [value, rest] {
            let start: String = text.chars().filter(|c| !c.is_whitespace()).take(OF_VALUE).collect();
            if !start.is_empty() {
                begins.push(format!("{}{start}", opening.as_str()));
            }
        }
    }
    begins
}
