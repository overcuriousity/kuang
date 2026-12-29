//! Makes a conversation small enough for the model: what of it is summarised, and how the rest is shortened.

use std::borrow::Cow;
use std::ops::Range;

use serde_json::{Value, json};

use crate::engine::asks_to_go_on;
use crate::engine::prompt::{is_report, summary_text};
pub use crate::llm::estimate;
use crate::llm::{UNSEEN, estimate_message, text_of};
use crate::store::{ImageRef, Message, Role, Summary, View};
use crate::tools::path::without_headings;
use crate::tools::{original_length, shorten};

const LEFT_OUT: &str = "[tool output left out to save space]";

/// Of a conversation, the newest.
const MOST_IMAGES: usize = 4;
const TOO_OLD: &str = "no longer shown";
const NO_SPACE: &str = "left out to save space";

const OPEN: &str = "<outside source=\"";
const CLOSE: &str = "</outside>";
const BLANK_LINE: &str = "\n\n";
/// Of what `shorten` puts in the place of a middle.
const NOTICE_END: &str = " characters left out …]\n";

/// In tokens. Less than this says too little to be of use, so it can stay over a budget that is smaller still.
const SMALLEST: u32 = 64;
/// In tokens, what a notice of left out characters takes at most.
const NOTICE: u32 = 16;

/// Decides which images a request has. The others are only named. `sees` says whether the model does.
pub(super) fn choose_images(messages: &mut [Message], sees: bool) {
    let images = messages.iter_mut().rev().flat_map(|message| message.images.iter_mut().rev());
    for (newer, image) in images.enumerate() {
        if !sees {
            image.view = View::Left(UNSEEN.into());
        } else if newer >= MOST_IMAGES {
            image.view = View::Left(TOO_OLD.into());
        }
    }
}

/// How many messages a summary can replace: all but the last `keep_recent` and those of `run`, the one under way. The
/// first message after them is one of the user, so that no call is parted from its result, and no correction from the
/// answer that it is about.
pub(super) fn cut(messages: &[Message], keep_recent: usize, run: Option<i64>) -> usize {
    let earlier = run.map_or(messages.len(), |run| messages.iter().take_while(|m| m.run_id < run).count());
    let end = earlier.min(messages.len().saturating_sub(keep_recent));
    match messages.get(..=end) {
        Some(messages) => {
            let begins = |m: &Message| m.role == Role::User && !m.correction;
            messages.iter().rposition(begins).unwrap_or(0)
        }
        None => end,
    }
}

/// What the compaction prompt is given to summarise, within `room` tokens.
pub(super) fn history(prior: Option<&Summary>, messages: &[Message], room: u32) -> String {
    let prior = prior.map(summary_text).map(|text| {
        let text = shortened_content(&text, room / 2).unwrap_or(text);
        format!("[PRIOR SUMMARY]\n{text}\n\n")
    });
    let mut parts = vec![format!("{}[NEW MESSAGES]", prior.unwrap_or_default())];
    // For the word before each message and the brackets around each call.
    let frames = messages.iter().map(|m| 6 * (1 + m.tool_calls.len())).sum::<usize>();
    let taken = estimate(&parts[0]).saturating_add(u32::try_from(frames).unwrap_or(u32::MAX));
    // Other hidden messages are the server's own and say nothing about the conversation.
    let told = messages.iter().filter(|m| !m.hidden || is_report(&m.content)).cloned();
    let told = told.map(|message| {
        let content = text_of(&message, true).into_owned();
        Message { content, images: Vec::new(), ..message }
    });
    for message in fit(told.collect(), room.saturating_sub(taken)) {
        let speaker = match message.role {
            Role::User if message.hidden => "REPORT",
            Role::User => "USER",
            Role::Assistant => "ASSISTANT",
            Role::Tool => "TOOL",
        };
        let mut part = format!("\n{speaker}: {}", message.content);
        for call in &message.tool_calls {
            part.push_str(&format!("\n[called {} {}]", call.name, call.arguments));
        }
        parts.push(part);
    }
    without_middle(parts, room)
}

/// `fit` keeps a little of every message, which is still too much when there are very many. Whole messages go then, so
/// that no mark around outside content is lost.
fn without_middle(mut parts: Vec<String>, room: u32) -> String {
    let limit = room as usize * 3;
    let mut length: usize = parts.iter().map(String::len).sum();
    if length > limit {
        let notice = |count: usize| format!("\n[… {count} messages left out …]");
        length += notice(parts.len()).len();
        // The first part holds the summary before, so it stays; a third of the rest is from the start.
        let mut from = parts.len().div_ceil(3);
        let mut to = from;
        while length > limit && to - from < parts.len() - 1 {
            if (from - 1) * 2 > parts.len() - to {
                from -= 1;
                length -= parts[from].len();
            } else {
                length -= parts[to].len();
                to += 1;
            }
        }
        parts.splice(from..to, [notice(to - from)]);
    }
    parts.concat()
}

