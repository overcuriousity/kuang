//! Tool calls that a model wrote into its text instead of using the tool call field.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use regex::{Captures, Regex};
use serde::de::IgnoredAny;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::store::ToolCall;
use crate::tools::defs::WORKER_DELEGATION;

/// In a text, a tag of this name is more likely to be about something else unless an object of arguments is in it.
const PLAIN_WORDS: [&str; 2] = ["task", WORKER_DELEGATION];

#[expect(clippy::expect_used, reason = "the patterns are constants, and every test of this module compiles them")]
fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("the pattern is valid")
}

macro_rules! patterns {
    ($($name:ident = $source:expr;)*) => {
        $(static $name: LazyLock<Regex> = LazyLock::new(|| pattern($source));)*
    };
}

patterns! {
    WRAPPER = r"(?is)<\s*(?:\w+:)?\s*(?:tool_call|function_call)\s*>(.*?)(?:<\s*/\s*(?:\w+:)?\s*(?:tool_call|function_call)\s*>|\[/\w+\])";
    WRAPPER_TAG = r"(?i)<\s*/?\s*(?:\w+:)?\s*(?:tool|function)_calls?\s*>|\[/?TOOL_CALL\]";
    EMPTY_WRAPPER = r"(?i)<\s*(?:\w+:)?\s*(?:tool|function)_calls?\s*>\s*<\s*/\s*(?:\w+:)?\s*(?:tool|function)_calls?\s*>";
    FENCE = r"(?is)```(?:tool_call|json|tool)\s*\n(.*?)```";
    MINIMAX_START = r"(?i)<\s*\w+:\s*tool_call\s*>\s*(\w+)\s+";
    BRACKET_END = r"\[/(\w+)\]";
    BRACKET = r"(?is)\[TOOL_CALL\](.*?)\[/TOOL_CALL\]";
    INVOKE_MARK = r#"(?is)<\s*invoke\s+name\s*=\s*['"]([^'"]+)['"]\s*>|<\s*parameter\s+name\s*=\s*['"]([^'"]+)['"]\s*>|(</\s*parameter\s*>)|(</\s*invoke\s*>)"#;
    BRACKET_START = r"(?i)\[TOOL_CALL\]";
    TAG_START = r"(?i)<\s*(?:\w+:)?\s*(\w+)\s*>|\[(\w+)\]";
    TAG_END = r"(?:(\w+)\s*>|(\w+)\])$";
    PARAMETER = r#"(?is)<\s*parameter\s+name\s*=\s*['"]([^'"]+)['"]\s*>(.*?)</\s*parameter\s*>"#;
    KEY_VALUE = r#"(\w+)\s*=\s*(?:"((?:[^"\\]|\\.)*)"|(\S+))"#;
    CLI_ARGUMENT = r#"--(\w[\w-]*)\s+(?:"((?:[^"\\]|\\.)*)"|'((?:[^'\\]|\\.)*)'|(\S+))"#;
    COLON_LINE = r#"(?m)^\s*-?\s*(\w+)\s*:\s*(?:"((?:[^"\\]|\\.)*)"|'((?:[^'\\]|\\.)*)'|(.*?))\s*$"#;
    ARROW_TOOL = r#"(?i)\btool\s*=>\s*["']?(\w+)["']?"#;
    ARROW_ARGS = r"(?i)\bargs\s*=>\s*\{";
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rescued {
    pub call: ToolCall,
    /// The part of the reply the call was read from, byte for byte; shared by the calls of one block.
    pub source: Arc<str>,
}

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

/// The calls written in `content` to tools named in `known`, each only once.
pub fn rescue(content: &str, known: &[&str]) -> Vec<ToolCall> {
    scan(content, known, &[], None).calls
}

/// Calls to a tool in `others` are taken only from forms that no text would have, which leaves out a tag or a list of
/// data that merely has its name.
pub fn rescue_with_source(content: &str, known: &[&str], others: &[&str]) -> Vec<Rescued> {
    let found = scan(content, known, others, Some(Vec::new()));
    let sources = found.sources.unwrap_or_default();
    found.calls.into_iter().zip(sources).map(|(call, source)| Rescued { call, source }).collect()
}

/// What is left of a reply once `calls` are taken out of it. `others_stay` says that it also has calls that are to
/// remain readable, so that their tags must not go.
pub fn without_calls(content: &str, calls: &[Rescued], others_stay: bool) -> String {
    let mut text = content.to_owned();
    for call in calls {
        text = text.replace(&*call.source, "");
    }
    // The source can be only what stood inside a wrapper.
    let wrapper = if others_stay { &EMPTY_WRAPPER } else { &WRAPPER_TAG };
    wrapper.replace_all(&text, "").trim().to_owned()
}

fn scan<'a>(content: &str, known: &'a [&'a str], others: &'a [&'a str], sources: Option<Vec<Arc<str>>>) -> Found<'a> {
    let mut found = Found { known, others, seen: HashSet::new(), calls: Vec::new(), sources, block: None };
    if (known.is_empty() && others.is_empty()) || !["<", "```", "[/"].iter().any(|marker| content.contains(marker)) {
        return found;
    }
    for m in WRAPPER.captures_iter(content) {
        let body = group(&m, 1);
        if !found.json_body(body, group(&m, 0)) {
            found.invoke_blocks(body);
        }
    }
    for m in FENCE.captures_iter(content) {
        // Data can look like this too.
        let others = std::mem::take(&mut found.others);
        found.json_body(group(&m, 1), group(&m, 0));
        found.others = others;
    }
    found.minimax_blocks(content);
    found.tool_name_tags(content);
    found.bracket_blocks(content);
    found.invoke_blocks(content);
    if !found.calls.is_empty() {
        let names: Vec<&str> = found.calls.iter().map(|c| c.name.as_str()).collect();
        tracing::info!(?names, "tool calls were taken from the text of a reply");
    }
    found
}

fn group<'a>(captures: &Captures<'a>, index: usize) -> &'a str {
    captures.get(index).map_or("", |m| m.as_str())
}

struct Found<'a> {
    known: &'a [&'a str],
    others: &'a [&'a str],
    seen: HashSet<(String, String)>,
    calls: Vec<ToolCall>,
    /// One for each call, when they are wanted.
    sources: Option<Vec<Arc<str>>>,
    /// Where in the reply the last source was taken from.
    block: Option<*const str>,
}

