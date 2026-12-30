//! What has come: from a sync to messages that are saved together with the position after them.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
use matrix_sdk::config::{SyncSettings, SyncToken};
use matrix_sdk::deserialized_responses::{TimelineEvent, TimelineEventKind};
use matrix_sdk::room::{Messages, MessagesOptions};
use matrix_sdk::ruma::api::client::filter::{Filter, FilterDefinition, RoomEventFilter};
use matrix_sdk::ruma::api::client::sync::sync_events::v3;
use matrix_sdk::ruma::events::room::encrypted::OriginalSyncRoomEncryptedEvent;
use matrix_sdk::ruma::events::room::message::OriginalSyncRoomMessageEvent;
use matrix_sdk::ruma::{EventId, OwnedRoomId, UInt, UserId};
use matrix_sdk::store::StateStoreDataKey;
use matrix_sdk::sync::{JoinedRoomUpdate, RoomUpdates};
use matrix_sdk::{Client, Room};
use matrix_sdk_base::BaseClient;
use serde::Deserialize;
use time::OffsetDateTime;
use tokio::time::{Instant, sleep, timeout};

use super::media::media;
use super::message::{
    Odd, is_edit, is_empty, is_forwarded, is_mentioned, is_odd_mention, message, quote_in, reaction, replied, text,
    without_quote,
};
use super::rescue::{Rescued, Unread, is_of_content};
use super::rooms::Seen;
use super::{Broken, Inner, LONGEST_PAUSE, MATRIX, Refused, SHORTEST_PAUSE, Trouble};
use crate::background::looping::growing;
use crate::channels::{Arrived, Author, ChatKind, Quoted, lock};
use crate::error::Error;
use crate::service::Why;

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
/// The most that one look into the backup takes.
const LOOK: Duration = Duration::from_secs(10);
/// So many times as long a message waits while the backup does not say whether it has the key.
const IN_DOUBT: u32 = 5;
/// For so long it is kept how long a message has waited that no sync has brought again.
const REMEMBERED: Duration = Duration::from_secs(60 * 60);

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
    /// Only from people in the lists.
    Unread(Arrived, Why),
}