/// Shortens until the estimate is within `budget` or nothing is left to shorten; never drops or reorders.
pub fn fit(mut messages: Vec<Message>, budget: u32) -> Vec<Message> {
    let budget = u64::from(budget);
    let mut total: u64 = messages.iter().map(size).sum();

    // A result the model has not answered yet is kept in part, or it would only ask for it again.
    // An answer that was cut off does not count.
    let cut_off = |index: usize| messages.get(index + 1).is_some_and(|m| m.hidden && asks_to_go_on(&m.content));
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
    for (_, message) in messages.iter_mut().enumerate().filter(|(index, _)| Some(*index) != newest) {
        leave_images(message, &mut total, budget);
    }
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
        leave_images(message, &mut total, budget);
        let room = budget.saturating_sub(total - size(message));
        *message = shortened_message(message, u32::try_from(room).unwrap_or(u32::MAX).max(SMALLEST));
    }
    messages
}

/// Until `total` is within `budget`, the oldest first.
fn leave_images(message: &mut Message, total: &mut u64, budget: u64) {
    let is_shown = |image: &ImageRef| !matches!(image.view, View::Left(_));
    while *total > budget
        && let Some(at) = message.images.iter().position(is_shown)
    {
        let before = size(message);
        message.images[at].view = View::Left(NO_SPACE.into());
        *total = *total - before + size(message);
    }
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

/// A piece of a message: a text, or outside content with its marks. A text has none.
struct Piece<'a> {
    open: &'a str,
    inner: &'a str,
    close: &'a str,
}

impl Piece<'_> {
    fn marks(&self) -> u32 {
        estimate(self.open).saturating_add(estimate(self.close))
    }

    fn length(&self) -> usize {
        [self.open, self.inner, self.close].iter().fold(0, |sum, text| original_length(text).saturating_add(sum))
    }
}

/// Outside content keeps its marks or goes with them, or it could no longer be told apart. Every piece is shortened on
/// its own, so that nothing from outside ends up in the text around it.
pub(crate) fn shortened_content(content: &str, cap: u32) -> Option<String> {
    if estimate(content) <= cap {
        return None;
    }
    let mut pieces = pieces(content);
    let gap = gap(&pieces, cap);
    let left_out: usize = pieces[gap.clone()].iter().map(Piece::length).fold(0, usize::saturating_add);
    // As `shorten` writes it, so that a later cut counts it in.
    let notice = format!("\n[… {left_out} characters left out …]\n");
    if !gap.is_empty() {
        pieces.splice(gap.clone(), [Piece { open: "", inner: &notice, close: "" }]);
    }

    let marks = pieces.iter().map(Piece::marks).fold(0, u32::saturating_add);
    let mut room = cap.saturating_sub(marks);
    let mut inners: Vec<Cow<'_, str>> = pieces.iter().map(|piece| Cow::Borrowed(piece.inner)).collect();
    if !gap.is_empty() {
        room = room.saturating_sub(estimate(&notice));
    }
    let mut open: Vec<usize> = (0..pieces.len()).filter(|index| gap.is_empty() || *index != gap.start).collect();
    // The same for each, and what the small ones do not need for the others.
    open.sort_by_key(|index| pieces[*index].inner.len());
    for (done, index) in open.iter().enumerate() {
        let share = room / u32::try_from(open.len() - done).unwrap_or(u32::MAX);
        if let Some(short) = shortened(pieces[*index].inner, share) {
            inners[*index] = Cow::Owned(short);
        }
        room = room.saturating_sub(estimate(&inners[*index]));
    }
    let short: String =
        pieces.iter().zip(&inners).flat_map(|(piece, inner)| [piece.open, inner.as_ref(), piece.close]).collect();
    Some(short).filter(|short| short.len() < content.len())
}

