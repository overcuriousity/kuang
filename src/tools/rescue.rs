//! Tool calls that a model wrote into its text instead of using the tool call field.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use regex::{Captures, Regex};
use serde::de::IgnoredAny;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::store::ToolCall;
use crate::tools::args::{parse_args, read_json};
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
    VALUE_WRAPPER = r#"(?i)(<\s*(?:\w+:)?\s*(?:tool_call|function_call)\s*>)|(```(?:tool_call|json|tool)\s*\n)|(<\s*(?:\w+:)?\s*(?:tool|function)_calls\s*>|<\s*invoke(?:\s+name\s*=\s*['"][^'"]+['"])?\s*>)|\[TOOL_CALL\]"#;
    UNREAD_WRAPPER_END = r"(?i)<\s*/\s*(?:\w+:)?\s*(?:(?:tool|function)_calls|invoke)\s*>";
    TOOL_NAME = r"^\w+\s*";
    FUNCTION_START = r"(?i)<\s*function\s*=\s*[^<>\s]+\s*>";
    FUNCTION_MARK = r"(?i)<\s*function\s*=\s*([^<>\s]+)\s*>|<\s*parameter\s*=\s*([^<>\s]+)\s*>|(<\s*/\s*parameter\s*>)|(<\s*/\s*function\s*>)";
    MARK_OF_OTHER_FORMS = r"(?i)tool_call|function_call|invoke|```(?:json|tool)|\[/";
    BACKTICKS_OR_BLANK_LINE = r"`+|\n[ \t\r]*\n";
    TAG_WRAPPER_END = r"(?i)<\s*/\s*(?:\w+:)?\s*(?:tool_call|function_call)\s*>|\[/\w+\]";
    FENCE_END = r"```";
    BRACKET_WRAPPER_END = r"(?i)\[/TOOL_CALL\]";
    VALUE_START = r#"^(?:\{\s*(?:["'}]|\w+\s*(?::|=>))|\[\s*[\[{"\]\d])"#;
    MINIMAX_START = r"(?i)<\s*\w+:\s*tool_call\s*>\s*(\w+)\s+";
    BRACKET_END = r"\[/(\w+)\]";
    BRACKET = r"(?is)\[TOOL_CALL\](.*?)\[/TOOL_CALL\]";
    INVOKE_MARK = r#"(?is)<\s*invoke\s+name\s*=\s*['"]([^'"]+)['"]\s*>|<\s*parameter\s+name\s*=\s*['"]([^'"]+)['"]\s*>|(</\s*parameter\s*>)|(</\s*invoke\s*>)"#;
    BRACKET_START = r"(?i)\[TOOL_CALL\]";
    FIRST_ARGUMENT = r"^\s*-?\s*\w+\s*[:=]";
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
    /// Where in the reply this block begins, once for each time that it was written as a call.
    starts: Arc<[usize]>,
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
    rescue_with_source(content, known, &[]).into_iter().map(|found| found.call).collect()
}

/// Calls to a tool in `others` are taken only from forms that no text would have, which leaves out a tag or a list of
/// data that merely has its name. What stands inside a call is part of it and not a call of its own.
pub fn rescue_with_source(content: &str, known: &[&str], others: &[&str]) -> Vec<Rescued> {
    let written = without_quoted(content, outermost(content, scan(content, known, others)));
    let mut starts: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut last: Option<&str> = None;
    for Written { source, .. } in &written {
        if !last.is_some_and(|last| std::ptr::eq(last, *source)) {
            starts.entry(source).or_default().push(start_in(content, source));
        }
        last = Some(source);
    }
    let mut seen = HashSet::new();
    let mut calls: Vec<Rescued> = Vec::new();
    let mut last: Option<&str> = None;
    for Written { name, arguments, source } in written {
        if !seen.insert((name.clone(), arguments.clone())) {
            continue;
        }
        let mut id = Uuid::new_v4().simple().to_string();
        // The first twelve digits of a version 4 UUID are all random.
        id.truncate(12);
        let call = ToolCall { id: format!("rescue_{id}"), name, arguments };
        let same_block = last.is_some_and(|last| std::ptr::eq(last, source));
        last = Some(source);
        let (source, starts) = match calls.last().filter(|_| same_block) {
            Some(before) => (before.source.clone(), before.starts.clone()),
            None => (source.into(), starts.get(source).map(Vec::as_slice).unwrap_or_default().into()),
        };
        calls.push(Rescued { call, source, starts });
    }
    if !calls.is_empty() {
        let names: Vec<&str> = calls.iter().map(|c| c.call.name.as_str()).collect();
        tracing::info!(?names, "tool calls were taken from the text of a reply");
    }
    calls
}

