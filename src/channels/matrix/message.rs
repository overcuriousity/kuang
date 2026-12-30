//! What a message in Matrix says.

use std::sync::LazyLock;
use std::time::Duration;

use matrix_sdk::deserialized_responses::TimelineEvent;
use matrix_sdk::ruma::events::room::message::sanitize::remove_plain_reply_fallback;
use matrix_sdk::ruma::events::room::message::{MessageType, OriginalSyncRoomMessageEvent, Relation};
use matrix_sdk::ruma::events::{AnySyncMessageLikeEvent, AnySyncTimelineEvent, SyncMessageLikeEvent};
use matrix_sdk::ruma::matrix_uri::MatrixId;
use matrix_sdk::ruma::{EventId, MatrixToUri, MatrixUri, RoomId, UInt, UserId};
use regex::Regex;
use serde_json::Value;

use super::media::media;
use crate::channels::Reaction;

/// Where a recording has its length a second time.
const AUDIO: &str = "org.matrix.msc1767.audio";

/// The relation is not encrypted. What is changed is not answered, so its key is of no interest.
pub(super) fn is_edit(event: &TimelineEvent) -> bool {
    let content = event.raw().get_field::<Value>("content").ok().flatten();
    content.is_some_and(|content| content["m.relates_to"]["rel_type"] == "m.replace")
}

/// A message of somebody that cannot be read.
pub(super) struct Odd;

/// A message of somebody, whatever it holds. Nothing for what is changed, deleted or no message.
pub(super) fn message(room: &RoomId, event: &TimelineEvent) -> Result<Option<OriginalSyncRoomMessageEvent>, Odd> {
    let read = match event.raw().deserialize() {
        Ok(read) => read,
        Err(error) => {
            let id = event.event_id();
            tracing::debug!(%room, event = ?id, %error, "an event in Matrix cannot be read as it is");
            let kind = event.raw().get_field::<String>("type").ok().flatten();
            if kind.as_deref() != Some("m.room.message") || is_edit(event) {
                return Ok(None);
            }
            without_details(event).map_err(|error| {
                tracing::debug!(%room, event = ?id, %error, "it cannot be read without its details either");
                Odd
            })?
        }
    };
    let AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(SyncMessageLikeEvent::Original(
        message,
    ))) = read
    else {
        return Ok(None);
    };
    Ok(Some(message).filter(|message| !matches!(message.content.relates_to, Some(Relation::Replacement(_)))))
}

/// What a thumb says that somebody has put at a message, or that something of theirs is gone, which can have been one.
pub(super) fn reaction(event: &TimelineEvent) -> Option<Reaction> {
    let event: Value = event.raw().deserialize_as_unchecked().ok()?;
    let (content, text) = (&event["content"], |value: &Value| value.as_str().map(str::to_owned));
    match event["type"].as_str()? {
        "m.reaction" => {
            let of = &content["m.relates_to"];
            let up = Reaction::thumb(of["key"].as_str().filter(|_| of["rel_type"] == "m.annotation")?)?;
            Some(Reaction::Given { to: text(&of["event_id"])?, up })
        }
        // It stands beside the content in rooms before version 11.
        "m.room.redaction" => {
            Some(Reaction::Undone { event: text(&content["redacts"]).or_else(|| text(&event["redacts"]))? })
        }
        _ => None,
    }
}

/// Some clients write numbers that the specification does not allow, such as a fraction of a millisecond, and with
/// encryption no server refuses them. Of the details of a file, only what Kuang uses is kept, and only if it makes sense.
fn without_details(event: &TimelineEvent) -> serde_json::Result<AnySyncTimelineEvent> {
    let mut event: Value = event.raw().deserialize_as_unchecked()?;
    if let Some(content) = event["content"].as_object_mut() {
        let details = content.remove("info").unwrap_or_default();
        let audio = content.remove(AUDIO).unwrap_or_default();
        let duration = whole(&details["duration"]).or_else(|| whole(&audio["duration"]));
        let known = [
            ("mimetype", details["mimetype"].as_str().map(Value::from)),
            ("size", whole(&details["size"])),
            ("duration", duration),
        ];
        let known = known.into_iter().filter_map(|(name, value)| Some((name.to_owned(), value?)));
        content.insert("info".to_owned(), Value::Object(known.collect()));
    }
    serde_json::from_value(event)
}

/// Nothing for what is no number, negative or larger than Matrix allows.
fn whole(number: &Value) -> Option<Value> {
    let whole = Duration::try_from_secs_f64(number.as_f64()?).ok()?.as_secs();
    UInt::try_from(whole).ok().map(|whole| Value::from(u64::from(whole)))
}

/// Whether a message that cannot be read says that it is for this person.
pub(super) fn is_odd_mention(event: &TimelineEvent, person: &UserId) -> bool {
    let content = event.raw().get_field::<Value>("content").ok().flatten().unwrap_or_default();
    let mentioned = content["m.mentions"]["user_ids"].as_array();
    mentioned.is_some_and(|all| all.iter().any(|one| one == person.as_str()))
        || content["formatted_body"].as_str().is_some_and(|html| is_linked(html, person))
}