/// What has become of a message without its key.
enum Unlocked {
    Open(TimelineEvent),
    /// The key is nowhere at this moment.
    Locked,
    /// The backup has not said whether it has the key.
    InDoubt,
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
    // In an encrypted event its sender has written the type and the key, and no homeserver has checked them.
    if !matches!(event.kind, TimelineEventKind::PlainText { .. }) {
        return None;
    }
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
/// seeing it. The rooms are given out before that. For what it fails at earlier there is [`Unread`]. Returns the
/// position after the response, or nothing if that is unknown and the sync has to be made again.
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
    pub(super) async fn listen(
        &self,
        client: &Client,
        base: &BaseClient,
        is_new: bool,
        mut rescued: Option<Rescued>,
    ) -> Broken {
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
                .timeout(self.hold(hold, &held))
                .full_state(full_state)
                .filter(filter());
            let mut heard = client.subscribe_to_all_room_updates();
            let synced = match rescued.take().filter(|rescued| rescued.since == position) {
                Some(Rescued { rooms, next, .. }) => Ok((rooms, next, Vec::new())),
                None => {
                    let synced = client.sync_once(settings).boxed().await;
                    synced.map(|response| (response.rooms, response.next_batch, response.to_device))
                }
            };
            let (rooms, next, to_device) = match synced {
                Ok(synced) => synced,
                // The SDK may have noted the position by then, and would give nothing for it a second time.
                Err(error) if !matches!(error, matrix_sdk::Error::Http(_)) => {
                    let sentence = Trouble::of(&error).reason();
                    if let Ok(rooms) = heard.try_recv()
                        && let Some(next) = finish(client, &rooms).await
                    {
                        tracing::warn!("something from Matrix has a form that the SDK cannot read");
                        (rooms, next, Vec::new())
                    } else {
                        if is_of_content(&error) {
                            // The homeserver has held this sync and answered it, so a key could have come.
                            held.wait(answered.elapsed());
                            self.note_waiting(&held);
                            // From where the next session starts.
                            *lock(&self.unread) = Unread::fetch(client, saved.clone(), full_state).await;
                        }
                        return Broken { sentence, rest: Duration::ZERO, refused: None };
                    }
                }
                Err(error) => {
                    // The next one answers at once, to find out when it works again.
                    hold = Duration::ZERO;
                    self.verify(client, base, &[], &RoomUpdates::default()).boxed().await;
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
            self.verify(client, base, &to_device, &rooms).boxed().await;
            self.count(client, &rooms);
            held.wait(answered.elapsed());
            let found = match self.take(client, &rooms, position.as_deref(), &mut held).await {
                Ok(found) => found,
                Err(broken) => return broken,
            };
            self.note_waiting(&held);
            let is_idle = found.is_empty();
            let safe = held.since().map_or_else(|| next.clone(), |since| since.to_string());
            if !is_idle || saved.as_ref() != Some(&safe) {
                self.save(found, &format!("{mark}{safe}")).await;
                saved = Some(safe);
            }
            // After what has come is saved, because it asks the homeserver.
            self.settle(client).boxed().await;
            // Without the time in which the disk was full, it was not known who is in a room, or one was forgotten.
            answered = Instant::now();
            position = Some(next);
            if is_idle {
                sleep(BETWEEN.saturating_sub(began.elapsed())).await;
            }
        }
    }

    /// For how long the server may hold the next sync.
    fn hold(&self, most: Duration, held: &Held) -> Duration {
        let most = if held.rooms.is_empty() { most } else { most.min(HOLD_FOR_KEYS).min(self.key_limit) };
        // The time of a verification is only looked at with a sync.
        if lock(&self.verifying).is_under_way() { most.min(HOLD_FOR_KEYS) } else { most }
    }

    /// Keeps for the next session how long each message has waited for its key.
    fn note_waiting(&self, held: &Held) {
        let mut waiting = lock(&self.waiting);
        for item in held.rooms.values().flatten() {
            if let Some(id) = item.event.event_id() {
                waiting.insert(id.to_owned(), (item.waited, Instant::now()));
            }
        }
        waiting.retain(|_, (_, noted)| noted.elapsed() < REMEMBERED);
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
        let rest = growing(SHORTEST_PAUSE, *failures, LONGEST_PAUSE).max(after.unwrap_or_default());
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
        sleep(growing(SHORTEST_PAUSE, *failures, LONGEST_PAUSE)).await;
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
                Found::Unread(unread, why) => {
                    while let Err(error) = self.save_before(&mut messages, &unread, why).await {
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

    async fn save_before(&self, messages: &mut Vec<Arrived>, unread: &Arrived, why: Why) -> Result<(), Error> {
        if !messages.is_empty() {
            self.service.arrived(MATRIX, messages.clone(), None).await?;
            messages.clear();
        }
        self.service.arrived_unread(MATRIX, unread, why).await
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
            let waiting = lock(&self.waiting);
            items.extend(new.map(|(event, is_early)| {
                let before = event.event_id().and_then(|id| waiting.get(id).map(|(waited, _)| *waited));
                let (since, round, waited) = (Arc::clone(since), *round, before.unwrap_or_default());
                Item { event, is_early, since, round, waited }
            }));
        }
        let mut found = Vec::new();
        let mut seen: Option<Seen> = None;
        let mut in_doubt = HashMap::new();
        let lists = [&self.config.owners, &self.config.guests];
        while let Some(mut item) = items.pop_front() {
            let is_locked = is_locked(&item.event);
            if !is_locked
                && reaction(&item.event).is_none()
                && matches!(message(room.room_id(), &item.event), Ok(read) if read.as_ref().is_none_or(is_empty))
            {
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
                reaction: None,
                sent_at: sent_at
                    .and_then(|at| OffsetDateTime::from_unix_timestamp_nanos(at).ok())
                    .unwrap_or_else(OffsetDateTime::now_utc),
            };
            let is_admitted = self.service.parts().settings.admits(MATRIX, &arrived);
            let event = if is_locked && is_admitted {
                if self.is_known(&item.event).await? {
                    continue;
                }
                let began = Instant::now();
                let unlocked = self.unlock(room, &item.event, &mut in_doubt).await;
                item.waited += began.elapsed();
                let limit = match &unlocked {
                    Unlocked::InDoubt => self.key_limit * IN_DOUBT,
                    _ => self.key_limit,
                };
                match unlocked {
                    Unlocked::Open(event) => event,
                    _ if item.waited < limit => {
                        items.push_front(item);
                        break;
                    }
                    missing => {
                        let (why, reason) = match missing {
                            Unlocked::InDoubt => (Why::NoAnswer, "the backup does not say whether it has its key"),
                            _ => (Why::NoKey, "its key has not arrived"),
                        };
                        tracing::warn!(reason, "a message in Matrix could not be decrypted");
                        tracing::debug!(room = %room.room_id(), event = arrived.event, "which message that was");
                        found.push(Found::Unread(arrived, why));
                        continue;
                    }
                }
            } else {
                item.event
            };
            if let Some(reaction) = reaction(&event) {
                // Of anybody else it says nothing, and nobody is told that one was left out.
                if is_admitted && self.config.owners.contains(&arrived.sender) {
                    // Clients do not encrypt them, so the homeserver could write one, which is a rating and no more.
                    if event.encryption_info().is_some()
                        && let Some(why) = self.why_not(room, &sender, &event).await?
                    {
                        tracing::debug!(?why, "a reaction in Matrix from an owner does not count");
                        continue;
                    }
                    arrived.reaction = Some(reaction);
                    found.push(Found::Message(arrived));
                }
                continue;
            }
            let message = match message(room.room_id(), &event) {
                Ok(message) => message,
                Err(Odd) if !is_admitted => None,
                Err(Odd) => {
                    if kind != ChatKind::Group || is_odd_mention(&event, room.own_user_id()) {
                        tracing::warn!("a message in Matrix has a form that cannot be read");
                        found.push(Found::Unread(arrived, Why::OddForm));
                    }
                    continue;
                }
            };
            if let Some(message) = message {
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
                if is_admitted
                    && self.config.owners.contains(&arrived.sender)
                    && let Some(why) = self.why_not(room, &sender, &event).await?
                {
                    tracing::warn!(?why, "a message in Matrix from an owner is not answered");
                    arrived.text.clear();
                    (arrived.media, arrived.quoted) = (Vec::new(), None);
                    found.push(Found::Unread(arrived, why));
                    continue;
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
    /// `in_doubt` has the keys that were looked for in the backup since the sync and are not there, each with whether the
    /// backup has failed to say so.
    async fn unlock(&self, room: &Room, event: &TimelineEvent, in_doubt: &mut HashMap<String, bool>) -> Unlocked {
        let TimelineEventKind::UnableToDecrypt { utd_info, .. } = &event.kind else { return Unlocked::Locked };
        let raw = event.raw().cast_ref_unchecked::<OriginalSyncRoomEncryptedEvent>();
        let decrypted = async || match room.decrypt_event(raw, None).await {
            Ok(event) => Some(event).filter(|event| !is_locked(event)),
            Err(error) => {
                tracing::debug!(%error, "a message in Matrix could not be decrypted");
                None
            }
        };
        if let Some(event) = decrypted().await {
            return Unlocked::Open(event);
        }
        let Some(key) = &utd_info.session_id else { return Unlocked::Locked };
        let is_in_doubt = match in_doubt.get(key) {
            Some(is_in_doubt) => *is_in_doubt,
            None => {
                let backups = room.client().encryption().backups();
                let is_in_doubt = match timeout(LOOK, backups.download_room_key(room.room_id(), key)).await {
                    Ok(Ok(true)) => match decrypted().await {
                        Some(event) => return Unlocked::Open(event),
                        None => false,
                    },
                    Ok(Ok(false)) => false,
                    // The homeserver says "not found" if the key is not there.
                    Ok(Err(error)) => !matches!(Trouble::of(&error), Trouble::Never(_)),
                    Err(_) => {
                        tracing::debug!("the backup of the keys in Matrix does not answer");
                        true
                    }
                };
                in_doubt.insert(key.clone(), is_in_doubt);
                is_in_doubt
            }
        };
        if is_in_doubt { Unlocked::InDoubt } else { Unlocked::Locked }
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
            && let Unlocked::Open(event) = self.unlock(room, event, &mut HashMap::new()).await
        {
            found = Ok(event);
        }
        let found = match found.map_err(|error| Trouble::of(&error)) {
            Ok(event) => message(room.room_id(), &event).unwrap_or_default(),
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