impl Found<'_> {
    fn knows(&self, name: &str) -> bool {
        self.known.contains(&name) || self.others.contains(&name)
    }

    fn add(&mut self, name: &str, arguments: String, source: &str) {
        if self.knows(name) && self.seen.insert((name.to_owned(), arguments.clone())) {
            let mut id = Uuid::new_v4().simple().to_string();
            // The first twelve digits of a version 4 UUID are all random.
            id.truncate(12);
            self.calls.push(ToolCall { id: format!("rescue_{id}"), name: name.to_owned(), arguments });
            if let Some(sources) = &mut self.sources {
                let same_block = self.block.is_some_and(|block| std::ptr::eq(block, source));
                let shared = sources.last().filter(|_| same_block).cloned();
                sources.push(shared.unwrap_or_else(|| source.into()));
                self.block = Some(source);
            }
        }
    }

    fn add_map(&mut self, name: &str, args: Map<String, Value>, source: &str) {
        self.add(name, Value::Object(args).to_string(), source);
    }

    /// `{"name": …, "arguments": …}`, `{"function": {…}}` or a list of either; `true` if it held a call.
    fn json_body(&mut self, body: &str, source: &str) -> bool {
        let Ok(data) = serde_json::from_str::<Value>(body.trim()) else { return false };
        let items = match data {
            Value::Array(items) => items,
            item => vec![item],
        };
        let mut held_a_call = false;
        for item in &items {
            let function = &item["function"];
            let name = item["name"].as_str().filter(|n| !n.is_empty());
            let name = name.or_else(|| function["name"].as_str()).or_else(|| function.as_str());
            let Some(name) = name.map(str::trim).filter(|n| self.knows(n)) else { continue };
            // Without an arguments field this is more likely an example or a description than a call.
            let args = item
                .get("arguments")
                .or_else(|| item.get("parameters"))
                .or_else(|| function.get("arguments").filter(|a| !a.is_null()))
                .or_else(|| function.get("parameters").filter(|a| !a.is_null()));
            let arguments = match args {
                None => continue,
                Some(Value::String(text)) => text.clone(),
                Some(args @ Value::Object(_)) => args.to_string(),
                Some(other) => json!({ "value": other }).to_string(),
            };
            held_a_call = true;
            self.add(name, arguments, source);
        }
        held_a_call
    }

    fn invoke_blocks(&mut self, body: &str) -> bool {
        // Listed once, so that many unfinished calls do not each search the rest of the text.
        let marks = invoke_marks(body);
        let mut held_a_call = false;
        let (mut from, mut end) = (0, 0);
        while let Some(first) = marks.iter().skip(from).position(|m| matches!(m.tag, Tag::Invoke(_))) {
            let first = from + first;
            end = end.max(first);
            let Some(more) = marks[end..].iter().position(|m| m.tag == Tag::InvokeEnd) else { break };
            end += more;
            from = end + 1;
            let Some(opener) = last_invoke(&marks[first..end]) else { continue };
            let (index, start) = (first + opener.index, marks[first + opener.index].start);
            let params_start = marks[index].end;
            let (args, call_end) = if opener.quotes_others {
                let (args, used, call_end) = nested_parameters(body, &marks[index + 1..]);
                from = index + 1 + used;
                (args, call_end)
            } else {
                let args = PARAMETER
                    .captures_iter(&body[params_start..marks[end].start])
                    .map(|p| (group(&p, 1).trim().to_owned(), group(&p, 2).trim().into()))
                    .collect();
                (args, marks[end].end)
            };
            let name = opener.name.trim();
            if self.knows(name) {
                held_a_call = true;
                self.add_map(name, args, &body[start..call_end]);
            }
        }
        held_a_call
    }

    /// `<x:tool_call> name … [/name]`
    fn minimax_blocks(&mut self, content: &str) {
        // Looked up once, so that many unclosed blocks do not each search the rest of the text.
        let mut ends: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
        for m in BRACKET_END.captures_iter(content) {
            let whole = m.get_match();
            ends.entry(group(&m, 1).to_lowercase()).or_default().push((whole.start(), whole.end()));
        }
        let mut done = 0;
        for m in MINIMAX_START.captures_iter(content) {
            let header = m.get_match();
            if header.start() < done {
                continue;
            }
            let name = group(&m, 1);
            let Some(closers) = ends.get(&name.to_lowercase()) else { continue };
            let Some(&(body_end, block_end)) = closers.get(closers.partition_point(|c| c.0 < header.end())) else {
                continue;
            };
            done = block_end;
            let (mut start, mut body_start, mut name) = (header.start(), header.end(), name);
            if !is_one_object(&content[body_start..body_end]) {
                let later = MINIMAX_START
                    .captures_iter(&content[header.start()..body_end])
                    .filter(|later| group(later, 1).eq_ignore_ascii_case(name))
                    .last();
                if let Some(later) = later {
                    let opener = later.get_match();
                    (start, body_start) = (header.start() + opener.start(), header.start() + opener.end());
                    name = group(&later, 1);
                }
            }
            if !self.knows(name) {
                continue;
            }
            let body = content[body_start..body_end].trim();
            let source = &content[start..block_end];
            match serde_json::from_str::<Value>(body) {
                Ok(value) => self.add(name, as_object(value), source),
                Err(_) if self.invoke_blocks(body) => {}
                Err(_) => {
                    let args = key_values(body);
                    if !args.is_empty() {
                        self.add_map(name, args, source);
                    }
                }
            }
        }
    }

    /// `<name>…</name>` or `[name]…[/name]` for the known tools.
    fn tool_name_tags(&mut self, content: &str) {
        let (plain, own): (Vec<&str>, Vec<&str>) = self.known.iter().partition(|name| PLAIN_WORDS.contains(name));
        // Looked for apart, so that such a word does not end or begin the tag of another tool.
        let mut found = named_tags(content, &own);
        let is_object = |tag: &NamedTag<'_>| serde_json::from_str::<Map<String, Value>>(tag.body).is_ok();
        found.extend(named_tags(content, &plain).into_iter().filter(is_object));
        found.sort_by_key(|tag| (tag.start, std::cmp::Reverse(tag.source.len())));
        let mut done = 0;
        for NamedTag { start, name, body, source } in found {
            // It stands in an argument of the call before.
            if start < done {
                continue;
            }
            done = start + source.len();
            if let Ok(value) = serde_json::from_str::<Value>(body) {
                self.add(name, as_object(value), source);
                continue;
            }
            let mut args = key_values(body);
            if args.is_empty() {
                args = colon_lines(body);
            }
            if args.is_empty() && !body.is_empty() {
                args.insert("input".into(), body.into());
            }
            if !args.is_empty() {
                self.add_map(name, args, source);
            }
        }
    }

    /// `[TOOL_CALL]…[/TOOL_CALL]`, as arrow notation or JSON.
    fn bracket_blocks(&mut self, content: &str) {
        for m in BRACKET.captures_iter(content) {
            let whole = group(&m, 0);
            let mut source = whole;
            let mut body = group(&m, 1);
            if !is_one_object(body)
                && let Some(opener) = BRACKET_START.find_iter(whole).last()
            {
                let body_end = m.get(1).map_or(0, |b| b.end() - m.get_match().start());
                (body, source) = (&whole[opener.end()..body_end], &whole[opener.start()..]);
            }
            let body = body.trim();
            if !self.arrow_body(body, source) {
                self.json_body(body, source);
            }
        }
    }

    /// `{tool => "name", args => {…}}`; `true` if it named a known tool.
    fn arrow_body(&mut self, body: &str, source: &str) -> bool {
        let Some(name) = ARROW_TOOL.captures(body).map(|m| group(&m, 1)).filter(|n| self.knows(n)) else {
            return false;
        };
        let args = ARROW_ARGS.find(body).and_then(|m| braced(&body[m.end() - 1..]));
        let Some(inner) = args else {
            self.add_map(name, Map::new(), source);
            return true;
        };
        let mut args = serde_json::from_str::<Map<String, Value>>(&format!("{{{inner}}}")).unwrap_or_default();
        for parse in [cli_arguments, key_values, colon_lines] {
            if args.is_empty() {
                args = parse(inner.trim());
            }
        }
        self.add_map(name, args, source);
        true
    }
}

