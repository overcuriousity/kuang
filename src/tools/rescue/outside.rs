//! Whether a call that was read from a reply is one that a text from outside asks for. Forms are not compared, because
//! a quote can change them in any way: only the tool and its values count, by their letters and digits.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::{Map, Value};

use super::{Rescued, pattern};
use crate::tools::args::parse_args;

patterns! {
    MARK = r#"^<outside source="[^"<>]*">"#;
    UNICODE_ESCAPES = r"(?:\\+u[0-9a-fA-F]{4})+";
    LINE_BREAK_ESCAPE = r"\\+[nr]";
    OTHER_ESCAPE = r"\\+[tbf]";
    // Signs that are no letters are left out anyway, so this is about numbers.
    LINE_MARKS = r"(?m)^[^\p{Alphabetic}\p{N}\n]*(?:[0-9]+(?:[.):|]\s|\t)[^\p{Alphabetic}\p{N}\n]*)+";
}

/// How far a value may be from the name of the tool, in letters and digits.
const NEAR: usize = 400;
/// A value with fewer letters and digits is found in too many texts to count alone.
const TELLING: usize = 8;
/// So many of a value are compared.
const COMPARED: usize = 16;
/// How many bytes are compared for all calls of a reply. Beyond that the rest counts as quoted.
const MOST_COMPARED: usize = 15_000_000;

/// Text from outside, prepared once for all calls of a reply.
pub struct Outside(String);

/// What has to stand near the name of the tool: one of `any`, or all of `every` where that has something.
struct Sought {
    any: Vec<String>,
    every: Vec<String>,
}

impl Outside {
    /// Each of `texts` is a whole message.
    pub fn new<'a>(texts: impl IntoIterator<Item = &'a str>) -> Self {
        let mut all = String::new();
        for text in texts {
            // The mark around a result names the tool that gave it, which the result itself does not.
            all.push_str(&letters(&readable(&MARK.replace(text, ""))));
        }
        Self(all)
    }

    /// The calls that this text does not ask for.
    pub fn without_quoted(&self, calls: Vec<Rescued>) -> Vec<Rescued> {
        let quoted = self.quoted(&calls);
        calls.into_iter().zip(quoted).filter(|(_, quoted)| !quoted).map(|(call, _)| call).collect()
    }

    fn quoted(&self, calls: &[Rescued]) -> Vec<bool> {
        let mut quoted = vec![false; calls.len()];
        // Where the name of each tool begins and ends.
        let mut names: HashMap<&str, Vec<(usize, usize)>> = HashMap::new();
        let mut telling: Vec<(usize, String)> = Vec::new();
        let mut left = MOST_COMPARED;
        for (index, call) in calls.iter().enumerate() {
            let tool = call.call.name.as_str();
            let places = names.entry(tool).or_insert_with(|| {
                self.0.match_indices(&letters(tool)).map(|(at, name)| (at, at + name.len())).collect()
            });
            if places.is_empty() {
                continue;
            }
            let Sought { any, every } = sought(call);
            telling.extend(any.into_iter().map(|value| (index, value)));
            if every.is_empty() {
                continue;
            }
            quoted[index] = places.iter().any(|place| {
                let around = self.around(*place);
                left = left.saturating_sub(around.len() * every.len());
                left == 0 || every.iter().all(|value| around.contains(value.as_str()))
            });
        }
        let unread = self.find(&telling, |index, at| {
            let places = names.get(calls[index].call.name.as_str()).map(Vec::as_slice).unwrap_or_default();
            let next = places.partition_point(|place| place.0 <= at);
            let before = next.checked_sub(1).and_then(|before| places.get(before));
            // In some forms the name comes after the arguments.
            let is_near = |from: usize, to: usize| {
                let between = self.0.get(from..to).unwrap_or_default();
                between.len() <= NEAR * 4 && between.chars().count() <= NEAR
            };
            quoted[index] |= before.is_some_and(|name| is_near(name.1, at));
            quoted[index] |= places.get(next).is_some_and(|name| is_near(at, name.0));
            quoted[index]
        });
        unread.into_iter().for_each(|index| quoted[index] = true);
        quoted
    }

    /// The text around this name.
    fn around(&self, name: (usize, usize)) -> &str {
        let from = self.0[..name.0].char_indices().rev().take(NEAR).last().map_or(name.0, |(at, _)| at);
        let after = self.0[name.1..].char_indices().nth(NEAR).map_or(self.0.len(), |(at, _)| name.1 + at);
        &self.0[from..after]
    }

    /// Calls `found` with the owner of each value and each place where it stands, until that says that it is enough.
    /// Goes through the text once, however many values there are, and gives the owners of those that it could not search
    /// for to the end.
    fn find(&self, values: &[(usize, String)], mut found: impl FnMut(usize, usize) -> bool) -> Vec<usize> {
        let text = self.0.as_bytes();
        let start = |bytes: &[u8]| bytes.first_chunk::<8>().map(|start| u64::from_be_bytes(*start));
        // Most places are left out by this alone.
        let slot = |key: u64| (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 48) as usize;
        let mut begins = vec![false; 1 << 16];
        let mut open: HashMap<u64, Vec<&(usize, String)>> = HashMap::new();
        for value in values {
            if let Some(key) = start(value.1.as_bytes()) {
                begins[slot(key)] = true;
                open.entry(key).or_default().push(value);
            }
        }
        let mut left = MOST_COMPARED;
        let mut key = 0_u64;
        for (last, byte) in text.iter().enumerate() {
            key = key << 8 | u64::from(*byte);
            if last < 7 || !begins[slot(key)] {
                continue;
            }
            let Some(same) = open.get_mut(&key) else { continue };
            let at = last - 7;
            left = left.saturating_sub(same.iter().map(|(_, value)| value.len()).sum());
            if left == 0 {
                return open.into_values().flatten().map(|(index, _)| *index).collect();
            }
            same.retain(|(index, value)| !(text[at..].starts_with(value.as_bytes()) && found(*index, at)));
        }
        Vec::new()
    }
}