/// What is left of the reply that `calls` were read from once they are taken out of it. `others_stay` says that it also
/// has calls that are to remain readable, so that their tags must not go.
pub fn without_calls(content: &str, calls: &[Rescued], others_stay: bool) -> String {
    let block = |call: &Rescued| -> Vec<(usize, usize)> {
        call.starts.iter().map(|start| (*start, start + call.source.len())).collect()
    };
    let mut blocks: Vec<(usize, usize)> =
        calls.chunk_by(|a, b| Arc::ptr_eq(&a.starts, &b.starts)).flat_map(|same| block(&same[0])).collect();
    blocks.sort_unstable();
    let mut text = String::with_capacity(content.len());
    let mut done = 0;
    for (from, to) in blocks {
        text.push_str(content.get(done..from).unwrap_or_default());
        done = done.max(to);
    }
    text.push_str(content.get(done..).unwrap_or_default());
    // The source can be only what stood inside a wrapper.
    let wrapper = if others_stay { &EMPTY_WRAPPER } else { &WRAPPER_TAG };
    wrapper.replace_all(&text, "").trim().to_owned()
}

/// A call, or with an empty name something that only has the form of one.
struct Written<'t> {
    name: String,
    arguments: String,
    /// A part of the reply itself, so that it says where the call stands.
    source: &'t str,
}

impl Written<'_> {
    /// One without arguments has nothing that others could be a part of.
    fn can_quote(&self) -> bool {
        self.arguments != "{}"
    }
}

/// Where a part of the text begins.
fn start_in(content: &str, part: &str) -> usize {
    part.as_ptr() as usize - content.as_ptr() as usize
}

/// In the order of the text, without those that stand inside another one.
fn outermost<'t>(content: &str, mut written: Vec<Written<'t>>) -> Vec<Written<'t>> {
    let start = |call: &Written<'_>| start_in(content, call.source);
    written.sort_by_key(|call| (start(call), std::cmp::Reverse(call.source.len())));
    let mut outer: Option<(usize, usize)> = None;
    written.retain(|call| {
        let (from, to) = (start(call), start(call) + call.source.len());
        if outer.is_some_and(|outer| outer != (from, to) && to <= outer.1) {
            return false;
        }
        if call.can_quote() && outer.is_none_or(|outer| to > outer.1) {
            outer = Some((from, to));
        }
        true
    });
    written
}

/// Leaves out what is no call and what stands in inline backticks. A fence is not one of those, because small models
/// put their only call into one.
fn without_quoted<'t>(content: &str, mut written: Vec<Written<'t>>) -> Vec<Written<'t>> {
    let span = |call: &Written<'_>| {
        let start = start_in(content, call.source);
        (start, start + call.source.len())
    };
    // The backticks in the text around the calls, each with its paragraph, which no inline code goes beyond.
    let mut ticks = Vec::new();
    let mut paragraph = 0;
    let mut done = 0;
    for (from, to) in written.iter().map(span).chain([(content.len(), content.len())]) {
        for m in BACKTICKS_OR_BLANK_LINE.find_iter(content.get(done..from).unwrap_or_default()) {
            if !m.as_str().starts_with('`') {
                paragraph += 1;
            } else if m.len() < 3 {
                ticks.push((done + m.start(), m.len(), paragraph));
            }
        }
        done = done.max(to);
    }
    let mut quotes = Vec::new();
    let mut next = 0;
    while let Some(&(start, length, paragraph)) = ticks.get(next) {
        next += 1;
        let same = ticks[next..].iter().take_while(|tick| tick.2 == paragraph).position(|tick| tick.1 == length);
        if let Some(more) = same {
            quotes.push((start, ticks[next + more].0));
            next += more + 1;
        }
    }
    written.retain(|call| {
        let (from, to) = span(call);
        let quote = quotes.get(quotes.partition_point(|quote| quote.1 < to));
        !call.name.is_empty() && quote.is_none_or(|quote| from < quote.0)
    });
    written
}