/// Which pieces in the middle go as a whole, because even cut to `NOTICE` they would not all fit. The first and the
/// last one always stay.
fn gap(pieces: &[Piece<'_>], cap: u32) -> Range<usize> {
    let least = |piece: &Piece<'_>| piece.marks().saturating_add(estimate(piece.inner).min(NOTICE));
    let mut needed = pieces.iter().map(least).fold(0, u32::saturating_add);
    let middle = pieces.len() / 2;
    let (mut from, mut to) = (middle, middle);
    while needed > cap && to - from + 2 < pieces.len() {
        if from == to {
            needed = needed.saturating_add(NOTICE);
        }
        let gone = if from + to >= pieces.len() {
            from -= 1;
            from
        } else {
            to += 1;
            to - 1
        };
        needed = needed.saturating_sub(least(&pieces[gone]));
    }
    from..to
}

/// The first opening mark counts, because those after it may be part of the content. Its end is certain: `marked` lets
/// no closing mark stand in the content.
fn pieces(content: &str) -> Vec<Piece<'_>> {
    let mut pieces = Vec::new();
    let mut rest = content;
    while let Some((before, open, inner, after)) = parted(rest) {
        if !before.is_empty() {
            pieces.push(Piece { open: "", inner: before, close: "" });
        }
        pieces.push(Piece { open, inner, close: CLOSE });
        rest = after;
    }
    if !rest.is_empty() {
        pieces.push(Piece { open: "", inner: rest, close: "" });
    }
    pieces
}

/// Whether there is outside content in a text that has no unmarked `<outside` in it.
pub(crate) fn has_marks(text: &str) -> bool {
    parted(text).is_some()
}

/// What is before the first outside content, its opening mark with the line break before it, what is in it, and what
/// comes after its closing mark.
fn parted(content: &str) -> Option<(&str, &str, &str, &str)> {
    let (at, start) = content.match_indices(OPEN).find_map(|(at, _)| {
        let name = at + OPEN.len();
        let end = name + content[name..].find('"')?;
        content[end..].starts_with("\">").then_some((at, end + 2))
    })?;
    let end = start + content[start..].find(CLOSE)?;
    let before = &content[..at];
    let before = before.strip_suffix(BLANK_LINE).or_else(|| before.strip_suffix('\n')).unwrap_or(before);
    Some((before, &content[before.len()..start], &content[start..end], &content[end + CLOSE.len()..]))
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
        // What was in the middle of a line can begin one behind the notice.
        let short = match short.split_once(NOTICE_END) {
            Some((before, tail)) => format!("{before}{NOTICE_END}{}", without_headings(tail)),
            None => short,
        };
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

#[cfg(test)]
mod tests {
    use time::OffsetDateTime;

    use super::*;
    use crate::tools::path::marked;

    #[test]
    fn no_cut_parts_a_correction_from_the_answer_that_it_is_about() {
        let message = |role, content: &str, hidden| Message {
            role,
            hidden,
            ..crate::engine::compact::question(content.to_owned())
        };
        let messages = [
            message(Role::User, "Wake me.", false),
            message(Role::Assistant, "I will.", false),
            message(Role::User, "At nine.", false),
            message(Role::Assistant, "It is set.", false),
            Message { correction: true, ..message(Role::User, "Nothing was set.", true) },
            message(Role::Assistant, "It is not set.", false),
        ];
        assert_eq!((0..6).map(|keep| cut(&messages, keep, None)).collect::<Vec<_>>(), [6, 2, 2, 2, 2, 0]);
    }

    #[test]
    fn a_history_of_very_many_messages_fits_and_keeps_every_mark_in_pairs() {
        let message = |number: usize| Message {
            id: 0,
            thread_id: 0,
            run_id: 0,
            role: if number.is_multiple_of(2) { Role::User } else { Role::Tool },
            content: format!("number {number}\n\n{}", marked("attachment", &"x".repeat(500))),
            tool_calls: Vec::new(),
            call_id: None,
            hidden: false,
            outside: true,
            correction: false,
            images: Vec::new(),
            created_at: OffsetDateTime::UNIX_EPOCH,
        };
        let messages: Vec<Message> = (0..200).map(message).collect();
        let prior = Summary { content: "y".repeat(9000), outside: true };
        for room in (300..9000).step_by(41) {
            let text = history(Some(&prior), &messages, room);
            assert!(estimate(&text) <= room, "{room}: {}", estimate(&text));
            assert!(estimate(&text) + 200 > room, "{room}: {}", estimate(&text));
            let mut open = false;
            for (at, _) in text.match_indices("outside") {
                let (opens, closes) = (text[..at].ends_with('<'), text[..at].ends_with("</"));
                assert!(opens != open && closes == open || !(opens || closes), "{room}: {text}");
                open = if opens || closes { opens } else { open };
            }
            assert!(!open && text.starts_with("[PRIOR SUMMARY]\n<outside source=\"summary\">y"), "{room}: {text}");
            if room > 1000 {
                assert!(text.contains("\nUSER: number 0\n") && text.contains("\nTOOL: number 199\n"), "{room}: {text}");
            }
        }
    }
}
