//! Makes a conversation small enough for the model: what of it is summarised, and how the rest is shortened.

use serde_json::{Value, json};

use crate::engine::prompt::summary_text;
pub use crate::llm::estimate;
use crate::llm::estimate_message;
use crate::store::{Message, Role, Summary};
use crate::tools::shorten;

const LEFT_OUT: &str = "[tool output left out to save space]";

const CLOSE: &str = "</outside>";

/// In tokens. Less than this says too little to be of use, so it can stay over a budget that is smaller still.
const SMALLEST: u32 = 64;

/// How many messages a summary can replace: all but the last `keep_recent` and those of `run`, the one under way. The
/// first message after them is one of the user, so that no call is parted from its result.
pub(super) fn cut(messages: &[Message], keep_recent: usize, run: Option<i64>) -> usize {
    let earlier = run.map_or(messages.len(), |run| messages.iter().take_while(|m| m.run_id < run).count());
    let end = earlier.min(messages.len().saturating_sub(keep_recent));
    match messages.get(..=end) {
        Some(messages) => messages.iter().rposition(|m| m.role == Role::User).unwrap_or(0),
        None => end,
    }
}

/// What the compaction prompt is given to summarise, within `room` tokens.
pub(super) fn history(prior: Option<&Summary>, messages: &[Message], room: u32) -> String {
    let prior = prior.map(|s| format!("[PRIOR SUMMARY]\n{}\n\n", summary_text(s))).unwrap_or_default();
    let mut text = format!("{prior}[NEW MESSAGES]");
    // For the word before each message and the brackets around each call.
    let frames = messages.iter().map(|m| 6 * (1 + m.tool_calls.len())).sum::<usize>();
    let taken = estimate(&text).saturating_add(u32::try_from(frames).unwrap_or(u32::MAX));
    // Hidden messages are the server's own and say nothing about the conversation.
    let told = messages.iter().filter(|m| !m.hidden).cloned().collect();
    for message in fit(told, room.saturating_sub(taken)) {
        let speaker = match message.role {
            Role::User => "USER",
            Role::Assistant => "ASSISTANT",
            Role::Tool => "TOOL",
        };
        text.push_str(&format!("\n{speaker}: {}", message.content));
        for call in &message.tool_calls {
            text.push_str(&format!("\n[called {} {}]", call.name, call.arguments));
        }
    }
    // `fit` keeps a little of every message, which is still too much when there are very many.
    shortened(&text, room).unwrap_or(text)
}

/// Shortens until the estimate is within `budget` or nothing is left to shorten; never drops or reorders.
pub fn fit(mut messages: Vec<Message>, budget: u32) -> Vec<Message> {
    let budget = u64::from(budget);
    let mut total: u64 = messages.iter().map(size).sum();

    // A result the model has not answered yet is kept in part, or it would only ask for it again.
    // An answer with a hidden message after it was cut off, so it does not count.
    let cut_off = |index: usize| messages.get(index + 1).is_some_and(|m| m.role == Role::User && m.hidden);
    let mut answers = messages.iter().enumerate().rev().filter(|(_, m)| m.role == Role::Assistant);
    let answered = answers.find(|(index, _)| !cut_off(*index)).map_or(0, |(index, _)| index);
    for message in messages.iter_mut().take(answered).filter(|m| m.role == Role::Tool) {
        if total <= budget {
            return messages;
        }
        if estimate(&message.content) > estimate(LEFT_OUT) {
            let before = size(message);
            LEFT_OUT.clone_into(&mut message.content);
            total = total - before + size(message);
        }
    }

    let newest = messages.iter().rposition(|m| m.role == Role::User && !m.hidden);
    // Every round starts from these, so that a notice counts all that is gone and no cut is made of a cut.
    let original = messages.clone();
    let mut cap = u32::try_from(budget / 2).unwrap_or(u32::MAX).max(SMALLEST);
    loop {
        for (index, (message, original)) in messages.iter_mut().zip(&original).enumerate() {
            if total <= budget {
                return messages;
            }
            if Some(index) != newest {
                let before = size(message);
                *message = shortened_message(original, cap);
                total = total - before + size(message);
            }
        }
        if cap == SMALLEST {
            break;
        }
        cap = (cap / 2).max(SMALLEST);
    }

    if total > budget
        && let Some(message) = newest.and_then(|index| messages.get_mut(index))
    {
        let room = budget.saturating_sub(total - size(message));
        *message = shortened_message(message, u32::try_from(room).unwrap_or(u32::MAX).max(SMALLEST));
    }
    messages
}

fn size(message: &Message) -> u64 {
    u64::from(estimate_message(message))
}

fn shortened_message(original: &Message, cap: u32) -> Message {
    let mut message = original.clone();
    if estimate_message(&message) <= cap {
        return message;
    }
    let parts = u32::try_from(message.tool_calls.len()).unwrap_or(u32::MAX);
    let parts = parts.saturating_add(u32::from(!message.content.is_empty())).max(1);
    let cap = (cap / parts).max(SMALLEST);
    if let Some(content) = shortened_content(&message.content, cap) {
        message.content = content;
    }
    for call in &mut message.tool_calls {
        if let Some(arguments) = shortened_arguments(&call.arguments, cap) {
            call.arguments = arguments;
        }
    }
    message
}

/// The marks around outside content are kept whole, or it could no longer be told apart.
fn shortened_content(content: &str, cap: u32) -> Option<String> {
    let wrapped =
        content.strip_suffix(CLOSE).filter(|_| content.starts_with("<outside ")).and_then(|rest| rest.split_once('>'));
    let Some((open, inner)) = wrapped else { return shortened(content, cap) };
    let marks = estimate(open).saturating_add(estimate(CLOSE)).saturating_add(1);
    shortened(inner, cap.saturating_sub(marks)).map(|inner| format!("{open}>{inner}{CLOSE}"))
}

/// `None` when the text is within `cap` already or cannot be made smaller.
fn shortened(text: &str, cap: u32) -> Option<String> {
    if estimate(text) <= cap {
        return None;
    }
    // The limit of `shorten` is in characters, the estimate in bytes.
    let bytes = u64::from(cap) * 3;
    let mut chars = usize::try_from(text.chars().count() as u64 * bytes / text.len() as u64).unwrap_or(usize::MAX);
    loop {
        let short = shorten(text, chars);
        if estimate(&short) <= cap || chars == 0 {
            return Some(short).filter(|short| short.len() < text.len());
        }
        chars = chars * 3 / 4;
    }
}

/// Long strings are cut inside the JSON, so that the call stays readable to the model server.
fn shortened_arguments(arguments: &str, cap: u32) -> Option<String> {
    if estimate(arguments) <= cap {
        return None;
    }
    let mut short = None;
    if let Ok(value @ Value::Object(_)) = serde_json::from_str::<Value>(arguments) {
        let mut string_cap = cap;
        while string_cap >= SMALLEST / 4 && short.is_none() {
            let mut value = value.clone();
            shorten_strings(&mut value, string_cap);
            short = Some(value.to_string()).filter(|text| estimate(text) <= cap);
            string_cap /= 2;
        }
    }
    let short = short.unwrap_or_else(|| json!({"left_out": "to save space"}).to_string());
    Some(short).filter(|short| short.len() < arguments.len())
}

fn shorten_strings(value: &mut Value, cap: u32) {
    match value {
        Value::String(text) => {
            if let Some(short) = shortened(text, cap) {
                *text = short;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| shorten_strings(item, cap)),
        Value::Object(entries) => entries.values_mut().for_each(|item| shorten_strings(item, cap)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}
