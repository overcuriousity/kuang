//! What has come: from a sync to messages that are saved together with the position after them.

use std::collections::VecDeque;
use std::time::Duration;

use futures_util::FutureExt;
use matrix_sdk::config::{SyncSettings, SyncToken};
use matrix_sdk::deserialized_responses::{TimelineEvent, TimelineEventKind};
use matrix_sdk::room::{Messages, MessagesOptions};
use matrix_sdk::ruma::api::client::filter::{Filter, FilterDefinition, RoomEventFilter};
use matrix_sdk::ruma::api::client::sync::sync_events::v3;
use matrix_sdk::ruma::events::room::message::sanitize::remove_plain_reply_fallback;
use matrix_sdk::ruma::events::room::message::{MessageType, OriginalSyncRoomMessageEvent, Relation};
use matrix_sdk::ruma::events::{AnySyncMessageLikeEvent, AnySyncTimelineEvent, SyncMessageLikeEvent};
use matrix_sdk::ruma::{EventId, RoomId, UInt, UserId};
use matrix_sdk::store::StateStoreDataKey;
use matrix_sdk::sync::{JoinedRoomUpdate, RoomUpdates};
use matrix_sdk::{Client, Room};
use serde::Deserialize;
use time::OffsetDateTime;
use tokio::time::{Instant, sleep};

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

/// Who has sent something that Kuang has no key for.
fn undecrypted(event: &TimelineEvent) -> Option<String> {
    let TimelineEventKind::UnableToDecrypt { .. } = event.kind else { return None };
    event.raw().get_field("sender").ok().flatten()
}