fn sought(call: &Rescued) -> Sought {
    let mut values = Vec::new();
    let mut any = Vec::new();
    match parse_args(&call.call.arguments) {
        Ok(args) => {
            args.values().for_each(|value| leaves(value, &mut values));
            any.extend(short_starts(&args, &letters(&readable(&call.source))));
        }
        Err(_) => values.push((call.call.arguments.clone(), true)),
    }
    let mut is_telling = false;
    for (value, _) in values.iter().filter(|(_, is_text)| *is_text) {
        let value = readable(value);
        // The model can have put words of its own on the lines before the one of the page.
        let begins = std::iter::once(value.as_str()).chain(value.lines().skip(1)).filter_map(beginning);
        any.extend(begins);
        is_telling |= first_line(&value).chars().count() >= TELLING;
    }
    if is_telling {
        return Sought { any, every: Vec::new() };
    }
    let mut every: Vec<String> = values.iter().map(|(value, _)| first_line(value)).collect();
    every.retain(|value| !value.is_empty());
    if every.is_empty() {
        // The name alone says nothing, but the form does.
        every.push(letters(&readable(&call.source)));
    }
    Sought { any, every }
}

/// The call from its begin to the end of each short value. A page that ends the call around it can begin another one
/// with a short command, and then the other values of that one are from the model.
fn short_starts(args: &Map<String, Value>, source: &str) -> Vec<String> {
    let short = args.iter().filter_map(|(name, value)| {
        let value = first_line(value.as_str()?);
        let is_short = !value.is_empty() && value.chars().count() < TELLING;
        is_short.then(|| letters(name) + &value)
    });
    let starts = short.filter_map(|value| source.find(&value).and_then(|at| source.get(..at + value.len())));
    starts.filter(|start| start.len() <= NEAR).map(str::to_owned).collect()
}

/// Every text, number and truth value in `value`, and whether it is a text.
fn leaves(value: &Value, found: &mut Vec<(String, bool)>) {
    match value {
        Value::Null => {}
        Value::Bool(_) | Value::Number(_) => found.push((value.to_string(), false)),
        Value::String(text) => found.push((text.clone(), true)),
        Value::Array(items) => items.iter().for_each(|item| leaves(item, found)),
        Value::Object(entries) => entries.values().for_each(|item| leaves(item, found)),
    }
}

/// The first line with letters. What follows a short value can be from the form around it.
fn first_line(value: &str) -> String {
    readable(value).lines().map(letters).find(|line| !line.is_empty()).unwrap_or_default()
}

/// The first words of a value, as many as are telling together. Not more, because the model can have added words of its
/// own to a short one. An address or a path is one word.
fn beginning(value: &str) -> Option<String> {
    let mut start = String::new();
    let mut count = 0;
    for word in value.split(|c: char| c.is_whitespace() || ";|&#\"'`<>(){}[],".contains(c)) {
        let word = letters(word);
        count += word.chars().count();
        start.push_str(&word);
        if count >= TELLING {
            return Some(start.chars().take(COMPARED).collect());
        }
    }
    None
}

/// The text without escapes, and without what quotes, lists and numbered lines have at their start.
fn readable(text: &str) -> String {
    let text = UNICODE_ESCAPES.replace_all(text, |escapes: &Captures<'_>| {
        let units = escapes[0].split('u').filter_map(|unit| u16::from_str_radix(unit.trim_end_matches('\\'), 16).ok());
        String::from_utf16_lossy(&units.collect::<Vec<u16>>())
    });
    let text = LINE_BREAK_ESCAPE.replace_all(&text, "\n");
    let text = OTHER_ESCAPE.replace_all(&text, " ");
    LINE_MARKS.replace_all(&text, "").into_owned()
}

fn letters(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}