/// A tag of an `<invoke>` block and where it stands.
struct Mark<'a> {
    start: usize,
    end: usize,
    tag: Tag<'a>,
}

#[derive(Clone, Copy, PartialEq)]
enum Tag<'a> {
    Invoke(&'a str),
    Parameter(&'a str),
    ParameterEnd,
    InvokeEnd,
}

fn invoke_marks(text: &str) -> Vec<Mark<'_>> {
    INVOKE_MARK
        .captures_iter(text)
        .map(|m| {
            let tag = if let Some(name) = m.get(1) {
                Tag::Invoke(name.as_str())
            } else if let Some(name) = m.get(2) {
                Tag::Parameter(name.as_str())
            } else if m.get(3).is_some() {
                Tag::ParameterEnd
            } else {
                Tag::InvokeEnd
            };
            Mark { start: m.get_match().start(), end: m.get_match().end(), tag }
        })
        .collect()
}

struct Opener<'a> {
    /// Which of the marks it is.
    index: usize,
    name: &'a str,
    /// A value of this call holds an opening tag of another one.
    quotes_others: bool,
}

/// The opening tag at which the call before the first `</invoke>` really starts.
/// A later one counts unless it stands inside a parameter's value. That is so when its closing tag shows it,
/// or when a parameter of the call before it was already complete, which a mere mention never has.
fn last_invoke<'a>(marks: &[Mark<'a>]) -> Option<Opener<'a>> {
    let (mut last, mut undecided): (Option<Opener<'_>>, Option<Opener<'_>>) = (None, None);
    let (mut in_value, mut had_value) = (false, false);
    for (index, mark) in marks.iter().enumerate() {
        match mark.tag {
            Tag::Invoke(name) => {
                let opener = Opener { index, name, quotes_others: false };
                match last {
                    None => last = Some(opener),
                    Some(outer) if in_value && had_value => return Some(Opener { quotes_others: true, ..outer }),
                    Some(_) => undecided = Some(opener),
                }
            }
            Tag::Parameter(_) => {
                if let Some(opener) = undecided.take() {
                    last = Some(opener);
                    had_value = false;
                }
                in_value = true;
            }
            Tag::ParameterEnd => {
                undecided = None;
                had_value |= in_value;
                in_value = false;
            }
            Tag::InvokeEnd => {}
        }
    }
    undecided.or(last)
}

