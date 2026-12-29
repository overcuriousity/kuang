//! What has come: from a sync to messages that are saved together with the position after them.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use futures_util::FutureExt;
use matrix_sdk::config::{SyncSettings, SyncToken};
use matrix_sdk::deserialized_responses::{TimelineEvent, TimelineEventKind};
use matrix_sdk::room::{Messages, MessagesOptions};
use matrix_sdk::ruma::api::client::filter::{Filter, FilterDefinition, RoomEventFilter};
use matrix_sdk::ruma::api::client::sync::sync_events::v3;
use matrix_sdk::ruma::events::room::encrypted::OriginalSyncRoomEncryptedEvent;
use matrix_sdk::ruma::events::room::message::sanitize::remove_plain_reply_fallback;
use matrix_sdk::ruma::events::room::message::{MessageType, OriginalSyncRoomMessageEvent, Relation};
use matrix_sdk::ruma::events::{AnySyncMessageLikeEvent, AnySyncTimelineEvent, SyncMessageLikeEvent};
use matrix_sdk::ruma::matrix_uri::MatrixId;
use matrix_sdk::ruma::{EventId, MatrixToUri, MatrixUri, OwnedRoomId, RoomId, UInt, UserId};
use matrix_sdk::store::StateStoreDataKey;
use matrix_sdk::sync::{JoinedRoomUpdate, RoomUpdates};
use matrix_sdk::{Client, Room};
use regex::Regex;
use serde::Deserialize;
use time::OffsetDateTime;
use tokio::time::{Instant, sleep};

use super::media::media;
use super::rescue::{Rescued, Unread, is_of_content};
use super::rooms::Seen;
use super::{Broken, Inner, LONGEST_PAUSE, MATRIX, Refused, Trouble, lock, pause};
use crate::channels::{Arrived, Author, ChatKind, Quoted};
use crate::error::Error;

/// How long the server holds a sync when there is nothing new.
const HOLD: Duration = Duration::from_secs(30);
/// The least time between two syncs that brought no message, for a server that does not hold them.
const BETWEEN: Duration = Duration::from_secs(1);
/// The newest events of a room that a sync brings. Those before them are fetched.
const TIMELINE: u32 = 50;
const PAGE: u32 = 100;
/// So many messages are not for Kuang, but a very busy room.
const MOST_PAGES: usize = 100;
const UNREADABLE: &str = "[A message that could not be read]";

/// While something waits for its key, a sync is not held for longer, so that the key is looked for in the backup again
/// and the waiting ends in time.
const HOLD_FOR_KEYS: Duration = Duration::from_secs(10);

/// An event that is not dealt with yet, because it or one before it in the room waits for its key.
#[derive(Clone)]
struct Item {
    event: TimelineEvent,
    /// From between the invitation of Kuang and its join.
    is_early: bool,
    /// The position before the sync that brought it, and which sync that was.
    since: Arc<str>,
    round: u64,
    /// Only while the homeserver answers, because the key can come from nowhere else.
    waited: Duration,
}

/// What waits, by room and in the order of the room. It is only in memory: the saved position stays before it, so after a
/// stop it comes again.
#[derive(Default)]
struct Held {
    rooms: BTreeMap<OwnedRoomId, VecDeque<Item>>,
    round: u64,
}

impl Held {
    /// From where a sync brings all of it again.
    fn since(&self) -> Option<Arc<str>> {
        let oldest = self.rooms.values().filter_map(VecDeque::front).min_by_key(|item| item.round)?;
        Some(Arc::clone(&oldest.since))
    }

    fn wait(&mut self, time: Duration) {
        self.rooms.values_mut().flatten().for_each(|item| item.waited += time);
    }
}

enum Found {
    Message(Arrived),
    /// Its key has not come in time. Only from people in the lists.
    Unread(Arrived),
}

/// As much of an event as says whether somebody has come into the room.
#[derive(Deserialize)]
struct Membership {
    #[serde(rename = "type")]
    kind: String,
    state_key: Option<String>,
    #[serde(default)]
    content: Member,
    #[serde(default)]
    unsigned: Before,
}

