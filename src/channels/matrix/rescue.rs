//! A sync that the SDK fails at because of what is in it. Anybody who knows the address of Kuang can send such things,
//! and the same sync would come again for ever.
//!
//! The response is fetched once more and given only to the stores of the SDK, where most of it does no harm. If they fail
//! too, they get it piece by piece, and only the pieces that they cannot read are left out. This is done between two
//! sessions, because nothing else may use the stores meanwhile.

use std::path::Path;
use std::time::Duration;

use futures_util::FutureExt;
use matrix_sdk::cross_process_lock::CrossProcessLockConfig;
use matrix_sdk::ruma::api::client::sync::sync_events::v3;
use matrix_sdk::ruma::{OwnedRoomId, RoomId};
use matrix_sdk::store::{RoomLoadSettings, StoreConfig};
use matrix_sdk::sync::{JoinedRoomUpdate, RoomUpdates};
use matrix_sdk::{Client, SessionMeta, SqliteCryptoStore, SqliteStateStore, StoreError, ThreadingSupport};
use matrix_sdk_base::crypto::{CryptoStoreError, MegolmError, OlmError};
use matrix_sdk_base::{BaseClient, DmRoomDefinition};
use uuid::Uuid;

use super::sync::filter;

/// How the positions begin that the stores get with the pieces of a sync, and with the end of all of them.
const PIECE: &str = "piece-";
const WHOLE: &str = "whole-";

/// Whether the position that the SDK has noted is from a sync that it has read to its end. One of a piece is left
/// when Kuang was stopped in the midst of them, and then the stores may not know all rooms.
pub(super) fn is_of_whole_sync(position: &str) -> bool {
    !position.starts_with(PIECE)
}

/// A response that the SDK has failed at, and the position before it.
pub(super) struct Unread {
    since: Option<String>,
    response: v3::Response,
}

/// What a sync from this position would have given.
pub(super) struct Rescued {
    pub since: Option<String>,
    pub rooms: RoomUpdates,
    pub next: String,
}

/// Whether the SDK has failed at what somebody has sent, and not at the disk. In doubt it was the disk, because then
/// nothing is left out.
pub(super) fn is_of_content(error: &matrix_sdk::Error) -> bool {
    use matrix_sdk::Error::{CryptoStoreError, Identifier, MegolmError, OlmError, SerdeJson, StateStore, UnknownError};
    match error {
        // The last one has only a text. If it was the disk after all, the stores say so when they get the response.
        SerdeJson(_) | Identifier(_) | UnknownError(_) => true,
        StateStore(error) => is_of_state(error),
        CryptoStoreError(error) => is_of_keys(error),
        OlmError(error) => is_of_olm(error),
        MegolmError(error) => is_of_megolm(error),
        _ => false,
    }
}

fn is_piece_unreadable(error: &matrix_sdk_base::Error) -> bool {
    use matrix_sdk_base::Error::{CryptoStore, DeserializationError, MegolmError, OlmError, StateStore};
    match error {
        DeserializationError(_) => true,
        StateStore(error) => is_of_state(error),
        CryptoStore(error) => is_of_keys(error),
        OlmError(error) => is_of_olm(error),
        MegolmError(error) => is_of_megolm(error),
        _ => false,
    }
}

fn is_of_state(error: &StoreError) -> bool {
    matches!(error, StoreError::Json(_) | StoreError::Identifier(_) | StoreError::Redaction(_))
}

fn is_of_keys(error: &CryptoStoreError) -> bool {
    use CryptoStoreError::{IdentifierValidation, Serialization, SessionCreation};
    matches!(error, SessionCreation(_) | IdentifierValidation(_) | Serialization(_))
}

fn is_of_olm(error: &OlmError) -> bool {
    if let OlmError::Store(error) = error { is_of_keys(error) } else { true }
}

fn is_of_megolm(error: &MegolmError) -> bool {
    if let MegolmError::Store(error) = error { is_of_keys(error) } else { true }
}

/// What the SDK keeps on the disk. The rest, which Kuang does not use, is in memory.
pub(super) async fn stores(folder: &Path) -> Result<StoreConfig, Box<dyn std::error::Error + Send + Sync>> {
    Ok(StoreConfig::new(CrossProcessLockConfig::SingleProcess)
        .state_store(SqliteStateStore::open(folder, None).await?)
        .crypto_store(SqliteCryptoStore::open(folder, None).await?))
}

impl Unread {
    /// The same sync again, but past everything of the SDK that could fail at it.
    pub(super) async fn fetch(client: &Client, since: Option<String>, full_state: bool) -> Option<Self> {
        let mut request = v3::Request::new();
        request.filter = Some(filter());
        request.since.clone_from(&since);
        request.full_state = full_state;
        request.timeout = Some(Duration::ZERO);
        // As the SDK asks for it.
        request.use_state_after = true;
        let response = client.send(request).await.inspect_err(|error| {
            tracing::debug!(%error, "a sync that the SDK cannot read could not be fetched again");
        });
        Some(Self { since, response: response.ok()? })
    }