/// The whole parameters of a call whose values hold other calls, how many marks belong to it and where it ends.
/// A call without an end takes all of the text, so that nothing it quotes is run.
fn nested_parameters(text: &str, marks: &[Mark<'_>]) -> (Map<String, Value>, usize, usize) {
    let mut args = Map::new();
    let mut open = Vec::new();
    let mut value = ("", 0);
    for (index, mark) in marks.iter().enumerate() {
        match mark.tag {
            Tag::Invoke(_) if open.is_empty() => return (args, index, mark.start),
            Tag::Invoke(_) => open.push(mark.tag),
            Tag::Parameter(name) => {
                if open.is_empty() {
                    value = (name, mark.end);
                }
                open.push(mark.tag);
            }
            Tag::ParameterEnd => {
                // Opening tags after the parameter's own were only mentioned.
                let Some(at) = open.iter().rposition(|tag| matches!(tag, Tag::Parameter(_))) else { continue };
                open.truncate(at);
                if open.is_empty() {
                    args.insert(value.0.trim().to_owned(), text[value.1..mark.start].trim().into());
                }
            }
            Tag::InvokeEnd if open.is_empty() => return (args, index + 1, mark.end),
            Tag::InvokeEnd => {
                open.pop_if(|tag| matches!(tag, Tag::Invoke(_)));
            }
        }
    }
    (args, marks.len(), text.len())
}

/// A tag with the name of a tool.
struct NamedTag<'a> {
    start: usize,
    name: &'a str,
    body: &'a str,
    source: &'a str,
}