/// What a person has written, also beside a file. A notice is what a program writes, which must not be answered.
pub(super) fn text(message: &OriginalSyncRoomMessageEvent) -> &str {
    let body = match &message.content.msgtype {
        MessageType::Text(content) => Some(content.body.as_str()),
        MessageType::Emote(content) => Some(content.body.as_str()),
        MessageType::Image(content) => content.caption(),
        MessageType::File(content) => content.caption(),
        MessageType::Audio(content) => content.caption(),
        MessageType::Video(content) => content.caption(),
        _ => None,
    };
    without_quote(message, body.unwrap_or_default())
}

/// Old clients put what they answer before the text, for those that cannot look it up.
pub(super) fn without_quote<'a>(message: &OriginalSyncRoomMessageEvent, body: &'a str) -> &'a str {
    let is_answer = matches!(message.content.relates_to, Some(Relation::Reply(_) | Relation::Thread(_)));
    if is_answer { remove_plain_reply_fallback(body) } else { body }.trim()
}

/// What stands before the text, if it is certain that the client has put it there.
pub(super) fn quote_in(message: &OriginalSyncRoomMessageEvent) -> Option<String> {
    let body = message.content.body();
    if without_quote(message, body) == body.trim() {
        return None;
    }
    let mut lines = body.lines().map_while(|line| line.strip_prefix("> "));
    let (_, first) = lines.next()?.trim_start_matches("* ").split_once('>')?;
    let quote = std::iter::once(first.trim_start()).chain(lines).collect::<Vec<_>>().join("\n");
    Some(quote.trim().to_owned()).filter(|quote| !quote.is_empty())
}

/// A client that knows `m.mentions` says all in it. Others only make a link of the name.
pub(super) fn is_mentioned(message: &OriginalSyncRoomMessageEvent, kuang: &UserId) -> bool {
    if let Some(mentions) = &message.content.mentions {
        return mentions.user_ids.contains(kuang);
    }
    let formatted = match &message.content.msgtype {
        MessageType::Text(content) => content.formatted.as_ref(),
        MessageType::Emote(content) => content.formatted.as_ref(),
        MessageType::Image(content) => content.formatted_caption(),
        MessageType::File(content) => content.formatted_caption(),
        MessageType::Audio(content) => content.formatted_caption(),
        MessageType::Video(content) => content.formatted_caption(),
        _ => None,
    };
    formatted.is_some_and(|formatted| is_linked(&formatted.body, kuang))
}

/// Whether the HTML has a link to the person outside of all that is quoted.
fn is_linked(html: &str, person: &UserId) -> bool {
    #[expect(clippy::expect_used, reason = "the pattern is a constant that a test uses")]
    static LINK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?is)^a\s(?:.*\s)?href\s*=\s*(?:"([^"]*)"|'([^']*)')"#).expect("the pattern is valid")
    });
    let mut quotes = 0_usize;
    for tag in html.split('<').skip(1).filter_map(|rest| Some(rest.split_once('>')?.0)) {
        match tag.split_whitespace().next().unwrap_or_default().to_ascii_lowercase().as_str() {
            "blockquote" | "mx-reply" => quotes += 1,
            "/blockquote" | "/mx-reply" => quotes = quotes.saturating_sub(1),
            "a" if quotes == 0 => {
                let Some(link) = LINK.captures(tag).and_then(|found| found.get(1).or(found.get(2))) else { continue };
                let link = html_escape::decode_html_entities(link.as_str());
                let id = MatrixToUri::parse(&link).map(|uri| uri.id().clone());
                let id = id.or_else(|_| MatrixUri::parse(&link).map(|uri| uri.id().clone()));
                if matches!(id, Ok(MatrixId::User(id)) if id == person) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// By MSC2723, which was never finished. Element does not say it.
pub(super) fn is_forwarded(event: &TimelineEvent) -> bool {
    let content = event.raw().get_field::<serde_json::Map<String, Value>>("content");
    content.ok().flatten().is_some_and(|content| content.keys().any(|key| key.ends_with(".forwarded")))
}

pub(super) fn is_empty(message: &OriginalSyncRoomMessageEvent) -> bool {
    text(message).is_empty() && media(&message.content.msgtype).is_none()
}

/// Which message this one answers. In a thread, every message names one for clients that know no threads.
pub(super) fn replied(message: &OriginalSyncRoomMessageEvent) -> Option<&EventId> {
    match message.content.relates_to.as_ref()? {
        Relation::Reply(reply) => Some(&reply.in_reply_to.event_id),
        Relation::Thread(thread) if !thread.is_falling_back => Some(&thread.in_reply_to.as_ref()?.event_id),
        _ => None,
    }
}
