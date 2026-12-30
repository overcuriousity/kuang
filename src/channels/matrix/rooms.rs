//! Who is in a room, and which invitations Kuang accepts.

use std::collections::{BTreeSet, HashMap};
use std::convert::Infallible;
use std::time::Duration;

use futures_util::FutureExt;
use matrix_sdk::deserialized_responses::MemberEvent;
use matrix_sdk::ruma::api::client::membership::leave_room;
use matrix_sdk::ruma::api::client::state::get_state_events::v3::Request;
use matrix_sdk::ruma::events::SyncStateEvent;
use matrix_sdk::ruma::{OwnedRoomId, RoomId};
use matrix_sdk::sync::RoomUpdates;
use matrix_sdk::{Client, Room, RoomState};
use matrix_sdk_base::RoomInfoNotableUpdateReasons;
use serde::Deserialize;
use serde_json::Value;
use tokio::time::{Instant, sleep};

use super::rescue::is_of_content;
use super::{Inner, LONG_REST, NOT_THERE, SHORTEST_PAUSE, Trouble};
use crate::background::looping::growing;
use crate::channels::{ChatKind, lock};
use crate::config;

/// How often it is looked whether there are invitations. They are known from the last sync, so it asks nobody.
const LOOK_AGAIN: Duration = Duration::from_secs(1);

/// Where the store of the SDK keeps the rooms that a guest has called direct and that Kuang has not looked at since.
const UNSURE: &[u8] = b"kuang.unsure";

/// So many rooms that Kuang has left are taken out of the SDK between two syncs, each with a request.
const FEW: usize = 3;
/// After so many attempts a room that Kuang has left stays with the SDK as one that it has left.
const TRIES: u8 = 3;

/// What Kuang knows of its rooms beside the SDK, for as long as a session lasts.
#[derive(Default)]
pub(super) struct Doors {
    /// A sync of this session has been read. What the SDK has saved before can be older than what Kuang has done.
    is_synced: bool,
    /// How many invitations to a room the SDK has saved. One that it has only begun to read is not among them.
    invited: HashMap<OwnedRoomId, u64>,
    /// The rooms that Kuang has left or declined, for which the SDK has not been told yet.
    gone: HashMap<OwnedRoomId, Gone>,
}

impl Doors {
    /// Drops what a newer invitation has overtaken.
    fn drop_overtaken(&mut self) {
        let Self { invited, gone, .. } = self;
        gone.retain(|id, gone| invited.get(id).copied().unwrap_or_default() == gone.invitations);
    }
}

struct Gone {
    /// How many invitations to the room there were then. One more is a new invitation, which stays.
    invitations: u64,
    was_invited: bool,
    tries: u8,
}

/// When what has failed is tried again. Each room rests by itself, or one that always fails would hold up all others.
#[derive(Default)]
struct Rests {
    /// The failures so far, and until when nothing is tried.
    rooms: HashMap<OwnedRoomId, (u32, Instant)>,
    /// What the homeserver has asked for holds for every request.
    all: Option<Instant>,
}

impl Rests {
    fn is_resting(&self, room: &RoomId) -> bool {
        self.rooms.get(room).is_some_and(|(_, until)| Instant::now() < *until)
    }

    fn note(&mut self, room: &RoomId, done: Result<(), Trouble>) {
        let Err(trouble) = done else {
            self.rooms.remove(room);
            return;
        };
        let (failures, until) = self.rooms.entry(room.to_owned()).or_insert((0, Instant::now()));
        *until = Instant::now() + growing(SHORTEST_PAUSE, *failures, LONG_REST);
        *failures += 1;
        if let Trouble::Later { after: Some(after), .. } = trouble {
            self.all = self.all.max(Some(Instant::now() + after));
        }
    }
}

/// A room as the server has it at this moment.
#[derive(Debug, Default)]
pub(super) struct Seen {
    name: Option<String>,
    /// Those who have joined or are invited, without Kuang.
    others: Vec<Person>,
    /// Somebody can read there, or come in, without being invited.
    is_open: bool,
}

#[derive(Debug)]
struct Person {
    id: String,
    name: Option<String>,
}

/// Read without the types of the SDK, because a member whose event has an odd form can read all the same.
#[derive(Deserialize)]
struct StateEvent {
    #[serde(rename = "type", default)]
    kind: Value,
    #[serde(default)]
    state_key: Value,
    #[serde(default)]
    content: Value,
}