fn scan<'t>(content: &'t str, known: &[&str], others: &[&str]) -> Vec<Written<'t>> {
    let mut found = Found { known, others, calls: Vec::new(), searches: SEARCHES };
    if (known.is_empty() && others.is_empty()) || !["<", "```", "[/"].iter().any(|marker| content.contains(marker)) {
        return found.calls;
    }
    found.all_blocks(content)
}

/// What has the form of a call and is none.
fn nothing(source: &str) -> Written<'_> {
    Written { name: String::new(), arguments: String::new(), source }
}

fn group<'a>(captures: &Captures<'a>, index: usize) -> &'a str {
    captures.get(index).map_or("", |m| m.as_str())
}

struct Found<'a, 't> {
    known: &'a [&'a str],
    others: &'a [&'a str],
    calls: Vec<Written<'t>>,
    /// How many more values without an end are searched for one.
    searches: u32,
}

/// Each takes the rest of the text, and a broken reply can hold very many.
const SEARCHES: u32 = 100;
/// How many bytes are read once more behind functions whose values quote calls in other forms.
const READ_AGAIN: usize = 4_000_000;

impl<'t> Found<'_, 't> {
    fn knows(&self, name: &str) -> bool {
        self.known.contains(&name) || self.others.contains(&name)
    }

    fn add(&mut self, name: &str, arguments: String, source: &'t str) {
        if self.knows(name) {
            self.calls.push(Written { name: name.to_owned(), arguments, source });
        }
    }

    fn add_map(&mut self, name: &str, args: Map<String, Value>, source: &'t str) {
        self.add(name, Value::Object(args).to_string(), source);
    }

    /// Records something that is no call, so that nothing in it is taken for one either.
    fn add_nothing(&mut self, source: &'t str) {
        self.calls.push(nothing(source));
    }

    /// Where the JSON object or list ends that begins at `start`, whether it can be read or not.
    fn value_end(&mut self, text: &str, start: usize) -> Option<usize> {
        if self.searches == 0 {
            return None;
        }
        let end = value_length(&text[start..]).map(|length| start + length);
        self.searches -= u32::from(end.is_none());
        end
    }

    /// Which of two blocks quotes the other is decided by which begins first. The values of a function are not escaped,
    /// so what they quote can seem to go on behind its end; from there the text is read anew.
    fn all_blocks(&mut self, content: &'t str) -> Vec<Written<'t>> {
        let marks = marks(&FUNCTION_MARK, content);
        let names = tag_pattern(&[self.known, self.others].concat());
        let quotes_other_forms =
            |text: &str| MARK_OF_OTHER_FORMS.is_match(text) || names.as_ref().is_some_and(|names| names.is_match(text));
        let mut blocks = Vec::new();
        let mut rest = self.other_blocks(content).into_iter().peekable();
        let mut to_read = READ_AGAIN;
        // How far the blocks go that began before.
        let mut reach = 0;
        let mut next = 0;
        while let Some(more) = marks[next..].iter().position(|mark| matches!(mark.tag, Tag::Call(_))) {
            let index = next + more;
            next = index + 1;
            let start = marks[index].start;
            while let Some(block) = rest.next_if(|block| start_in(content, block.source) < start) {
                if block.can_quote() {
                    reach = reach.max(start_in(content, block.source) + block.source.len());
                }
                blocks.push(block);
            }
            if start < reach {
                continue;
            }
            let Some(function) = self.function(content, &marks, index) else { continue };
            let end = start + function.source.len();
            next = next.max(marks.partition_point(|mark| mark.start < end));
            let quotes = quotes_other_forms(function.source);
            blocks.push(function);
            if !quotes {
                while rest.next_if(|block| start_in(content, block.source) < end).is_some() {}
            } else if let Some(left) = to_read.checked_sub(content.len() - end) {
                to_read = left;
                rest = self.other_blocks(&content[end..]).into_iter().peekable();
            } else {
                blocks.push(nothing(&content[end..]));
                return blocks;
            }
        }
        blocks.extend(rest);
        blocks
    }

    /// The blocks of every form but `<function=name>`, in the order of the text.
    fn other_blocks(&mut self, content: &'t str) -> Vec<Written<'t>> {
        self.wrapped_values(content);
        for m in WRAPPER.captures_iter(content) {
            self.invoke_blocks(group(&m, 1));
        }
        self.minimax_blocks(content);
        self.tool_name_tags(content);
        self.bracket_blocks(content);
        self.invoke_blocks(content);
        let mut blocks = std::mem::take(&mut self.calls);
        blocks.sort_by_key(|block| start_in(content, block.source));
        blocks
    }

    /// `<tool_call>…</tool_call>`, a fence or `[TOOL_CALL]…[/TOOL_CALL]` with JSON in it. Whatever is wrong with the
    /// JSON, nothing in it is a call of its own. Nor is it in `<tool_calls>`, in `<invoke>` or behind the name of a
    /// tool, where JSON is not read.
    fn wrapped_values(&mut self, content: &'t str) {
        let mut done = 0;
        for m in VALUE_WRAPPER.captures_iter(content) {
            let start = m.get_match().start();
            let mut body = content[m.get_match().end()..].trim_start();
            let mut unread = m.get(3).is_some();
            // With a prefix it is a block that ends with the name of its tool.
            if let Some(name) = TOOL_NAME.find(body).filter(|_| m.get(1).is_some_and(|tag| !tag.as_str().contains(':')))
            {
                body = &body[name.end()..];
                unread = true;
            }
            if start < done || !VALUE_START.is_match(body) {
                continue;
            }
            let fence = m.get(2).is_some();
            let closer = match m.get(1) {
                Some(_) => &TAG_WRAPPER_END,
                None if fence => &FENCE_END,
                None if unread => &UNREAD_WRAPPER_END,
                None => &BRACKET_WRAPPER_END,
            };
            let body_start = content.len() - body.len();
            let value = self.value_end(content, body_start);
            let after = value.map_or(body_start, |end| content.len() - content[end..].trim_start().len());
            let closed = closer.find_at(content, after);
            let directly = value.zip(closed).filter(|(_, closed)| closed.start() == after).map(|(end, _)| end);
            let readable = value.filter(|end| read_json(&content[body_start..*end]).is_some());
            done = match (directly, readable, closed) {
                (Some(_), _, Some(closed)) | (None, None, Some(closed)) => closed.end(),
                (_, Some(end), _) => end,
                _ => content.len(),
            };
            let source = &content[start..done];
            // Data can look like this too.
            let others = if fence { std::mem::take(&mut self.others) } else { self.others };
            let is_call = !unread && directly.is_some_and(|end| self.json_body(&content[body_start..end], source));
            if fence {
                self.others = others;
            }
            if !is_call {
                self.add_nothing(source);
            }
        }
    }

    /// `<function=name><parameter=key>value</parameter></function>`, which begins at this mark. Nothing for a mere
    /// mention. With anything else in it than parameters it is no call, but neither is what it quotes.
    fn function(&mut self, content: &'t str, marks: &[Mark<'_>], index: usize) -> Option<Written<'t>> {
        let Mark { start, end: body_start, tag: Tag::Call(name) } = marks[index] else { return None };
        let inside = &marks[index + 1..];
        // Up to the next function, which has an end of its own.
        let own = &inside[..inside.iter().position(|mark| matches!(mark.tag, Tag::Call(_))).unwrap_or(inside.len())];
        let last_end = own.iter().rfind(|mark| mark.tag == Tag::CallEnd).map(|mark| mark.end);
        let first = inside.first().filter(|mark| content[body_start..mark.start].trim().is_empty());
        let body = content[body_start..].trim_start();
        let (args, end) = match first.map(|mark| mark.tag) {
            Some(Tag::Parameter(_)) => match self.function_parameters(content, inside, own) {
                Some((args, end)) => (Some(args), end),
                None => (None, content.len()),
            },
            Some(Tag::CallEnd) => (Some(Map::new()), inside[0].end),
            _ if VALUE_START.is_match(body) => match self.value_end(content, content.len() - body.len()) {
                Some(value) => {
                    let closing = own.iter().find(|mark| mark.tag == Tag::CallEnd && mark.start >= value);
                    (None, closing.map_or(value, |mark| mark.end))
                }
                None => (None, content.len()),
            },
            _ => match last_end {
                Some(end) => (None, end),
                None if has_parameter(own) => (None, inside.get(own.len()).map_or(content.len(), |mark| mark.start)),
                None => return None,
            },
        };
        let source = &content[start..end];
        Some(match args.filter(|_| self.knows(name)) {
            Some(args) => Written { name: name.to_owned(), arguments: Value::Object(args).to_string(), source },
            None => nothing(source),
        })
    }

    /// The parameters that `marks` begin with and where their function ends. `own` are the marks before the next
    /// function. A value can hold tags of any kind: those that belong together are left out first, and if no end is
    /// found that way, some were only mentioned.
    fn function_parameters(
        &mut self,
        content: &str,
        marks: &[Mark<'_>],
        own: &[Mark<'_>],
    ) -> Option<(Map<String, Value>, usize)> {
        if self.searches == 0 {
            return None;
        }
        let paired = closing_parameters(content, marks, true);
        self.searches -= u32::from(paired.is_none());
        let mut values = paired.or_else(|| closing_parameters(content, own, false))?;
        // An end that no function before it needs is a part of the last value too.
        let (_, closing) = values.last_mut()?;
        let after = marks.get(*closing + 1..)?;
        let more = &after[..after.iter().position(|mark| matches!(mark.tag, Tag::Call(_))).unwrap_or(after.len())];
        if let Some(later) = (0..more.len()).rfind(|at| follows(content, more, *at) == Some(Tag::CallEnd)) {
            *closing += 1 + later;
        }
        let end = marks.get(*closing + 1)?.end;
        let mut args = Map::new();
        for (opening, closing) in values {
            let Tag::Parameter(name) = marks[opening].tag else { continue };
            let value = &content[marks[opening].end..marks[closing].start];
            args.insert(name.to_owned(), without_outer_breaks(value).into());
        }
        Some((args, end))
    }

    /// `{"name": …, "arguments": …}`, `{"function": {…}}` or a list of either; `true` if it held a call.
    fn json_body(&mut self, body: &str, source: &'t str) -> bool {
        let Some(data) = read_json(body.trim()) else { return false };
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

    fn invoke_blocks(&mut self, body: &'t str) -> bool {
        // Listed once, so that many unfinished calls do not each search the rest of the text.
        let marks = marks(&INVOKE_MARK, body);
        let mut held_a_call = false;
        let (mut from, mut end) = (0, 0);
        while let Some(first) = marks.iter().skip(from).position(|m| matches!(m.tag, Tag::Call(_))) {
            let first = from + first;
            end = end.max(first);
            let Some(more) = marks[end..].iter().position(|m| m.tag == Tag::CallEnd) else { break };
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
            let source = &body[start..call_end];
            if args.is_empty() && has_parameter(&marks[index..end]) || !args.is_empty() && !self.knows(name) {
                self.add_nothing(source);
            }
            if self.knows(name) {
                held_a_call = true;
                self.add_map(name, args, source);
            }
        }
        self.unfinished_invokes(body, marks.get(from..).unwrap_or_default());
        held_a_call
    }

    /// Those without an end. One goes as far as its last whole parameter, or to the end of the text if a value has no
    /// end, so that nothing it quotes is run.
    fn unfinished_invokes(&mut self, body: &'t str, mut marks: &[Mark<'_>]) {
        while let Some(at) =
            marks.windows(2).position(|pair| matches!(pair[0].tag, Tag::Call(_)) && has_parameter(&pair[1..]))
        {
            let start = marks[at].start;
            marks = &marks[at + 1..];
            let (mut open, mut end, mut used) = (0_usize, start, marks.len());
            for (index, mark) in marks.iter().enumerate() {
                match mark.tag {
                    Tag::Call(_) if open == 0 => {
                        used = index;
                        break;
                    }
                    Tag::Parameter(_) => open += 1,
                    // It closes a parameter of a later `<function=…>`.
                    Tag::ParameterEnd if open == 0 && FUNCTION_START.is_match(&body[end..mark.start]) => {}
                    Tag::ParameterEnd => {
                        open = open.saturating_sub(1);
                        end = mark.end;
                    }
                    Tag::Call(_) | Tag::CallEnd => {}
                }
            }
            self.add_nothing(&body[start..if open == 0 { end } else { body.len() }]);
            marks = &marks[used..];
        }
    }

    /// `<x:tool_call> name … [/name]`
    fn minimax_blocks(&mut self, content: &'t str) {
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
            let closers = ends.get(&name.to_lowercase());
            let closer = closers.and_then(|closers| closers.get(closers.partition_point(|c| c.0 < header.end())));
            let Some(&(body_end, block_end)) = closer else {
                if VALUE_START.is_match(&content[header.end()..]) {
                    self.add_nothing(&content[header.start()..]);
                    done = content.len();
                }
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
            let body = content[body_start..body_end].trim();
            let source = &content[start..block_end];
            let is_value = VALUE_START.is_match(body);
            match read_json(body) {
                Some(value) if self.knows(name) => self.add(name, as_object(value), source),
                None if !is_value && self.knows(name) => {
                    if !self.invoke_blocks(body) {
                        let args = key_values(body);
                        if !args.is_empty() {
                            self.add_map(name, args, source);
                        }
                    }
                }
                _ if is_value => self.add_nothing(source),
                _ => {}
            }
        }
    }

    /// `<name>…</name>` or `[name]…[/name]` for the known tools.
    fn tool_name_tags(&mut self, content: &'t str) {
        let names = [self.known, self.others].concat();
        let tags = name_tags(content, &names);
        let mut rest = self.objects(content, &tags);
        // Without an object in it, the tag of any other tool is just text.
        rest.retain(|tag| self.known.contains(&tag.name));
        let (plain, rest): (Vec<_>, Vec<_>) = rest.into_iter().partition(|tag| PLAIN_WORDS.contains(&tag.name));
        self.texts(content, &rest);
        for (tag, end) in plain.iter().zip(own_ends(&plain)) {
            let Some(end) = end.map(|end| plain[end]) else { continue };
            // It is no call, but it is clear enough what it was meant to be.
            if tag.name == WORKER_DELEGATION || FIRST_ARGUMENT.is_match(&content[tag.end..end.start]) {
                self.add_nothing(&content[tag.start..end.end]);
            }
        }
    }

    /// Takes the tags with one object in them, which can mention any tag, and gives the tags outside of those.
    fn objects<'n>(&mut self, content: &'t str, tags: &[NameTag<'n>]) -> Vec<NameTag<'n>> {
        let own_ends = own_ends(tags);
        let mut rest = Vec::new();
        let mut next = 0;
        while let Some(&tag) = tags.get(next) {
            let own_end = own_ends[next].map(|end| tags[end]);
            next += 1;
            let body = content[tag.end..].trim_start();
            if tag.closes || !body.starts_with('{') || !VALUE_START.is_match(body) {
                rest.push(tag);
                continue;
            }
            let start = content.len() - body.len();
            let object = self.value_end(content, start);
            let args = object.and_then(|end| parse_args(&content[start..end]).ok().map(|args| (args, end)));
            let known = self.known.contains(&tag.name);
            let done = match (args, own_end) {
                (Some((args, end)), _) if let Some(closing) = closing_at(content, tags, tag, end) => {
                    let source = &content[tag.start..closing.end];
                    if known {
                        self.add_map(tag.name, args, source);
                    } else {
                        // What it says about calls is still no call.
                        self.add_nothing(source);
                    }
                    closing.end
                }
                // Read as text, so that the model is told what is wrong.
                (_, Some(_)) if known && !PLAIN_WORDS.contains(&tag.name) => {
                    rest.push(tag);
                    continue;
                }
                (args, own_end) => {
                    let end = own_end.map(|end| end.end).or(args.map(|(_, end)| end)).unwrap_or(content.len());
                    self.add_nothing(&content[tag.start..end]);
                    end
                }
            };
            next += tags[next..].partition_point(|tag| tag.start < done);
        }
        rest
    }

    /// Takes the tags with arguments in any other form.
    fn texts(&mut self, content: &'t str, tags: &[NameTag<'_>]) {
        let ends = own_ends(tags);
        let mut calls: Vec<usize> = self.calls.iter().map(|call| start_in(content, call.source)).collect();
        calls.sort_unstable();
        let mut next = 0;
        while let Some(tag) = tags.get(next) {
            let own = ends[next];
            next += 1;
            // Some models end a call with the name of another tool.
            let end = own.or_else(|| (!tag.closes && tags.get(next)?.closes).then_some(next));
            let Some(end) = end else { continue };
            let source = &content[tag.start..tags[end].end];
            let inner = calls.get(calls.partition_point(|at| *at <= tag.start));
            let body = &content[tag.end..tags[end].start];
            let nested = end > next || inner.is_some_and(|at| *at < tags[end].start) || FUNCTION_START.is_match(body);
            self.add_text(tag.name, body.trim(), source, nested);
            next = end + 1;
        }
    }

    /// `nested` says that another call stands in the body, so that prose around that one could pass for arguments.
    fn add_text(&mut self, name: &str, body: &str, source: &'t str, nested: bool) {
        if let Ok(value) = serde_json::from_str::<Value>(body) {
            return self.add(name, as_object(value), source);
        }
        let mut args = Map::new();
        if !nested || FIRST_ARGUMENT.is_match(body) {
            args = key_values(body);
            if args.is_empty() {
                args = colon_lines(body);
            }
        }
        if args.is_empty() && !body.is_empty() {
            args.insert("input".into(), body.into());
        }
        if !args.is_empty() {
            self.add_map(name, args, source);
        }
    }

    /// `[TOOL_CALL]…[/TOOL_CALL]` with arrow notation in it.
    fn bracket_blocks(&mut self, content: &'t str) {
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
            self.arrow_body(body, source);
        }
    }

    /// `{tool => "name", args => {…}}`
    fn arrow_body(&mut self, body: &str, source: &'t str) {
        let Some(name) = ARROW_TOOL.captures(body).map(|m| group(&m, 1)).filter(|n| self.knows(n)) else {
            return;
        };
        let args = ARROW_ARGS.find(body).and_then(|m| braced(&body[m.end() - 1..]));
        let Some(inner) = args else {
            self.add_map(name, Map::new(), source);
            return;
        };
        let mut args = match read_json(&format!("{{{inner}}}")) {
            Some(Value::Object(args)) => args,
            _ => Map::new(),
        };
        for parse in [cli_arguments, key_values, colon_lines] {
            if args.is_empty() {
                args = parse(inner.trim());
            }
        }
        self.add_map(name, args, source);
    }
}