fn named_tags<'a>(content: &'a str, names: &[&'a str]) -> Vec<NamedTag<'a>> {
    let Some(tags) = tag_pattern(names).filter(|_| !names.is_empty()) else { return Vec::new() };
    let mut found = Vec::new();
    for m in tags.captures_iter(content) {
        let whole = group(&m, 0);
        let body_end = m.get(3).map_or(0, |b| b.end() - m.get_match().start());
        let mut start = m.get_match().start();
        let mut written = m.get(1).or_else(|| m.get(2)).map_or("", |n| n.as_str());
        let mut body = group(&m, 3);
        let mut source = whole;
        if !is_one_object(body)
            && let Some((opener, end, name)) = last_tag(whole, body_end)
        {
            (written, body, source) = (name, &whole[end..body_end], &whole[opener..]);
            start += opener;
        }
        let written = written.to_lowercase();
        if let Some(&name) = names.iter().find(|n| n.to_lowercase() == written) {
            found.push(NamedTag { start, name, body: body.trim(), source });
        }
    }
    found
}

/// The last opening tag before `body_end` with the name of the tag that closes the match: its span and name.
fn last_tag(whole: &str, body_end: usize) -> Option<(usize, usize, &str)> {
    let closer = TAG_END.captures(whole)?;
    let closing = closer.get(1).or_else(|| closer.get(2))?.as_str();
    TAG_START
        .captures_iter(&whole[..body_end])
        .filter_map(|m| {
            let name = m.get(1).or_else(|| m.get(2))?.as_str();
            name.eq_ignore_ascii_case(closing).then(|| (m.get_match().start(), m.get_match().end(), name))
        })
        .last()
}

/// Whether a body is one braced object, whose strings may mention tags without starting a call there.
fn is_one_object(body: &str) -> bool {
    let body = body.trim();
    // Counting braces is for objects that are not quite JSON; it is misled by a brace inside a string.
    body.starts_with('{')
        && (serde_json::from_str::<IgnoredAny>(body).is_ok()
            || braced(body).is_some_and(|inner| inner.len() + 2 == body.len()))
}

/// The tag pattern for these tools, built once for each set of them.
fn tag_pattern(known: &[&str]) -> Option<Regex> {
    static BUILT: LazyLock<Mutex<HashMap<String, Regex>>> = LazyLock::new(Mutex::default);
    let names: Vec<String> = known.iter().map(|n| regex::escape(n)).collect();
    let names = names.join("|");
    let mut built = BUILT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(tags) = built.get(&names) {
        return Some(tags.clone());
    }
    let source = format!(
        r"(?is)(?:<\s*(?:\w+:)?\s*({names})\s*>|\[({names})\])(.*?)(?:<\s*/\s*(?:\w+:)?\s*(?:{names})\s*>|\[/(?:{names})\])"
    );
    match Regex::new(&source) {
        Ok(tags) => {
            built.insert(names, tags.clone());
            Some(tags)
        }
        Err(error) => {
            tracing::error!(%error, "calls written as tags named after a tool cannot be read");
            None
        }
    }
}

/// What is between the brace `text` starts with and the one that closes it.
fn braced(text: &str) -> Option<&str> {
    let mut depth = 0usize;
    for (i, c) in text.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return text.get(1..i);
                }
            }
            _ => {}
        }
    }
    None
}