impl Seen {
    fn of(events: impl Iterator<Item = StateEvent>, kuang: &str) -> Option<Self> {
        let mut seen = Self::default();
        let mut is_there = false;
        for StateEvent { kind, state_key, content } in events {
            let text = |key: &str| content[key].as_str().filter(|text| !text.trim().is_empty()).map(str::to_owned);
            // One without a type that is a text is of no kind that counts here.
            match kind.as_str().unwrap_or_default() {
                "m.room.member" => {
                    let membership = content["membership"].as_str().unwrap_or_default();
                    // A key that is no text is nobody in the lists, so the room is not taken for somebody's own.
                    let id = state_key.as_str().map_or_else(|| state_key.to_string(), str::to_owned);
                    if id == kuang {
                        is_there = membership == "join";
                    } else if !matches!(membership, "leave" | "ban" | "knock") {
                        seen.others.push(Person { id, name: text("displayname") });
                    }
                }
                "m.room.name" => seen.name = text("name"),
                "m.room.join_rules" => {
                    let rule = content["join_rule"].as_str().unwrap_or_default();
                    seen.is_open |= !matches!(rule, "invite" | "knock" | "private");
                }
                "m.room.history_visibility" => {
                    seen.is_open |= content["history_visibility"].as_str() == Some("world_readable");
                }
                _ => {}
            }
        }
        is_there.then_some(seen)
    }

    /// Nothing if Kuang is alone.
    pub(super) fn kind(&self, config: &config::Matrix) -> Option<ChatKind> {
        let is_only = |list: &[String]| self.others.iter().all(|person| list.contains(&person.id));
        match self.others.len() {
            0 => None,
            _ if self.is_open => Some(ChatKind::Group),
            _ if is_only(&config.owners) => Some(ChatKind::Owner),
            1 if is_only(&config.guests) => Some(ChatKind::Guest),
            _ => Some(ChatKind::Group),
        }
    }

    pub(super) fn title(&self, room: &RoomId) -> String {
        let only = match self.others.as_slice() {
            [person] => Some(person.name.clone().unwrap_or_else(|| person.id.clone())),
            _ => None,
        };
        self.name.clone().or(only).unwrap_or_else(|| room.to_string())
    }
}

/// What to do with an invitation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Join,
    /// A guest says that it is a direct room, and that can only be seen inside.
    JoinIfDirect,
    Decline,
}

fn answer(config: &config::Matrix, room: &str, inviter: &str, is_direct: bool) -> Answer {
    let is_in = |list: &[String], entry: &str| list.iter().any(|listed| listed == entry);
    if is_in(&config.owners, inviter) {
        Answer::Join
    } else if !is_in(&config.guests, inviter) {
        Answer::Decline
    } else if is_in(&config.groups, room) {
        Answer::Join
    } else if is_direct {
        Answer::JoinIfDirect
    } else {
        Answer::Decline
    }
}

impl Inner {
    pub(super) async fn look(&self, client: &Client, room: &RoomId) -> Result<Seen, Trouble> {
        let state =
            client.send(Request::new(room.to_owned())).await.map_err(|error| match Trouble::of_http(&error) {
                Trouble::Never(_) => Trouble::Never(NOT_THERE.to_owned()),
                trouble => trouble,
            })?;
        let unreadable = |_| {
            let reason = "The homeserver has not said in a readable way who is in this room.".to_owned();
            Trouble::Later { after: None, reason }
        };
        let events: Vec<StateEvent> = state
            .room_state
            .iter()
            .map(|event| serde_json::from_str(event.json().get()))
            .collect::<Result<_, _>>()
            .map_err(unreadable)?;
        let kuang = client.user_id().map(ToString::to_string).unwrap_or_default();
        Seen::of(events.into_iter(), &kuang).ok_or_else(|| Trouble::Never(NOT_THERE.to_owned()))
    }