/// A tag of an `<invoke>` or a `<function=…>` block and where it stands.
struct Mark<'a> {
    start: usize,
    end: usize,
    tag: Tag<'a>,
}

#[derive(Clone, Copy, PartialEq)]
enum Tag<'a> {
    Call(&'a str),
    Parameter(&'a str),
    ParameterEnd,
    CallEnd,
}

fn has_parameter(marks: &[Mark<'_>]) -> bool {
    marks.iter().any(|mark| matches!(mark.tag, Tag::Parameter(_)))
}

/// `pattern` has a group for each kind of tag, in the order of [`Tag`].
fn marks<'a>(pattern: &Regex, text: &'a str) -> Vec<Mark<'a>> {
    pattern
        .captures_iter(text)
        .map(|m| {
            let tag = if let Some(name) = m.get(1) {
                Tag::Call(name.as_str())
            } else if let Some(name) = m.get(2) {
                Tag::Parameter(name.as_str())
            } else if m.get(3).is_some() {
                Tag::ParameterEnd
            } else {
                Tag::CallEnd
            };
            Mark { start: m.get_match().start(), end: m.get_match().end(), tag }
        })
        .collect()
}

/// What stands directly behind the end of a parameter.
fn follows<'a>(content: &str, marks: &[Mark<'a>], at: usize) -> Option<Tag<'a>> {
    let (end, next) = (marks.get(at)?, marks.get(at + 1)?);
    let directly = end.tag == Tag::ParameterEnd && content[end.end..next.start].trim().is_empty();
    directly.then_some(next.tag)
}

