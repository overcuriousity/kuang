//! Who is in a room, and which invitations Kuang accepts.

use std::collections::{BTreeSet, HashSet};
use std::convert::Infallible;
use std::time::Duration;

use matrix_sdk::deserialized_responses::MemberEvent;
use matrix_sdk::ruma::api::client::state::get_state_events::v3::Request;
use matrix_sdk::ruma::events::SyncStateEvent;
use matrix_sdk::ruma::{OwnedRoomId, RoomId};
use matrix_sdk::{Client, Room};
use serde::Deserialize;
use serde_json::Value;
use tokio::time::{Instant, sleep};

use super::rescue::is_of_content;
use super::{Inner, LONG_REST, NOT_THERE, Trouble, pause};
use crate::channels::ChatKind;
use crate::config;

/// How often it is looked whether there are invitations. They are known from the last sync, so it asks nobody.
const LOOK_AGAIN: Duration = Duration::from_secs(1);

/// Where the store of the SDK keeps the rooms that a guest has called direct and that Kuang has not looked at since.
const UNSURE: &[u8] = b"kuang.unsure";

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
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    state_key: String,
    #[serde(default)]
    content: Value,
}

impl Seen {
    fn of(events: impl Iterator<Item = StateEvent>, kuang: &str) -> Option<Self> {
        let mut seen = Self::default();
        let mut is_there = false;
        for StateEvent { kind, state_key, content } in events {
            let text = |key: &str| content[key].as_str().filter(|text| !text.trim().is_empty()).map(str::to_owned);
            match kind.as_str() {
                "m.room.member" => {
                    let membership = content["membership"].as_str().unwrap_or_default();
                    if state_key == kuang {
                        is_there = membership == "join";
                    } else if !matches!(membership, "leave" | "ban" | "knock") {
                        seen.others.push(Person { id: state_key, name: text("displayname") });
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
        // Those that the server lets nobody answer.
        let mut left_alone: HashSet<OwnedRoomId> = HashSet::new();
        let (mut failures, mut next) = (0, Instant::now());
        loop {
            sleep(LOOK_AGAIN).await;
            if Instant::now() < next {
                continue;
            }
            let mut after = None;
            let mut note = |trouble| {
                let asked = match trouble {
                    Trouble::Later { after, .. } => after,
                    _ => None,
                };
                after = after.max(Some(asked.unwrap_or_default()));
            };
            for room in client.invited_rooms() {
                if left_alone.contains(room.room_id()) {
                    continue;
                }
                match self.answer_invitation(client, &room, &mut unsure).await {
                    Ok(()) => {}
                    Err(Trouble::Never(_)) => {
                        left_alone.insert(room.room_id().to_owned());
                    }
                    Err(trouble) => note(trouble),
                }
            }
            for room in unsure.clone() {
                match self.leave_if_group(client, &room).await {
                    Ok(()) | Err(Trouble::Never(_)) => {
                        unsure.remove(&room);
                        if let Err(trouble) = remember(client, &unsure).await {
                            note(trouble);
                        }
                    }
                    Err(trouble) => note(trouble),
                }
            }
            match after {
                None => failures = 0,
                Some(after) => {
                    next = Instant::now() + pause(failures, LONG_REST).max(after);
                    failures += 1;
                }
            }
        }
    }

    async fn answer_invitation(
        &self,
        client: &Client,
        room: &Room,
        unsure: &mut BTreeSet<OwnedRoomId>,
    ) -> Result<(), Trouble> {
        let invite = match room.invite_details().await {
            Err(matrix_sdk::Error::WrongRoomState(_)) => return Ok(()),
            // Waiting would not make it better, and the other invitations would wait with it.
            Err(error) if is_of_content(&error) => {
                tracing::info!("an invitation to a room in Matrix that cannot be read is declined");
                tracing::debug!(room = %room.room_id(), %error, "which invitation that was");
                return room.leave().await.map_err(|error| Trouble::of(&error));
            }
            invite => invite.map_err(|error| Trouble::of(&error))?,
        };
        let is_direct = match &**invite.invitee.event() {
            MemberEvent::Sync(SyncStateEvent::Original(event)) => event.content.is_direct,
            MemberEvent::Sync(SyncStateEvent::Redacted(_)) => None,
            MemberEvent::Stripped(event) => event.content.is_direct,
        };
        let inviter = invite.inviter_id.as_str();
        let answer = answer(&self.config, room.room_id().as_str(), inviter, is_direct == Some(true));
        if answer == Answer::Decline {
            tracing::info!("an invitation to a room in Matrix is declined");
            tracing::debug!(room = %room.room_id(), inviter, "whose invitation it was");
            return room.leave().await.map_err(|error| Trouble::of(&error));
        }
        if answer == Answer::JoinIfDirect && unsure.insert(room.room_id().to_owned()) {
            remember(client, unsure).await?;
        }
        let joined = match room.join().await {
            // A sync has said meanwhile that Kuang is in it.
            Err(matrix_sdk::Error::WrongRoomState(_)) => return Ok(()),
            joined => joined.map_err(|error| Trouble::of(&error)),
        };
        match joined {
            Ok(()) => {
                tracing::info!("Kuang has joined a room in Matrix");
                Ok(())
            }
            // It was withdrawn, or the room is gone.
            Err(Trouble::Never(_)) => room.leave().await.map_err(|error| Trouble::of(&error)),
            Err(trouble) => Err(trouble),
        }
    }

    async fn leave_if_group(&self, client: &Client, room: &RoomId) -> Result<(), Trouble> {
        if self.look(client, room).await?.kind(&self.config) != Some(ChatKind::Group) {
            return Ok(());
        }
        tracing::info!("Kuang leaves a room in Matrix that was said to be direct and is not");
        let Some(room) = client.get_room(room) else { return Ok(()) };
        room.leave().await.map_err(|error| Trouble::of(&error))
    }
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