#[derive(Default, Deserialize)]
struct Member {
    membership: Option<String>,
}

#[derive(Default, Deserialize)]
struct Before {
    prev_content: Option<Member>,
}

/// What has happened to Kuang in the room with this event. A new name is an event of the same kind.
fn own_step(event: &TimelineEvent, kuang: &UserId) -> Option<String> {
    let event = event.raw().deserialize_as_unchecked::<Membership>().ok()?;
    let is_own = event.kind == "m.room.member" && event.state_key.as_deref() == Some(kuang.as_str());
    let before = event.unsigned.prev_content.and_then(|member| member.membership);
    event.content.membership.filter(|now| is_own && before.as_ref() != Some(now))
}

/// Whether this is where Kuang has come into the room.
fn is_own_join(event: &TimelineEvent, kuang: &UserId) -> bool {
    own_step(event, kuang).as_deref() == Some("join")
}

fn is_locked(event: &TimelineEvent) -> bool {
    matches!(event.kind, TimelineEventKind::UnableToDecrypt { .. })
}

/// The relation is not encrypted. What is changed is not answered, so its key is of no interest.
fn is_edit(event: &TimelineEvent) -> bool {
    let content = event.raw().get_field::<serde_json::Value>("content").ok().flatten();
    content.is_some_and(|content| content["m.relates_to"]["rel_type"] == "m.replace")
}

/// A message of somebody, whatever it holds. Nothing for what is changed, deleted or no message.
fn message(room: &RoomId, event: &TimelineEvent) -> Option<OriginalSyncRoomMessageEvent> {
    let read = event.raw().deserialize().inspect_err(|error| {
        tracing::debug!(%room, event = ?event.event_id(), %error, "an event in Matrix cannot be read and is left out");
    });
    let AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(SyncMessageLikeEvent::Original(
        message,
    ))) = read.ok()?
    else {
        return None;
    };
    (!matches!(message.content.relates_to, Some(Relation::Replacement(_)))).then_some(message)
}

/// What a person has written, also beside a file. A notice is what a program writes, which must not be answered.
fn text(message: &OriginalSyncRoomMessageEvent) -> &str {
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
fn without_quote<'a>(message: &OriginalSyncRoomMessageEvent, body: &'a str) -> &'a str {
    let is_answer = matches!(message.content.relates_to, Some(Relation::Reply(_) | Relation::Thread(_)));
    if is_answer { remove_plain_reply_fallback(body) } else { body }.trim()
}