/// The opening and the closing mark of each parameter of a function, whose end is the mark behind the last one. A value
/// ends only where another parameter or the end of the function follows. If `paired`, tags in it that open are taken
/// to be closed there too.
fn closing_parameters(content: &str, marks: &[Mark<'_>], paired: bool) -> Option<Vec<(usize, usize)>> {
    let mut values = Vec::new();
    let mut opening = 0;
    let mut inner: Vec<Tag<'_>> = Vec::new();
    for (index, mark) in marks.iter().enumerate().skip(1) {
        match mark.tag {
            Tag::Call(_) | Tag::Parameter(_) if paired && index > opening => inner.push(mark.tag),
            Tag::CallEnd => {
                inner.pop_if(|tag| matches!(tag, Tag::Call(_)));
            }
            Tag::ParameterEnd => {
                if let Some(at) = inner.iter().rposition(|tag| matches!(tag, Tag::Parameter(_))) {
                    inner.truncate(at);
                    continue;
                }
                match follows(content, marks, index) {
                    Some(Tag::Parameter(_)) => {
                        values.push((opening, index));
                        opening = index + 1;
                    }
                    Some(Tag::CallEnd) => {
                        values.push((opening, index));
                        return Some(values);
                    }
                    _ => continue,
                }
                // Opening tags of functions in it were only mentioned.
                inner.clear();
            }
            Tag::Call(_) | Tag::Parameter(_) => {}
        }
    }
    None
}

/// A line break after the opening tag and one before the closing tag belong to the form.
fn without_outer_breaks(value: &str) -> &str {
    let value = value.strip_prefix("\r\n").or_else(|| value.strip_prefix('\n')).unwrap_or(value);
    value.strip_suffix("\r\n").or_else(|| value.strip_suffix('\n')).unwrap_or(value)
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
            Tag::Call(name) => {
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
            Tag::CallEnd => {}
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
            Tag::Call(_) if open.is_empty() => return (args, index, mark.start),
            Tag::Call(_) => open.push(mark.tag),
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
            Tag::CallEnd if open.is_empty() => return (args, index + 1, mark.end),
            Tag::CallEnd => {
                open.pop_if(|tag| matches!(tag, Tag::Call(_)));
            }
        }
    }
    (args, marks.len(), text.len())
}

