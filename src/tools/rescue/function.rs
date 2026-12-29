//! Calls of the form `<function=name><parameter=key>value</parameter></function>`. Nothing in a value is escaped, so
//! what it quotes can have the same tags.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use super::{Found, Mark, Tag, VALUE_START, Written, has_parameter, marks, nothing, pattern, start_in, tag_pattern};

patterns! {
    FUNCTION_MARK = r"(?i)<\s*function\s*=\s*([^<>\s]+)\s*>|<\s*parameter\s*=\s*([^<>\s]+)\s*>|(<\s*/\s*parameter\s*>)|(<\s*/\s*function\s*>)";
    MARK_OF_OTHER_FORMS = r"(?i)tool_call|function_call|invoke|```(?:json|tool)|\[/";
}

/// How many bytes are read once more behind functions whose values quote calls in other forms.
const READ_AGAIN: usize = 4_000_000;

impl<'t> Found<'_, 't> {
    /// Which of two blocks quotes the other is decided by which begins first. The values of a function are not escaped,
    /// so what they quote can seem to go on behind its end; from there the text is read anew.
    pub(super) fn all_blocks(&mut self, content: &'t str) -> Vec<Written<'t>> {
        let mut marks = marks(&FUNCTION_MARK, content);
        // A tag alone in backticks is only mentioned. No call that begins or ends there has it so.
        marks.retain(|mark| !(content[..mark.start].ends_with('`') && content[mark.end..].starts_with('`')));
        let names = tag_pattern(&[self.known, self.others].concat());
        let quotes_other_forms =
            |text: &str| MARK_OF_OTHER_FORMS.is_match(text) || names.as_ref().is_some_and(|names| names.is_match(text));
        let mut blocks = Vec::new();
        let mut rest = self.other_blocks(content).into_iter().peekable();
        let mut to_read = READ_AGAIN;
        // How far the blocks go that began before.
        let mut reach = 0;
        let mut next = 0;
        let mut functions: Vec<(usize, usize)> = Vec::new();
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
            let Some(function) = self.function(content, &marks, index, functions.is_empty()) else { continue };
            let end = start + function.source.len();
            next = next.max(marks.partition_point(|mark| mark.start < end));
            let quotes = quotes_other_forms(function.source);
            blocks.push(function);
            functions.push((start, end));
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
        if let Some((from, to)) = left_over(&marks, &functions) {
            blocks.retain(|block| !(from..to).contains(&start_in(content, block.source)));
            blocks.push(nothing(&content[from..to]));
        }
        blocks
    }

    /// `<function=name><parameter=key>value</parameter></function>`, which begins at this mark. Nothing for a mere
    /// mention. With anything else in it than parameters it is no call, but neither is what it quotes. An end that
    /// follows without a function of its own can only belong to the `only` one.
    fn function(&mut self, content: &'t str, marks: &[Mark<'_>], index: usize, only: bool) -> Option<Written<'t>> {
        let Mark { start, end: body_start, tag: Tag::Call(name) } = marks[index] else { return None };
        let inside = &marks[index + 1..];
        // Up to the next function, which has an end of its own.
        let own = &inside[..inside.iter().position(|mark| matches!(mark.tag, Tag::Call(_))).unwrap_or(inside.len())];
        let last_end = own.iter().rfind(|mark| mark.tag == Tag::CallEnd).map(|mark| mark.end);
        // It was meant to be a call, and nobody can tell which of the ends is its own.
        let last_of_all = inside.iter().rfind(|mark| mark.tag == Tag::CallEnd).map(|mark| mark.end);
        let first = inside.first().filter(|mark| content[body_start..mark.start].trim().is_empty());
        let body = content[body_start..].trim_start();
        let (args, end) = match first.map(|mark| mark.tag) {
            Some(Tag::Parameter(_)) => match self.function_parameters(content, inside, own, only) {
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
            _ => match if self.knows(name) { last_of_all } else { last_end } {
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
        only: bool,
    ) -> Option<(Map<String, Value>, usize)> {
        if self.searches == 0 {
            return None;
        }
        let paired = closing_parameters(content, marks, true);
        self.searches -= u32::from(paired.is_none());
        let mut values = paired.or_else(|| closing_parameters(content, own, false))?;
        // An end that nothing before it needs shows that the value had one in it.
        let (_, closing) = values.last_mut()?;
        let after = marks.get(*closing + 1..)?;
        let more = &after[..after.iter().position(|mark| matches!(mark.tag, Tag::Call(_))).unwrap_or(after.len())];
        if only && let Some(later) = (0..more.len()).rfind(|at| follows(content, more, *at) == Some(Tag::CallEnd)) {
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
}

/// From the first function to the last end that belongs to none of them. If that comes after a later one, a value may
/// have ended early, and what seems to be a function of its own may be a part of it.
fn left_over(marks: &[Mark<'_>], functions: &[(usize, usize)]) -> Option<(usize, usize)> {
    let [(from, _), (later, _), ..] = functions else { return None };
    let is_own = |at: usize| {
        let before = functions.partition_point(|function| function.0 <= at);
        before > 0 && at < functions[before - 1].1
    };
    let mut ends = marks.iter().rev().filter(|mark| mark.tag == Tag::CallEnd).take_while(|mark| mark.start > *later);
    ends.find(|mark| !is_own(mark.start)).map(|mark| (*from, mark.end))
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