/// What stands before the text, if it is certain that the client has put it there.
fn quote_in(message: &OriginalSyncRoomMessageEvent) -> Option<String> {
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
fn is_mentioned(message: &OriginalSyncRoomMessageEvent, kuang: &UserId) -> bool {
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
fn is_forwarded(event: &TimelineEvent) -> bool {
    let content = event.raw().get_field::<serde_json::Map<String, serde_json::Value>>("content");
    content.ok().flatten().is_some_and(|content| content.keys().any(|key| key.ends_with(".forwarded")))
}

fn is_empty(message: &OriginalSyncRoomMessageEvent) -> bool {
    text(message).is_empty() && media(&message.content.msgtype).is_none()
}

/// Which message this one answers. In a thread, every message names one for clients that know no threads.
fn replied(message: &OriginalSyncRoomMessageEvent) -> Option<&EventId> {
    match message.content.relates_to.as_ref()? {
        Relation::Reply(reply) => Some(&reply.in_reply_to.event_id),
        Relation::Thread(thread) if !thread.is_falling_back => Some(&thread.in_reply_to.as_ref()?.event_id),
        _ => None,
    }
}

/// Earlier messages, or nothing if the server refuses them for good. What is there already counts all the same.
async fn page(room: &Room, options: MessagesOptions) -> Result<Option<Messages>, Trouble> {
    match room.messages(options).await.map_err(|error| Trouble::of(&error)) {
        Ok(page) => Ok(Some(page)),
        Err(Trouble::Never(reason)) => {
            tracing::warn!(reason, "earlier messages of a room in Matrix were left out");
            Ok(None)
        }
        Err(trouble) => Err(trouble),
    }
}

/// For a response that the SDK has saved, but for which it has not called all of its event handlers. It stops at the
/// first event in a room whose type is no text, and with encryption any member can send one without the homeserver
/// seeing it. The rooms are given out before that. For what it fails at earlier there is [`Unread`]. Returns the position after the response, or nothing if that is unknown
/// and the sync has to be made again.
async fn finish(client: &Client, rooms: &RoomUpdates) -> Option<String> {
    for id in rooms.joined.keys() {
        // One of the handlers does it when somebody leaves, so that they cannot read what is sent later.
        if let Some(room) = client.get_room(id)
            && let Err(error) = room.discard_room_key().await
        {
            tracing::debug!(%error, "the key of a room in Matrix could not be changed");
            return None;
        }
    }
    client.state_store().get_kv_data(StateStoreDataKey::SyncToken).await.ok()??.into_sync_token()
}

impl Inner {
    /// Syncs until the server no longer takes the token.
    pub(super) async fn listen(&self, client: &Client, is_new: bool, mut rescued: Option<Rescued>) -> Broken {
        // Of another account it would be of no use.
        let mark = format!("{} ", client.user_id().map(UserId::as_str).unwrap_or_default());
        let mut failures = 0;
        let mut position = loop {
            match self.service.parts().store.position(MATRIX).await {
                Ok(position) => break position.and_then(|saved| saved.strip_prefix(&mark).map(str::to_owned)),
                Err(error) => self.is_unsaved(&error, &mut failures).await,
            }
        };
        // A sync without a position brings the state of all rooms anyway.
        let (mut failures, mut full_state, mut hold) = (0, is_new && position.is_some(), Duration::ZERO);
        let (mut held, mut saved, mut answered) = (Held::default(), position.clone(), Instant::now());
        loop {
            let began = Instant::now();
            let token = position.clone().map_or(SyncToken::NoToken, SyncToken::Specific);
            let settings = SyncSettings::new()
                .token(token)
                .timeout(if held.rooms.is_empty() { hold } else { hold.min(HOLD_FOR_KEYS).min(self.key_limit) })
                .full_state(full_state)
                .filter(filter());
            let mut heard = client.subscribe_to_all_room_updates();
            let synced = match rescued.take().filter(|rescued| rescued.since == position) {
                Some(Rescued { rooms, next, .. }) => Ok((rooms, next)),
                None => client.sync_once(settings).boxed().await.map(|response| (response.rooms, response.next_batch)),
            };
            let (rooms, next) = match synced {
                Ok(synced) => synced,
                // The SDK may have noted the position by then, and would give nothing for it a second time.
                Err(error) if !matches!(error, matrix_sdk::Error::Http(_)) => {
                    let sentence = Trouble::of(&error).reason();
                    if let Ok(rooms) = heard.try_recv()
                        && let Some(next) = finish(client, &rooms).await
                    {
                        tracing::warn!("something from Matrix has a form that the SDK cannot read");
                        (rooms, next)
                    } else {
                        if is_of_content(&error) {
                            // From where the next session starts.
                            *lock(&self.unread) = Unread::fetch(client, saved.clone(), full_state).await;
                        }
                        return Broken { sentence, rest: Duration::ZERO, refused: None };
                    }
                }
                Err(error) => {
                    // The next one answers at once, to find out when it works again.
                    hold = Duration::ZERO;
                    match self.is_troubled(Trouble::of(&error), &mut failures).await {
                        Some(broken) => return broken,
                        None => {
                            answered = Instant::now();
                            continue;
                        }
                    }
                }
            };
            *lock(&self.link) = Some(client.clone());
            self.is_up();
            (failures, full_state, hold) = (0, false, HOLD);
            held.wait(answered.elapsed());
            answered = Instant::now();
            let found = match self.take(client, &rooms, position.as_deref(), &mut held).await {
                Ok(found) => found,
                Err(broken) => return broken,
            };
            let is_idle = found.is_empty();
            let safe = held.since().map_or_else(|| next.clone(), |since| since.to_string());
            if !is_idle || saved.as_ref() != Some(&safe) {
                self.save(found, &format!("{mark}{safe}")).await;
                saved = Some(safe);
            }
            position = Some(next);
            if is_idle {
                sleep(BETWEEN.saturating_sub(began.elapsed())).await;
            }
        }
    }

    /// Waits for as long as it makes sense. Something if this session is over.
    async fn is_troubled(&self, trouble: Trouble, failures: &mut u32) -> Option<Broken> {
        let (after, reason) = match trouble {
            Trouble::Refused(refused) => {
                let sentence = "The homeserver no longer takes the session of Kuang, which signs in again.".to_owned();
                let refused: Option<Refused> = Some(refused);
                return Some(Broken { sentence, rest: Duration::ZERO, refused });
            }
            Trouble::Later { after, reason } => (after, reason),
            Trouble::Never(reason) => (None, reason),
        };
        let rest = pause(*failures, LONGEST_PAUSE).max(after.unwrap_or_default());
        if *failures == 0 {
            tracing::warn!(reason, "Matrix does not work at the moment and is tried again");
        }
        *failures += 1;
        self.is_down(reason);
        sleep(rest).await;
        None
    }

    async fn is_unsaved(&self, error: &Error, failures: &mut u32) {
        tracing::error!(%error, "messages from Matrix could not be saved and are tried again");
        lock(&self.health).unsaved = Some(match error {
            Error::Config(sentence) => format!("Messages from Matrix cannot be saved. {sentence}"),
            _ => "Messages from Matrix cannot be saved; look at the log and at the free space of the disk.".to_owned(),
        });
        sleep(pause(*failures, LONGEST_PAUSE)).await;
        *failures += 1;
    }

    /// What of this sync, and of what was held, can be dealt with now. The SDK gives a response only once, so this one is
    /// kept until all is known that is needed for it.
    async fn take(
        &self,
        client: &Client,
        rooms: &RoomUpdates,
        since: Option<&str>,
        held: &mut Held,
    ) -> Result<Vec<Found>, Broken> {
        // At the first sign-in all that is there was not written to Kuang as it is now.
        let Some(since) = since else { return Ok(Vec::new()) };
        held.round += 1;
        let since = (Arc::from(since), held.round);
        let mut all = Vec::new();
        let ids: BTreeSet<OwnedRoomId> = rooms.joined.keys().chain(held.rooms.keys()).cloned().collect();
        for id in ids {
            let before = held.rooms.remove(&id).unwrap_or_default();
            let Some(room) = client.get_room(&id) else { continue };
            let mut failures = 0;
            loop {
                match self.messages(client, &room, rooms.joined.get(&id), &since, before.clone()).await {
                    Ok((found, left)) => {
                        all.extend(found);
                        if !left.is_empty() {
                            held.rooms.insert(id, left);
                        }
                        break;
                    }
                    Err(Trouble::Never(reason)) => {
                        tracing::warn!(reason, "messages of a room in Matrix were left out");
                        break;
                    }
                    Err(trouble) => {
                        if let Some(broken) = self.is_troubled(trouble, &mut failures).await {
                            return Err(broken);
                        }
                    }
                }
            }
            self.is_up();
        }
        Ok(all)
    }

    /// Returns once all is saved, in its order, and with the last of it the position.
    async fn save(&self, found: Vec<Found>, position: &str) {
        let (mut messages, mut failures) = (Vec::new(), 0);
        for found in found {
            match found {
                Found::Message(message) => messages.push(message),
                Found::Unread(unread) => {
                    while let Err(error) = self.save_before(&mut messages, &unread).await {
                        self.is_unsaved(&error, &mut failures).await;
                    }
                }
            }
        }
        while let Err(error) = self.service.arrived(MATRIX, messages.clone(), Some(position)).await {
            self.is_unsaved(&error, &mut failures).await;
        }
        lock(&self.health).unsaved = None;
    }

    async fn save_before(&self, messages: &mut Vec<Arrived>, unread: &Arrived) -> Result<(), Error> {
        if !messages.is_empty() {
            self.service.arrived(MATRIX, messages.clone(), None).await?;
            messages.clear();
        }
        self.service.arrived_unread(MATRIX, unread).await
    }

    /// Those in a room that are for Kuang, and those of strangers, whom the service names in the log. From the first one
    /// on that waits for its key, all is given back, so that none overtakes another. `before` is what was given back the
    /// last time, and `since` the position before the sync, with its number.
    async fn messages(
        &self,
        client: &Client,
        room: &Room,
        update: Option<&JoinedRoomUpdate>,
        (since, round): &(Arc<str>, u64),
        before: VecDeque<Item>,
    ) -> Result<(Vec<Found>, VecDeque<Item>), Trouble> {
        let mut items = before;
        if let Some(update) = update {
            let (early, events) = self.since(client, room, update, Some(since)).await?;
            let early = early.into_iter().map(|event| (event, true));
            let new = early.chain(events.into_iter().map(|event| (event, false)));
            items.extend(new.map(|(event, is_early)| {
                let (since, round, waited) = (Arc::clone(since), *round, Duration::ZERO);
                Item { event, is_early, since, round, waited }
            }));
        }
        let mut found = Vec::new();
        let mut seen: Option<Seen> = None;
        // The keys that the backup does not have at this moment.
        let mut absent = HashSet::new();
        let lists = [&self.config.owners, &self.config.guests];
        while let Some(item) = items.pop_front() {
            let is_locked = is_locked(&item.event);
            if !is_locked && message(room.room_id(), &item.event).is_none_or(|message| is_empty(&message)) {
                continue;
            }
            let Some(sender) = item.event.sender().filter(|sender| sender != room.own_user_id()) else { continue };
            let is_listed = lists.iter().any(|list| list.iter().any(|listed| sender == *listed));
            if is_locked && (!is_listed || is_edit(&item.event)) {
                continue;
            }
            // Nobody else can have the server asked.
            if is_listed && seen.is_none() {
                seen = Some(self.look(client, room.room_id()).await?);
            }
            let kind = match &seen {
                Some(seen) if is_listed => seen.kind(&self.config),
                _ => Some(ChatKind::Guest),
            };
            // Nobody is there any more to read an answer.
            let Some(kind) = kind else { continue };
            if item.is_early && (!is_listed || kind == ChatKind::Group) {
                continue;
            }
            let sent_at = item.event.timestamp_raw().map(|at| i128::from(at.get()) * 1_000_000);
            let mut arrived = Arrived {
                event: item.event.event_id().map(ToString::to_string).unwrap_or_default(),
                chat_name: seen.as_ref().map(|seen| seen.title(room.room_id())).unwrap_or_default(),
                address: room.room_id().to_string(),
                sender: sender.to_string(),
                kind,
                text: String::new(),
                quoted: None,
                forwarded: false,
                media: Vec::new(),
                sent_at: sent_at
                    .and_then(|at| OffsetDateTime::from_unix_timestamp_nanos(at).ok())
                    .unwrap_or_else(OffsetDateTime::now_utc),
            };
            let is_admitted = self.service.parts().settings.admits(MATRIX, &arrived);
            let event = if is_locked && is_admitted {
                if self.is_known(&item.event).await? {
                    continue;
                }
                match self.unlock(room, &item.event, &mut absent).await {
                    Some(event) => event,
                    None if item.waited < self.key_limit => {
                        items.push_front(item);
                        break;
                    }
                    None => {
                        tracing::warn!("a message in Matrix could not be decrypted, because its key has not arrived");
                        tracing::debug!(room = %room.room_id(), event = arrived.event, "which message that was");
                        found.push(Found::Unread(arrived));
                        continue;
                    }
                }
            } else {
                item.event
            };
            if let Some(message) = message(room.room_id(), &event) {
                // The room of an owner that is missing from the list is named in the log all the same.
                let is_for_kuang =
                    kind != ChatKind::Group || !is_admitted || is_mentioned(&message, room.own_user_id());
                if is_empty(&message) || !is_for_kuang {
                    continue;
                }
                arrived.text = text(&message).to_owned();
                arrived.media = media(&message.content.msgtype).into_iter().collect();
                arrived.forwarded = is_forwarded(&event);
                if let Some(quoted) = replied(&message).filter(|_| is_admitted) {
                    arrived.quoted = self.quoted(room, quoted, &message, kind).await?;
                }
            } else if is_locked && is_admitted {
                continue;
            }
            found.push(Found::Message(arrived));
        }
        Ok((found, items))
    }

    /// The event as it can be read, if its key is there by now or in the backup. The SDK looks in the backup too, but not
    /// for each sync, and seldom twice for the same key. Asking devices for it would be in vain: the SDK takes a key that
    /// it has asked for only from another device of the same account, and Kuang has one.
    async fn unlock(&self, room: &Room, event: &TimelineEvent, absent: &mut HashSet<String>) -> Option<TimelineEvent> {
        let TimelineEventKind::UnableToDecrypt { utd_info, .. } = &event.kind else { return None };
        let raw = event.raw().cast_ref_unchecked::<OriginalSyncRoomEncryptedEvent>();
        let decrypted = async || match room.decrypt_event(raw, None).await {
            Ok(event) => Some(event).filter(|event| !is_locked(event)),
            Err(error) => {
                tracing::debug!(%error, "a message in Matrix could not be decrypted");
                None
            }
        };
        if let Some(event) = decrypted().await {
            return Some(event);
        }
        let key = utd_info.session_id.as_ref().filter(|key| !absent.contains(*key))?;
        match room.client().encryption().backups().download_room_key(room.room_id(), key).await {
            Ok(true) => decrypted().await,
            _ => {
                absent.insert(key.clone());
                None
            }
        }
    }

    /// The events of the room after the position, but none from before Kuang came into it, except those of
    /// [`Inner::early`], which come first. If the sync has left some out, they are fetched.
    async fn since(
        &self,
        client: &Client,
        room: &Room,
        update: &JoinedRoomUpdate,
        since: Option<&str>,
    ) -> Result<(VecDeque<TimelineEvent>, VecDeque<TimelineEvent>), Trouble> {
        let kuang = room.own_user_id();
        let mut events = VecDeque::new();
        let mut newest_first = update.timeline.events.iter().rev().cloned();
        while let Some(event) = newest_first.next() {
            if is_own_join(&event, kuang) {
                let early = self.early(client, room, newest_first.collect(), update.timeline.prev_batch.clone());
                return Ok((early.await?, events));
            }
            events.push_front(event);
        }
        let mut from = update.timeline.prev_batch.clone().filter(|_| update.timeline.limited);
        for _ in 0..MOST_PAGES {
            let Some(start) = from else { return Ok((VecDeque::new(), events)) };
            let mut options = MessagesOptions::backward().from(start.as_str());
            options.to = since.map(str::to_owned);
            options.limit = UInt::from(PAGE);
            let Some(page) = page(room, options).await? else { return Ok((VecDeque::new(), events)) };
            let mut chunk = page.chunk.into_iter();
            while let Some(event) = chunk.next() {
                if is_own_join(&event, kuang) {
                    // The server has ended the page at the position, and the invitation is from before it.
                    let from = page.end.or_else(|| since.map(str::to_owned));
                    return Ok((self.early(client, room, chunk.collect(), from).await?, events));
                }
                // Not every server stops where it was asked to.
                if self.is_known(&event).await? {
                    return Ok((VecDeque::new(), events));
                }
                events.push_front(event);
            }
            from = page.end.filter(|end| *end != start);
        }
        tracing::warn!("there were too many messages in a room in Matrix, so the oldest ones were left out");
        Ok((VecDeque::new(), events))
    }

    /// What was written between the invitation of Kuang and its join, because many clients send the first message
    /// together with the invitation. Nothing in a group. `newest_first` are the events before the join that are there
    /// already, and those before them are fetched.
    async fn early(
        &self,
        client: &Client,
        room: &Room,
        mut newest_first: Vec<TimelineEvent>,
        mut from: Option<String>,
    ) -> Result<VecDeque<TimelineEvent>, Trouble> {
        let mut early = VecDeque::new();
        if matches!(self.look(client, room.room_id()).await?.kind(&self.config), None | Some(ChatKind::Group)) {
            return Ok(early);
        }
        for _ in 0..MOST_PAGES {
            for event in newest_first {
                if own_step(&event, room.own_user_id()).as_deref() == Some("invite") {
                    return Ok(early);
                }
                early.push_front(event);
            }
            let Some(start) = from else { break };
            let mut options = MessagesOptions::backward().from(start.as_str());
            options.limit = UInt::from(PAGE);
            let Some(page) = page(room, options).await? else { return Ok(VecDeque::new()) };
            newest_first = page.chunk;
            from = page.end.filter(|end| *end != start);
        }
        tracing::warn!("no invitation was found in a room in Matrix, so nothing from before the join is answered");
        Ok(VecDeque::new())
    }

    async fn is_known(&self, event: &TimelineEvent) -> Result<bool, Trouble> {
        let Some(id) = event.event_id() else { return Ok(false) };
        self.service.parts().store.is_received(MATRIX, id.as_str()).await.map_err(|error| {
            tracing::error!(%error, "it could not be looked up whether a message from Matrix is known");
            let reason =
                "Messages from Matrix cannot be compared with those that are saved; look at the log.".to_owned();
            Trouble::Later { after: None, reason }
        })
    }

    /// What a message answers, as the server has it. In a group, the words of others are not for Kuang.
    async fn quoted(
        &self,
        room: &Room,
        event: &EventId,
        answer: &OriginalSyncRoomMessageEvent,
        kind: ChatKind,
    ) -> Result<Option<Quoted>, Trouble> {
        let mut found = room.event(event, None).await;
        // Of an old message, a new device has the key only in the backup.
        if let Ok(event) = &found
            && let Some(event) = self.unlock(room, event, &mut HashSet::new()).await
        {
            found = Ok(event);
        }
        let found = match found.map_err(|error| Trouble::of(&error)) {
            Ok(event) => message(room.room_id(), &event),
            Err(Trouble::Never(_)) => None,
            Err(trouble) => return Err(trouble),
        };
        let quoted = match found {
            Some(message) => {
                let by = if message.sender == room.own_user_id() {
                    Author::Kuang
                } else if message.sender == answer.sender
                    || kind == ChatKind::Owner && self.config.owners.contains(&message.sender.to_string())
                {
                    Author::User
                } else {
                    Author::Other
                };
                Quoted { text: without_quote(&message, message.content.body()).to_owned(), by }
            }
            // Whoever answers can have written anything there.
            None => Quoted { text: quote_in(answer).unwrap_or_else(|| UNREADABLE.to_owned()), by: Author::Other },
        };
        let is_for_kuang = kind != ChatKind::Group || quoted.by != Author::Other;
        Ok(Some(quoted).filter(|quoted| is_for_kuang && !quoted.text.is_empty()))
    }
}

/// Without what Kuang does nothing with. Events of all types stay in the timeline, because a server need not give the
/// state that such an event changes a second time.
pub(super) fn filter() -> v3::Filter {
    let mut filter = FilterDefinition::with_lazy_loading();
    filter.presence = Filter::ignore_all();
    filter.room.ephemeral = RoomEventFilter::ignore_all();
    filter.room.account_data = RoomEventFilter::ignore_all();
    filter.room.timeline.limit = Some(UInt::from(TIMELINE));
    v3::Filter::FilterDefinition(filter)
}