/// An opening or closing tag with the name of a tool.
#[derive(Clone, Copy)]
struct NameTag<'n> {
    start: usize,
    end: usize,
    name: &'n str,
    closes: bool,
}

fn name_tags<'n>(content: &str, names: &[&'n str]) -> Vec<NameTag<'n>> {
    let Some(tags) = tag_pattern(names).filter(|_| !names.is_empty()) else { return Vec::new() };
    let tag = |m: Captures<'_>| {
        let written = m.get(2).or_else(|| m.get(4))?.as_str().to_lowercase();
        let name = names.iter().find(|name| name.to_lowercase() == written)?;
        let closes = !group(&m, 1).is_empty() || !group(&m, 3).is_empty();
        Some(NameTag { start: m.get_match().start(), end: m.get_match().end(), name, closes })
    };
    tags.captures_iter(content).filter_map(tag).collect()
}

/// The closing tag directly after an object that ends at `end`. Some models use the name of another tool for it.
fn closing_at<'n>(content: &str, tags: &[NameTag<'n>], tag: NameTag<'n>, end: usize) -> Option<NameTag<'n>> {
    let after = content.len() - content[end..].trim_start().len();
    let closing = *tags.get(tags.partition_point(|tag| tag.start < after))?;
    let mixed_up = ![tag.name, closing.name].iter().any(|name| PLAIN_WORDS.contains(name));
    (closing.start == after && closing.closes && (closing.name == tag.name || mixed_up)).then_some(closing)
}

/// The length of the object or list that the text begins with. It need not be quite JSON, but brackets in its strings
/// do not count.
fn value_length(text: &str) -> Option<usize> {
    let (mut depth, mut in_string, mut escaped) = (0usize, false, false);
    for (at, byte) in text.bytes().enumerate() {
        match byte {
            _ if escaped => escaped = false,
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            _ if in_string => {}
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(at + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// For each opening tag, which tag of the same name closes it. A mere mention is not closed by the end of a later call.
fn own_ends(tags: &[NameTag<'_>]) -> Vec<Option<usize>> {
    let mut ends = vec![None; tags.len()];
    let mut open: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, tag) in tags.iter().enumerate() {
        let open = open.entry(tag.name).or_default();
        if !tag.closes {
            open.push(index);
        } else if let Some(start) = open.pop() {
            ends[start] = Some(index);
        }
    }
    ends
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
    let source = format!(r"(?i)<\s*(/?)\s*(?:\w+:)?\s*({names})\s*>|\[(/?)({names})\]");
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