    /// They are taken from what the SDK has saved, so one that could not be answered is still there after a restart.
    pub(super) async fn keep_invitations(&self, client: &Client) -> Infallible {
        let mut unsure = match client.state_store().get_custom_value(UNSURE).await {
            Ok(saved) => saved.and_then(|saved| serde_json::from_slice(&saved).ok()).unwrap_or_default(),
            Err(error) => {
                tracing::error!(%error, "it is not known which rooms in Matrix Kuang has to look at again");
                BTreeSet::new()
            }
        };
        let mut rests = Rests::default();
        loop {
            sleep(LOOK_AGAIN).await;
            if rests.all.is_some_and(|until| Instant::now() < until) {
                continue;
            }
            let invitations = self.invitations(client);
            let is_open = |id: &RoomId| invitations.iter().any(|(room, _)| room.room_id() == id);
            rests.rooms.retain(|id, _| is_open(id) || unsure.contains(id));
            for (room, invitations) in &invitations {
                if !rests.is_resting(room.room_id()) {
                    let done = self.answer_invitation(client, room, *invitations, &mut unsure).boxed().await;
                    rests.note(room.room_id(), done);
                }
            }
            for id in unsure.clone() {
                // Who is in it is only said inside.
                if is_open(&id) || rests.is_resting(&id) {
                    continue;
                }
                let done = match self.leave_if_group(client, &id).await {
                    Ok(()) | Err(Trouble::Never(_)) => {
                        unsure.remove(&id);
                        remember(client, &unsure).await
                    }
                    Err(trouble) => Err(trouble),
                };
                rests.note(&id, done);
            }
        }
    }

    /// The invitations that are not answered, each with its number among those to its room. One that the SDK has not
    /// saved yet has none: the SDK knows of a room before it has saved who has invited to it.
    fn invitations(&self, client: &Client) -> Vec<(Room, u64)> {
        let doors = lock(&self.doors);
        let open = client.invited_rooms().into_iter().filter_map(|room| {
            let invitations = *doors.invited.get(room.room_id())?;
            let is_answered = doors.gone.get(room.room_id()).is_some_and(|gone| gone.invitations == invitations);
            (!is_answered).then_some((room, invitations))
        });
        open.collect()
    }

    async fn answer_invitation(
        &self,
        client: &Client,
        room: &Room,
        invitations: u64,
        unsure: &mut BTreeSet<OwnedRoomId>,
    ) -> Result<(), Trouble> {
        if room.state() != RoomState::Invited {
            return Ok(());
        }
        let decline = || self.leave(client, room.room_id(), invitations, true);
        let own = match room.get_member_no_sync(room.own_user_id()).await {
            Ok(Some(own)) => own,
            // Waiting would not make it better: the SDK has saved all that it will ever have of this invitation.
            Ok(None) => {
                tracing::info!("an invitation to a room in Matrix that does not say who invites is declined");
                tracing::debug!(room = %room.room_id(), "which invitation that was");
                return decline().await;
            }
            Err(error) if is_of_content(&error) => {
                tracing::info!("an invitation to a room in Matrix that cannot be read is declined");
                tracing::debug!(room = %room.room_id(), %error, "which invitation that was");
                return decline().await;
            }
            Err(error) => return Err(Trouble::of(&error)),
        };
        let is_direct = match &**own.event() {
            MemberEvent::Sync(SyncStateEvent::Original(event)) => event.content.is_direct,
            MemberEvent::Sync(SyncStateEvent::Redacted(_)) => None,
            MemberEvent::Stripped(event) => event.content.is_direct,
        };
        let inviter = own.event().sender().as_str();
        let answer = answer(&self.config, room.room_id().as_str(), inviter, is_direct == Some(true));
        if answer == Answer::Decline {
            tracing::info!("an invitation to a room in Matrix is declined");
            tracing::debug!(room = %room.room_id(), inviter, "whose invitation it was");
            return decline().await;
        }
        if answer == Answer::JoinIfDirect && unsure.insert(room.room_id().to_owned()) {
            remember(client, unsure).await?;
        }
        match room.join().await {
            Ok(()) => {
                tracing::info!("Kuang has joined a room in Matrix");
                Ok(())
            }
            // A sync has said meanwhile that Kuang is in it.
            Err(matrix_sdk::Error::WrongRoomState(_)) => Ok(()),
            // What the SDK does after the join with what is in the room has failed, and Kuang needs none of it.
            Err(error) if room.state() == RoomState::Joined => {
                tracing::debug!(%error, "the SDK has not noted all of a room in Matrix that Kuang has joined");
                Ok(())
            }
            Err(error) => match Trouble::of(&error) {
                // It was withdrawn, or the room is gone.
                Trouble::Never(_) => decline().await,
                trouble => Err(trouble),
            },
        }
    }