/// A message of somebody, whatever it holds. Nothing for what is changed, deleted or no message.
fn message(room: &RoomId, event: &TimelineEvent) -> Option<OriginalSyncRoomMessageEvent> {
    if let TimelineEventKind::UnableToDecrypt { .. } = event.kind {
        tracing::debug!(event = ?event.event_id(), "a message in Matrix could not be decrypted");
        return None;
    }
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

/// What a person has written. A notice is what a program writes, which must not be answered.
fn text(message: &OriginalSyncRoomMessageEvent) -> Option<&str> {
    let body = match &message.content.msgtype {
        MessageType::Text(content) => &content.body,
        MessageType::Emote(content) => &content.body,
        _ => return None,
    };
    let text = if replied(message).is_some() { remove_plain_reply_fallback(body) } else { body };
    Some(text.trim()).filter(|text| !text.is_empty())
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
/// first event whose type is no text, and with encryption any member of a room can send one without the homeserver
/// seeing it. The rooms are given out before that. Returns the position after the response, or nothing if that is unknown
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
    pub(super) async fn listen(&self, client: &Client, is_new: bool) -> Broken {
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
        loop {
            let began = Instant::now();
            let token = position.clone().map_or(SyncToken::NoToken, SyncToken::Specific);
            let settings = SyncSettings::new().token(token).timeout(hold).full_state(full_state).filter(filter());
            let mut heard = client.subscribe_to_all_room_updates();
            let (rooms, next) = match client.sync_once(settings).boxed().await {
                Ok(response) => (response.rooms, response.next_batch),
                // The SDK may have noted the position by then, and would give nothing for it a second time.
                Err(error) if !matches!(error, matrix_sdk::Error::Http(_)) => {
                    let sentence = Trouble::of(&error).reason();
                    if let Ok(rooms) = heard.try_recv()
                        && let Some(next) = finish(client, &rooms).await
                    {
                        tracing::warn!("something from Matrix has a form that the SDK cannot read");
                        (rooms, next)
                    } else {
                        return Broken { sentence, rest: Duration::ZERO, refused: None };
                    }
                }
                Err(error) => {
                    // The next one answers at once, to find out when it works again.
                    hold = Duration::ZERO;
                    match self.is_troubled(Trouble::of(&error), &mut failures).await {
                        Some(broken) => return broken,
                        None => continue,
                    }
                }
            };
            *lock(&self.link) = Some(client.clone());
            self.is_up();
            (failures, full_state, hold) = (0, false, HOLD);
            let is_idle = match self.take(client, &rooms, position.as_deref(), &next, &mark).await {
                Ok(count) => count == 0,
                Err(broken) => return broken,
            };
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

    /// Returns once the messages are saved with the position after them, and gives how many there were. The SDK gives a
    /// response only once, so this one is kept until then; after a kill the same sync is made again.
    async fn take(
        &self,
        client: &Client,
        rooms: &RoomUpdates,
        since: Option<&str>,
        next: &str,
        mark: &str,
    ) -> Result<usize, Broken> {
        let mut messages = Vec::new();
        // At the first sign-in all that is there was not written to Kuang as it is now.
        for (id, update) in rooms.joined.iter().filter(|_| since.is_some()) {
            let Some(room) = client.get_room(id) else { continue };
            let mut failures = 0;
            loop {
                match self.messages(client, &room, update, since).await {
                    Ok(found) => {
                        messages.extend(found);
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
        let count = messages.len();
        if count == 0 && since == Some(next) {
            return Ok(0);
        }
        let position = format!("{mark}{next}");
        let mut failures = 0;
        while let Err(error) = self.service.arrived(MATRIX, messages.clone(), Some(&position)).await {
            self.is_unsaved(&error, &mut failures).await;
        }
        lock(&self.health).unsaved = None;
        Ok(count)
    }

    /// Those in a room that are for Kuang, and those of strangers, whom the service names in the log.
    async fn messages(
        &self,
        client: &Client,
        room: &Room,
        update: &JoinedRoomUpdate,
        since: Option<&str>,
    ) -> Result<Vec<Arrived>, Trouble> {
        let (early, events) = self.since(client, room, update, since).await?;
        let mut arrived = Vec::new();
        let mut seen: Option<Seen> = None;
        let lists = [&self.config.owners, &self.config.guests];
        let is_listed = |sender: &String| lists.iter().any(|list| list.contains(sender));
        let unread = early.iter().chain(&events).filter_map(undecrypted).filter(is_listed).count();
        if unread > 0 {
            tracing::warn!(unread, "messages in Matrix could not be decrypted and are left out");
        }
        let early = early.iter().map(|event| (event, true));
        for (event, is_early) in early.chain(events.iter().map(|event| (event, false))) {
            let Some(message) = message(room.room_id(), event) else { continue };
            let Some(text) = text(&message) else { continue };
            if message.sender == room.own_user_id() {
                continue;
            }
            let sender = message.sender.to_string();
            let is_listed = is_listed(&sender);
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
            if is_early && (!is_listed || kind == ChatKind::Group) {
                continue;
            }
            let address = room.room_id().to_string();
            let is_mentioned = || {
                let mentions = message.content.mentions.as_ref();
                mentions.is_some_and(|mentions| mentions.user_ids.contains(room.own_user_id()))
            };
            // The room of an owner that is missing from the list is named in the log all the same.
            if kind == ChatKind::Group && self.config.groups.contains(&address) && !is_mentioned() {
                continue;
            }
            let mut found = Arrived {
                event: message.event_id.to_string(),
                chat_name: seen.as_ref().map(|seen| seen.title(room.room_id())).unwrap_or_default(),
                address,
                sender,
                kind,
                text: text.to_owned(),
                quoted: None,
                // No client says it.
                forwarded: false,
                media: Vec::new(),
                sent_at: OffsetDateTime::from_unix_timestamp_nanos(
                    i128::from(message.origin_server_ts.get()) * 1_000_000,
                )
                .unwrap_or_else(|_| OffsetDateTime::now_utc()),
            };
            if let Some(quoted) = replied(&message)
                && self.service.parts().settings.admits(MATRIX, &found)
            {
                found.quoted = self.quoted(room, quoted, &message.sender, kind).await?;
            }
            arrived.push(found);
        }
        Ok(arrived)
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
        sender: &UserId,
        kind: ChatKind,
    ) -> Result<Option<Quoted>, Trouble> {
        let mut found = room.event(event, None).await;
        // Of an old message, a new device has the key only in the backup.
        if let Ok(TimelineEvent { kind: TimelineEventKind::UnableToDecrypt { utd_info, .. }, .. }) = &found
            && let Some(key) = &utd_info.session_id
            && let Ok(true) = room.client().encryption().backups().download_room_key(room.room_id(), key).await
        {
            found = room.event(event, None).await;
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
                } else if message.sender == sender
                    || kind == ChatKind::Owner && self.config.owners.contains(&message.sender.to_string())
                {
                    Author::User
                } else {
                    Author::Other
                };
                let body = message.content.body();
                let text = if replied(&message).is_some() { remove_plain_reply_fallback(body) } else { body };
                Quoted { text: text.trim().to_owned(), by }
            }
            None => Quoted { text: UNREADABLE.to_owned(), by: Author::Other },
        };
        let is_for_kuang = kind != ChatKind::Group || quoted.by != Author::Other;
        Ok(Some(quoted).filter(|quoted| is_for_kuang && !quoted.text.is_empty()))
    }
}

/// Without what Kuang does nothing with. Events of all types stay in the timeline, because a server need not give the
/// state that such an event changes a second time.
fn filter() -> v3::Filter {
    let mut filter = FilterDefinition::with_lazy_loading();
    filter.presence = Filter::ignore_all();
    filter.room.ephemeral = RoomEventFilter::ignore_all();
    filter.room.account_data = RoomEventFilter::ignore_all();
    filter.room.timeline.limit = Some(UInt::from(TIMELINE));
    v3::Filter::FilterDefinition(filter)
}