    /// Fails only if the stores themselves do. Nothing is lost then, because the position is still the one before.
    pub(super) async fn rescue(
        self,
        store: &Path,
        session: &SessionMeta,
    ) -> Result<Rescued, Box<dyn std::error::Error + Send + Sync>> {
        let base = BaseClient::new(stores(store).await?, ThreadingSupport::Disabled, DmRoomDefinition::default());
        base.activate(session.clone(), RoomLoadSettings::default(), None).await?;
        let next = self.response.next_batch.clone();
        let mut stores = Stores { base, frame: frame(&self.response), left_out: 0 };
        let rooms = match stores.take(self.response.clone()).await? {
            Some(rooms) => rooms,
            None => stores.take_pieces(self.response).await?,
        };
        if let Some(machine) = stores.base.olm_machine().await.as_ref() {
            for room in rooms.joined.keys() {
                // The SDK does it when somebody leaves, in what is not called here, so that they cannot read what is
                // sent later.
                machine.discard_room_key(room).await?;
            }
        }
        let mut end = stores.frame.clone();
        end.next_batch = format!("{WHOLE}{}", Uuid::new_v4());
        stores.base.receive_sync_response(end).boxed().await?;
        tracing::warn!(
            left_out = stores.left_out,
            "something from Matrix has a form that the SDK cannot read; the rest was read without it"
        );
        Ok(Rescued { since: self.since, rooms, next })
    }
}

/// What has to be in every piece, or the SDK would believe that the server has no keys of Kuang any more.
fn frame(response: &v3::Response) -> v3::Response {
    let mut frame = v3::Response::new(String::new());
    frame.device_one_time_keys_count.clone_from(&response.device_one_time_keys_count);
    frame.device_unused_fallback_key_types.clone_from(&response.device_unused_fallback_key_types);
    frame
}

struct Stores {
    base: BaseClient,
    frame: v3::Response,
    left_out: usize,
}

impl Stores {
    /// Nothing if there is something in it that the SDK cannot read. Then nothing of its rooms is saved, but the keys
    /// that came with it are.
    async fn take(&self, mut piece: v3::Response) -> Result<Option<RoomUpdates>, matrix_sdk_base::Error> {
        // The SDK leaves out what has the position that it has noted last, also from an attempt before this one.
        piece.next_batch = format!("{PIECE}{}", Uuid::new_v4());
        match self.base.receive_sync_response(piece).boxed().await {
            Ok(taken) => Ok(Some(taken.rooms)),
            Err(error) if is_piece_unreadable(&error) => {
                tracing::debug!(%error, "the SDK cannot read a part of a sync");
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    async fn take_or_leave_out(&mut self, piece: v3::Response) -> Result<(), matrix_sdk_base::Error> {
        if self.take(piece).await?.is_none() {
            self.left_out += 1;
        }
        Ok(())
    }

    async fn take_pieces(&mut self, response: v3::Response) -> Result<RoomUpdates, matrix_sdk_base::Error> {
        let mut piece = self.frame.clone();
        piece.device_lists = response.device_lists;
        piece.account_data = response.account_data;
        self.take_or_leave_out(piece).await?;
        // The keys of rooms are in these, so each one counts.
        for event in response.to_device.events {
            let mut piece = self.frame.clone();
            piece.to_device.events = vec![event];
            self.take_or_leave_out(piece).await?;
        }
        let mut rooms = RoomUpdates::default();
        for (id, room) in response.rooms.join {
            match self.take(self.joined(&id, room.clone())).await? {
                Some(taken) => rooms.joined.extend(taken.joined),
                None => {
                    self.take_events(&id, room).await?;
                    let mut update = JoinedRoomUpdate::default();
                    // As for a gap, so all its messages are fetched.
                    update.timeline.limited = true;
                    update.timeline.prev_batch = Some(response.next_batch.clone());
                    rooms.joined.insert(id, update);
                }
            }
        }
        let mut others: Vec<(OwnedRoomId, v3::Response)> = Vec::new();
        for (id, room) in response.rooms.leave {
            let mut piece = self.frame.clone();
            piece.rooms.leave.insert(id.clone(), room);
            others.push((id, piece));
        }
        for (id, room) in response.rooms.invite {
            let mut piece = self.frame.clone();
            piece.rooms.invite.insert(id.clone(), room);
            others.push((id, piece));
        }
        for (id, room) in response.rooms.knock {
            let mut piece = self.frame.clone();
            piece.rooms.knock.insert(id.clone(), room);
            others.push((id, piece));
        }
        for (id, piece) in others {
            if self.take(piece.clone()).await?.is_none() {
                // Kuang is not in it, so nothing of it is needed, and what the SDK fails at can be from before.
                self.base.forget_room(&id).await?;
                self.take_or_leave_out(piece).await?;
            }
        }
        Ok(rooms)
    }

    fn joined(&self, id: &RoomId, room: v3::JoinedRoom) -> v3::Response {
        let mut piece = self.frame.clone();
        piece.rooms.join.insert(id.to_owned(), room);
        piece
    }

    /// What the SDK has to know of a room, without the events that it cannot read.
    async fn take_events(&mut self, id: &RoomId, room: v3::JoinedRoom) -> Result<(), matrix_sdk_base::Error> {
        let (events, is_after) = match room.state {
            v3::State::Before(state) => (state.events, false),
            v3::State::After(state) => (state.events, true),
            _ => (Vec::new(), true),
        };
        let empty = || {
            let mut empty = v3::JoinedRoom::new();
            empty.timeline.prev_batch.clone_from(&room.timeline.prev_batch);
            empty.state = if is_after { v3::State::After(v3::StateEvents::new()) } else { empty.state };
            empty
        };
        let mut first = empty();
        first.summary = room.summary;
        first.account_data = room.account_data;
        // So the SDK asks for the members, one of whom may be missing now.
        first.timeline.limited = true;
        self.take_or_leave_out(self.joined(id, first)).await?;
        for event in events {
            let mut one = empty();
            if let v3::State::Before(state) | v3::State::After(state) = &mut one.state {
                state.events.push(event);
            }
            self.take_or_leave_out(self.joined(id, one)).await?;
        }
        for event in room.timeline.events {
            let mut one = empty();
            one.timeline.events.push(event);
            self.take_or_leave_out(self.joined(id, one)).await?;
        }
        Ok(())
    }
}