    async fn leave_if_group(&self, client: &Client, room: &RoomId) -> Result<(), Trouble> {
        let invitations = lock(&self.doors).invited.get(room).copied().unwrap_or_default();
        if self.look(client, room).await?.kind(&self.config) != Some(ChatKind::Group) {
            return Ok(());
        }
        tracing::info!("Kuang leaves a room in Matrix that was said to be direct and is not");
        self.leave(client, room, invitations, false).await
    }

    /// Leaves this room and no other, or declines the invitation to it. The SDK would also leave the rooms that the
    /// room names as those before it, and in an invitation anybody can have written that, also the room itself.
    /// `invitations` is their number when it was read what is answered here.
    async fn leave(&self, client: &Client, room: &RoomId, invitations: u64, was_invited: bool) -> Result<(), Trouble> {
        let left = client.send(leave_room::v3::Request::new(room.to_owned())).await;
        match left.map_err(|error| Trouble::of_http(&error)) {
            // The homeserver says that Kuang is not in it, which is what was wanted.
            Ok(_) | Err(Trouble::Never(_)) => {}
            Err(trouble) => return Err(trouble),
        }
        lock(&self.doors).gone.insert(room.to_owned(), Gone { invitations, was_invited, tries: 0 });
        Ok(())
    }

    /// Counts the invitations that a sync has brought, once the SDK has saved them.
    pub(super) fn count(&self, client: &Client, rooms: &RoomUpdates) {
        let mut doors = lock(&self.doors);
        let Doors { is_synced, invited, .. } = &mut *doors;
        if !*is_synced {
            // Nothing is being read at this moment, so all of these are saved.
            invited.extend(client.invited_rooms().iter().map(|room| (room.room_id().to_owned(), 0)));
            *is_synced = true;
        }
        for id in rooms.invited.keys() {
            *invited.entry(id.clone()).or_default() += 1;
        }
        doors.drop_overtaken();
    }

    /// Tells the SDK what Kuang has done with rooms. Only between two syncs: while the answer to a request was under
    /// way, a sync can have brought a new invitation to the same room, and what is noted after it would hide it for good.
    pub(super) async fn settle(&self, client: &Client) {
        let gone: Vec<(OwnedRoomId, bool)> = {
            let mut doors = lock(&self.doors);
            // The answer to an older invitation can have come since the invitations were counted.
            doors.drop_overtaken();
            doors.gone.iter().take(FEW).map(|(id, gone)| (id.clone(), gone.was_invited)).collect()
        };
        for (id, was_invited) in gone {
            let noted = match client.get_room(&id) {
                Some(room) => note_gone(&room, was_invited).await,
                None => Ok(()),
            };
            let mut doors = lock(&self.doors);
            let is_over = match (&noted, doors.gone.get_mut(&id)) {
                (Ok(()), _) | (Err(_), None) => true,
                (Err(error), Some(gone)) => {
                    tracing::debug!(%error, "the SDK could not be told that Kuang has left a room in Matrix");
                    gone.tries += 1;
                    gone.tries >= TRIES
                }
            };
            if is_over {
                doors.gone.remove(&id);
            }
            if noted.is_ok() && (was_invited || client.get_room(&id).is_none()) {
                // The SDK no longer has the room. With the next invitation it is new to it, and has to be saved again
                // before it has a count.
                doors.invited.remove(&id);
            }
        }
    }
}

/// What the SDK does itself after it has left a room. For a declined invitation it keeps nothing, or anybody could
/// fill its store with them.
async fn note_gone(room: &Room, was_invited: bool) -> Result<(), matrix_sdk::Error> {
    if !matches!(room.state(), RoomState::Left | RoomState::Banned) {
        let left = room.update_and_save_room_info(|mut info| {
            info.mark_as_left();
            info.mark_state_partially_synced();
            info.mark_members_missing();
            (info, RoomInfoNotableUpdateReasons::MEMBERSHIP)
        });
        left.await?;
    }
    if was_invited {
        // It asks the homeserver to forget the room as well.
        room.forget().boxed().await?;
    }
    Ok(())
}