/// A value that is not an object is wrapped, so that tools always receive one.
fn as_object(value: Value) -> String {
    match value {
        Value::Object(_) => value.to_string(),
        other => json!({ "input": other }).to_string(),
    }
}

/// `key="value"` or `key=value`
fn key_values(body: &str) -> Map<String, Value> {
    KEY_VALUE
        .captures_iter(body)
        .map(|m| {
            let value = match m.get(2) {
                Some(quoted) => quoted.as_str().replace("\\\"", "\""),
                None => group(&m, 3).to_owned(),
            };
            (group(&m, 1).to_owned(), value.into())
        })
        .collect()
}

/// `--some-key value`
fn cli_arguments(body: &str) -> Map<String, Value> {
    CLI_ARGUMENT.captures_iter(body).map(|m| (group(&m, 1).replace('-', "_"), quoted_or_bare(&m))).collect()
}

/// `key: value`, one per line, with or without a leading dash.
fn colon_lines(body: &str) -> Map<String, Value> {
    COLON_LINE.captures_iter(body).map(|m| (group(&m, 1).to_owned(), quoted_or_bare(&m))).collect()
}

/// Groups 2 and 3 are quoted text; group 4 is bare and may be a number.
fn quoted_or_bare(m: &Captures<'_>) -> Value {
    if let Some(quoted) = m.get(2).or_else(|| m.get(3)) {
        return quoted.as_str().into();
    }
    let bare = group(m, 4).trim();
    let digits = bare.strip_prefix(['+', '-']).unwrap_or(bare);
    let number = if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        // One too large to hold stays text; as a float it would lose digits.
        bare.parse::<i64>().map(Value::from).or_else(|_| bare.parse::<u64>().map(Value::from)).ok()
    } else {
        bare.parse::<f64>().ok().and_then(serde_json::Number::from_f64).map(Value::Number)
    };
    number.unwrap_or_else(|| bare.into())
}