/// Saves which rooms still have to be looked at.
async fn remember(client: &Client, unsure: &BTreeSet<OwnedRoomId>) -> Result<(), Trouble> {
    let rooms = serde_json::to_vec(unsure).unwrap_or_default();
    let saved = client.state_store().set_custom_value_no_read(UNSURE, rooms).await;
    saved.map_err(|error| Trouble::of(&error.into()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use super::*;

    fn config() -> config::Matrix {
        toml::from_str(
            "homeserver = 'http://localhost'\nuser_id = '@k:x'\nowners = ['@a:x', '@a2:x']\nguests = ['@g:x', '@h:x']\n\
             groups = ['!garden:x']",
        )
        .unwrap()
    }

    fn seen(members: &[(&str, &str)], more: Vec<Value>) -> Option<Seen> {
        let member = |(who, membership): &(&str, &str)| json!({ "type": "m.room.member", "state_key": who, "content": { "membership": membership } });
        let events = members.iter().map(member).chain(more);
        Seen::of(events.map(|event| serde_json::from_value(event).unwrap()), "@k:x")
    }

    fn kind(members: &[(&str, &str)], more: Vec<Value>) -> Option<ChatKind> {
        let all: Vec<_> = members.iter().copied().chain([("@k:x", "join")]).collect();
        seen(&all, more).unwrap().kind(&config())
    }

    #[test]
    fn whoever_can_read_decides_the_kind() {
        let (owner, guest, group) = (Some(ChatKind::Owner), Some(ChatKind::Guest), Some(ChatKind::Group));
        assert_eq!(kind(&[("@a:x", "join")], vec![]), owner);
        assert_eq!(kind(&[("@a:x", "join"), ("@a2:x", "invite")], vec![]), owner);
        assert_eq!(kind(&[("@a:x", "join"), ("@e:x", "leave"), ("@f:x", "ban")], vec![]), owner);
        assert_eq!(kind(&[("@a:x", "join"), ("@e:x", "invite")], vec![]), group);
        assert_eq!(kind(&[("@a:x", "join"), ("@g:x", "join")], vec![]), group);
        assert_eq!(kind(&[("@g:x", "join")], vec![]), guest);
        assert_eq!(kind(&[("@g:x", "join"), ("@h:x", "join")], vec![]), group);
        assert_eq!(kind(&[("@e:x", "join")], vec![]), group);
        assert_eq!(kind(&[("@a:x", "leave")], vec![]), None);
        // An unknown membership is no reason to believe that somebody cannot read.
        assert_eq!(kind(&[("@a:x", "join"), ("@e:x", "")], vec![]), group);
    }

    #[test]
    fn a_room_that_others_can_enter_or_read_is_nobodys_own() {
        let rule =
            |rule: &str| json!({ "type": "m.room.join_rules", "state_key": "", "content": { "join_rule": rule } });
        for (name, kind_then) in [
            ("invite", ChatKind::Owner),
            ("knock", ChatKind::Owner),
            ("public", ChatKind::Group),
            ("restricted", ChatKind::Group),
        ] {
            assert_eq!(kind(&[("@a:x", "join")], vec![rule(name)]), Some(kind_then), "{name}");
        }
        let visible =
            json!({ "type": "m.room.history_visibility", "content": { "history_visibility": "world_readable" } });
        assert_eq!(kind(&[("@a:x", "join")], vec![visible]), Some(ChatKind::Group));
    }

    #[test]
    fn an_event_of_an_odd_form_neither_stops_the_look_nor_hides_a_reader() {
        let odd = vec![json!({ "type": 7, "state_key": "" }), json!({ "content": { "membership": "join" } })];
        assert_eq!(kind(&[("@a:x", "join")], odd), Some(ChatKind::Owner));
        let nobody = json!({ "type": "m.room.member", "state_key": 7, "content": { "membership": "join" } });
        assert_eq!(kind(&[("@a:x", "join")], vec![nobody]), Some(ChatKind::Group));
    }

    #[test]
    fn a_room_that_kuang_has_left_says_nothing() {
        assert!(seen(&[("@a:x", "join"), ("@k:x", "leave")], vec![]).is_none());
        assert!(seen(&[("@a:x", "join")], vec![]).is_none());
    }

    #[test]
    fn invitations_are_answered_as_decided() {
        let answer = |room, inviter, is_direct| answer(&config(), room, inviter, is_direct);
        assert_eq!(answer("!r:x", "@a:x", false), Answer::Join);
        assert_eq!(answer("!r:x", "@g:x", true), Answer::JoinIfDirect);
        assert_eq!(answer("!r:x", "@g:x", false), Answer::Decline);
        assert_eq!(answer("!garden:x", "@g:x", false), Answer::Join);
        assert_eq!(answer("!garden:x", "@e:x", true), Answer::Decline);
        assert_eq!(answer("!r:x", "@e:x", true), Answer::Decline);
    }
}
