//! The verification of the owner by seven emoji, which the owner's client starts, and what follows from it.
//!
//! The SDK keeps what is under way only in memory, so it ends with the session. All steps come with a sync, and between
//! two of them only the owner's answer changes anything.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Duration;

use matrix_sdk::deserialized_responses::{
    DeviceLinkProblem, EncryptionInfo, ProcessedToDeviceEvent, TimelineEvent, VerificationLevel, VerificationState,
};
use matrix_sdk::encryption::identities::UserIdentity;
use matrix_sdk::encryption::verification::{
    AcceptSettings, CancelInfo, SasState, SasVerification, Verification as Way, VerificationRequest,
    VerificationRequestState,
};
use matrix_sdk::ruma::api::client::message::send_message_event;
use matrix_sdk::ruma::events::key::verification::cancel::CancelCode;
use matrix_sdk::ruma::events::key::verification::{ShortAuthenticationString, VerificationMethod};
use matrix_sdk::ruma::events::{AnyMessageLikeEvent, AnySyncTimelineEvent, AnyToDeviceEvent};
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::ruma::{OwnedUserId, UserId, owned_event_id};
use matrix_sdk::sync::RoomUpdates;
use matrix_sdk::{Client, Room};
use matrix_sdk_base::BaseClient;
use matrix_sdk_base::crypto::types::requests::AnyOutgoingRequest;
use matrix_sdk_base::crypto::{OlmMachine, Verification as OwnWay};
use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;
use tokio::time::{Instant, timeout};
use uuid::Uuid;

use super::{Inner, MATRIX, Trouble, lock};
use crate::channels::{Checking, Emoji, NOT_UNDER_WAY, Stage, Trust, Verification};
use crate::service::Why;

/// After that the SDK takes no request any more, and no client waits for an answer.
const LIMIT: Duration = Duration::from_secs(10 * 60);
/// How long the page has one that is over.
const SHOWN: Duration = Duration::from_secs(60 * 60);
/// The most that an answer of the owner, and that leaving off with all of them, takes.
const ANSWER: Duration = Duration::from_secs(30);
const LEAVE_OFF: Duration = Duration::from_secs(5);

/// How the types of all events of a verification begin.
const STEP: &str = "m.key.verification.";
/// The kind of a message that asks for one in a room.
const REQUEST: &str = "m.key.verification.request";

const RESTARTED: &str = "Kuang had to connect to Matrix again, which has ended the verification. Start it again in your \
                         client.";
const TOO_LATE: &str = "One side did not answer in time. Both sides give it about a minute, so keep this page open and \
                        start again in your client.";
const DIFFERENT: &str = "The emoji were not the same, so nothing was verified. If you are sure of that, somebody may be \
                         between your client and Kuang; do not write anything secret until you know why.";
const OTHER_WAY: &str = "Your client verifies in a way that Kuang does not know. Kuang can only compare emoji, so choose \
                         that in your client, or take another client.";
const UNSENT: &str =
    "The homeserver did not take the answer of Kuang, so nothing is verified. Start again in your client.";
const DEVICE_ALONE: &str = "Only this device was verified and not your account, because your client has not confirmed \
                            any keys for cross-signing. Set them up there, or verify this device from another one of \
                            yours if you have them already, and start again.";
const UNSEEN: &str = "The verification has ended before the emoji were here, so nothing was verified. Start again in your \
                      client.";
const NOT_SIGNED: &str = "Kuang could not sign your keys, because its own are not complete, so your account is not \
                          verified here. The log says more; start again once Kuang has its keys.";
const NOT_ASKED: &str = "The homeserver did not give your keys, so Kuang does not know yet whether your account is \
                         verified. This page says so once it knows; if it does not in a few minutes, start again.";
const NEW_DEVICE: &str = "Kuang did not know this device yet, but it does now. Start again in your client.";

/// The latest verification of a person.
pub(super) struct Latest {
    flow: String,
    shown: Checking,
    began: Instant,
    /// Nothing once it is over.
    request: Option<VerificationRequest>,
    /// The one that the emoji which are shown belong to.
    sas: Option<SasVerification>,
    /// What the owner has said of these emoji. A second click says the same again.
    answered: Option<bool>,
}

#[derive(Default)]
pub(super) struct Verifying {
    latest: BTreeMap<String, Latest>,
    trust: BTreeMap<String, Trust>,
    /// Those of whom the database knows that they are verified.
    noted: BTreeSet<String>,
}

/// An event that belongs to a verification.
struct Step {
    sender: OwnedUserId,
    flow: String,
    what: What,
    /// Only in a room, with the event as the SDK wants it.
    event: Option<Raw<AnyMessageLikeEvent>>,
}

#[derive(PartialEq, Eq)]
enum What {
    /// Not from longer ago than a client waits, and for Kuang.
    Request {
        device: Option<String>,
    },
    Start,
    Else,
}

#[derive(Deserialize)]
struct Sent {
    #[serde(rename = "type")]
    kind: String,
    sender: OwnedUserId,
    event_id: Option<String>,
    origin_server_ts: Option<i128>,
    #[serde(default)]
    content: Value,
}

impl Sent {
    fn is_of_verification(&self) -> bool {
        self.kind.starts_with(STEP) || self.content["msgtype"] == REQUEST
    }
}

impl Step {
    fn of(sent: Sent, kuang: &UserId) -> Option<Self> {
        let Sent { kind, sender, event_id, origin_server_ts, content } = sent;
        let text = |value: &Value| value.as_str().map(str::to_owned);
        let step = kind.strip_prefix(STEP);
        let is_request = step == Some("request") || content["msgtype"] == REQUEST;
        let flow = match (&event_id, step) {
            (Some(id), _) if is_request => Some(id.clone()),
            (Some(_), Some(_)) => text(&content["m.relates_to"]["event_id"]),
            (None, Some(_)) => text(&content["transaction_id"]),
            _ => None,
        }?;
        let is_for_kuang = event_id.is_none() || content["to"] == kuang.as_str();
        let at = origin_server_ts.or_else(|| content["timestamp"].as_i64().map(i128::from)).unwrap_or_default();
        let age = OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000 - at;
        let is_new = u128::try_from(age).unwrap_or_default() < LIMIT.as_millis();
        let what = match step {
            _ if is_request && is_for_kuang && is_new => What::Request { device: text(&content["from_device"]) },
            Some("start") if !is_request => What::Start,
            _ => What::Else,
        };
        Some(Self { sender, flow, what, event: None })
    }
}

fn steps(to_device: &[ProcessedToDeviceEvent], rooms: &RoomUpdates, kuang: &UserId) -> Vec<Step> {
    let mut steps = Vec::new();
    for event in to_device {
        let sent = event.as_raw().deserialize_as_unchecked::<Sent>().ok();
        steps.extend(sent.and_then(|sent| Step::of(sent, kuang)));
    }
    for (room, update) in &rooms.joined {
        for event in &update.timeline.events {
            let Ok(sent) = event.raw().deserialize_as_unchecked::<Sent>() else { continue };
            let Some(mut step) = Step::of(sent, kuang) else { continue };
            // The event of a sync does not say in which room it is.
            if let Ok(mut whole) = event.raw().deserialize_as_unchecked::<Value>() {
                whole["room_id"] = room.as_str().into();
                step.event = Raw::new(&whole).ok().map(Raw::cast_unchecked);
            }
            steps.push(step);
        }
    }
    steps
}

/// Ends what somebody else than an owner has begun, without the answer that the SDK would give after a while.
fn silence(machine: &OlmMachine, person: &UserId, flow: &str) {
    if let Some(request) = machine.get_verification_request(person, flow) {
        drop(request.cancel());
    }
    if let Some(OwnWay::SasV1(sas)) = machine.get_verification(person, flow) {
        drop(sas.cancel());
    }
}

/// Takes back what the SDK is about to tell somebody else than an owner. Of two requests that come with one sync it ends
/// both by itself, which is sooner than [`silence`], and it answers a step that it does not understand.
async fn hush(machine: &OlmMachine, owners: &[OwnedUserId]) {
    let outgoing = match machine.outgoing_requests().await {
        Ok(outgoing) => outgoing,
        Err(error) => return tracing::error!(%error, "what is about to be sent in Matrix cannot be read"),
    };
    let is_of_owner = |flow: &str| {
        owners.iter().any(|owner| {
            machine.get_verification_request(owner, flow).is_some() || machine.get_verification(owner, flow).is_some()
        })
    };
    for request in outgoing {
        let is_for_others = match request.request() {
            AnyOutgoingRequest::ToDeviceRequest(sent) => {
                sent.event_type.to_string().starts_with(STEP) && !sent.messages.keys().all(|who| owners.contains(who))
            }
            AnyOutgoingRequest::RoomMessage(sent) => {
                let content = serde_json::to_value(&sent.content).unwrap_or_default();
                !content["m.relates_to"]["event_id"].as_str().is_some_and(is_of_owner)
            }
            _ => false,
        };
        if is_for_others {
            // It only takes the request off the list, whatever the answer.
            let answer = send_message_event::v3::Response::new(owned_event_id!("$unsent"));
            if let Err(error) = machine.mark_request_as_sent(request.request_id(), &answer).await {
                tracing::error!(%error, "an answer to a stranger in Matrix could not be taken back");
            }
        }
    }
}

fn why_it_ended(info: &CancelInfo) -> String {
    let sentence = match info.cancel_code() {
        CancelCode::Timeout => TOO_LATE,
        CancelCode::MismatchedSas => DIFFERENT,
        CancelCode::UnknownMethod => OTHER_WAY,
        CancelCode::Accepted => "Another device has taken the verification over.",
        CancelCode::KeyMismatch | CancelCode::UserMismatch | CancelCode::MismatchedCommitment => {
            "The keys do not fit together, so nothing was verified. Start again in your client."
        }
        CancelCode::User if info.cancelled_by_us() => {
            "Another verification was started at the same time, which has ended both. Start one again in your client."
        }
        CancelCode::User => "The verification was cancelled in your client.",
        _ => "The two sides did not understand each other, so nothing was verified. Start again in your client.",
    };
    sentence.to_owned()
}

fn stage_of(sas: &SasVerification) -> Stage {
    match sas.state() {
        SasState::KeysExchanged { emojis: Some(emojis), .. } => {
            let emojis = emojis.emojis.iter();
            Stage::Comparing(emojis.map(|one| Emoji { symbol: one.symbol, name: one.description }).collect())
        }
        SasState::Confirmed => Stage::Confirmed,
        SasState::Done { verified_identities, .. } if verified_identities.is_empty() => {
            Stage::Ended(DEVICE_ALONE.to_owned())
        }
        SasState::Done { .. } => Stage::Verified,
        SasState::Cancelled(info) => Stage::Ended(why_it_ended(&info)),
        _ => Stage::Agreeing,
    }
}

/// Small enough for a number in JSON, and not to be guessed.
fn new_id() -> i64 {
    i64::try_from(Uuid::new_v4().as_u128() >> (128 - 53)).unwrap_or_default()
}

impl Latest {
    fn new(person: &UserId, flow: &str, device: Option<String>) -> Self {
        let shown = Checking { id: new_id(), person: person.to_string(), device, stage: Stage::Agreeing };
        Self { flow: flow.to_owned(), shown, began: Instant::now(), request: None, sas: None, answered: None }
    }

    fn put(&mut self, stage: Stage) {
        if matches!(stage, Stage::Comparing(_)) && stage != self.shown.stage {
            self.shown.id = new_id();
            self.answered = None;
        }
        if stage.is_over() {
            (self.request, self.sas) = (None, None);
            // From here on it counts how long it is shown.
            self.began = Instant::now();
        }
        self.shown.stage = stage;
    }
}

impl Verifying {
    pub(super) fn is_under_way(&self) -> bool {
        self.latest.values().any(|latest| latest.request.is_some())
    }

    pub(super) fn view(&self) -> Verification {
        let latest = self.latest.values().map(|latest| latest.shown.clone());
        Verification {
            people: self.trust.iter().map(|(person, trust)| (person.clone(), *trust)).collect(),
            latest: latest.collect(),
        }
    }

    fn put(&mut self, person: &UserId, stage: Stage) {
        if let Some(latest) = self.latest.get_mut(person.as_str()) {
            latest.put(stage);
        }
    }
}

impl Inner {
    /// So that the devices of the owner are known before one of them asks for a verification.
    pub(super) async fn know_owners(&self, base: &BaseClient) {
        let owners: Vec<OwnedUserId> = self.owners().collect();
        if let Some(machine) = base.olm_machine().await.as_ref()
            && let Err(error) = machine.update_tracked_users(owners.iter().map(AsRef::as_ref)).await
        {
            tracing::warn!(%error, "it could not be noted whose devices Kuang has to know in Matrix");
        }
    }

    /// The SDK sends its own answers at the end of a sync, after these handlers and before [`Inner::verify`].
    pub(super) fn hush_before_sending(&self, client: &Client, base: &BaseClient) {
        let owners: Arc<[OwnedUserId]> = self.owners().collect();
        let base = base.clone();
        let hushed = move |sent: Result<Sent, serde_json::Error>| {
            let (owners, base) = (owners.clone(), base.clone());
            async move {
                if sent.is_ok_and(|sent| sent.is_of_verification())
                    && let Some(machine) = base.olm_machine().await.as_ref()
                {
                    hush(machine, &owners).await;
                }
            }
        };
        let in_a_room = hushed.clone();
        client.add_event_handler(move |event: Raw<AnyToDeviceEvent>| hushed(event.deserialize_as_unchecked()));
        client.add_event_handler(move |event: Raw<AnySyncTimelineEvent>| in_a_room(event.deserialize_as_unchecked()));
    }

    fn owners(&self) -> impl Iterator<Item = OwnedUserId> {
        self.config.owners.iter().filter_map(|owner| UserId::parse(owner).ok())
    }

    /// Goes on with what a sync has brought, or after a failed one only looks at the time.
    pub(super) async fn verify(
        &self,
        client: &Client,
        base: &BaseClient,
        to_device: &[ProcessedToDeviceEvent],
        rooms: &RoomUpdates,
    ) {
        let _turn = self.turn.lock().await;
        let Some(machine) = base.olm_machine().await.clone() else { return };
        let steps = steps(to_device, rooms, machine.user_id());
        for step in &steps {
            if !self.owners().any(|owner| owner == step.sender) {
                silence(&machine, &step.sender, &step.flow);
            }
        }
        if !steps.is_empty() {
            // Those of a sync for which the handlers were not called.
            hush(&machine, &self.owners().collect::<Vec<_>>()).await;
        }
        let mut trusts = BTreeMap::new();
        // A sync that is repeated after a stop brings what an earlier session has answered. The SDK does not look at the
        // answers of Kuang itself.
        let own = steps.iter().filter(|step| step.sender == machine.user_id());
        let answered: HashSet<&str> = own.map(|step| step.flow.as_str()).collect();
        for owner in self.owners() {
            for step in steps.iter().filter(|step| step.sender == owner) {
                let is_known = lock(&self.verifying).latest.get(owner.as_str()).is_some_and(|it| it.flow == step.flow);
                match step.what {
                    _ if is_known => {}
                    What::Request { .. } if answered.contains(step.flow.as_str()) => {
                        silence(&machine, &owner, &step.flow);
                    }
                    _ => self.begin(client, &machine, step).await,
                }
            }
            self.go_on(&owner).await;
            self.look_at_the_time(&machine, &owner).await;
            if let Some(trust) = self.trust_in(client, &owner).await {
                if trust == Trust::Verified {
                    self.note_verified(&owner).await;
                }
                trusts.insert(owner.to_string(), trust);
            }
        }
        let mut verifying = lock(&self.verifying);
        verifying.trust = trusts;
        verifying.latest.retain(|_, latest| !latest.shown.stage.is_over() || latest.began.elapsed() < SHOWN);
    }

    async fn note_verified(&self, person: &UserId) {
        if lock(&self.verifying).noted.contains(person.as_str()) {
            return;
        }
        match self.service.parts().store.note_verified(MATRIX, person.as_str()).await {
            Ok(()) => {
                lock(&self.verifying).noted.insert(person.to_string());
            }
            // The next sync tries it again.
            Err(error) => tracing::error!(%error, "it could not be saved that an owner in Matrix is verified"),
        }
    }

    /// Nothing if a store cannot be read.
    async fn trust_in(&self, client: &Client, person: &UserId) -> Option<Trust> {
        let identity = client.encryption().get_user_identity(person).await.inspect_err(|error| {
            tracing::error!(%error, "the keys of an owner in Matrix cannot be read");
        });
        let identity = identity.ok()?;
        if identity.as_ref().is_some_and(UserIdentity::is_verified) {
            return Some(Trust::Verified);
        }
        if identity.is_some_and(|identity| identity.was_previously_verified()) {
            return Some(Trust::Changed);
        }
        // With a store that was lost, the SDK has also forgotten this.
        let verified = self.service.parts().store.verified(MATRIX).await.inspect_err(|error| {
            tracing::error!(%error, "who is verified in Matrix cannot be read");
        });
        let was_verified = verified.ok()?.iter().any(|known| known == person.as_str());
        Some(if was_verified { Trust::Changed } else { Trust::Unverified })
    }

    /// The SDK takes a verification for done also when it had no key to sign the owner with.
    /// Nothing if it had.
    async fn why_not_signed(&self, person: &UserId) -> Option<&'static str> {
        let Ok(client) = self.client() else { return Some(NOT_ASKED) };
        if self.trust_in(&client, person).await == Some(Trust::Verified) {
            return None;
        }
        let asked = client.encryption().request_user_identity(person).await.inspect_err(|error| {
            tracing::debug!(%error, "the keys of an owner in Matrix could not be asked for");
        });
        match self.trust_in(&client, person).await {
            Some(Trust::Verified) => None,
            Some(_) if asked.is_ok() => Some(NOT_SIGNED),
            _ => Some(NOT_ASKED),
        }
    }

    async fn begin(&self, client: &Client, machine: &OlmMachine, step: &Step) {
        let (person, flow) = (&step.sender, step.flow.as_str());
        let encryption = client.encryption();
        let device = match &step.what {
            What::Else => return,
            What::Start => {
                // Without a request before it, as clients did it years ago.
                if machine.get_verification_request(person, flow).is_none()
                    && let Some(Way::SasV1(sas)) = encryption.get_verification(person, flow).await
                {
                    let mut latest = Latest::new(person, flow, None);
                    latest.put(Stage::Ended(OTHER_WAY.to_owned()));
                    self.note(person, latest);
                    _ = sas.cancel().await;
                }
                return;
            }
            What::Request { device } => device.clone(),
        };
        let mut latest = Latest::new(person, flow, device);
        if machine.get_verification_request(person, flow).is_none() {
            // The SDK knows only the devices of people with whom Kuang has an encrypted room.
            if let Err(error) = encryption.request_user_identity(person).await {
                tracing::debug!(%error, "the devices of an owner in Matrix could not be asked for");
            }
            let event = step.event.as_ref().and_then(|event| event.deserialize().ok());
            if let Some(event) = event
                && let Err(error) = machine.receive_verification_event(&event).await
            {
                tracing::debug!(%error, "a request for verification in Matrix could not be read");
            }
        }
        let Some(request) = encryption.get_verification_request(person, flow).await else {
            latest.put(Stage::Ended(NEW_DEVICE.to_owned()));
            self.note(person, latest);
            return;
        };
        if let VerificationRequestState::Cancelled(info) = request.state() {
            // The client has asked for two at once, or was quick to change its mind.
            latest.put(Stage::Ended(why_it_ended(&info)));
            self.note(person, latest);
            return;
        }
        let methods = request.their_supported_methods().unwrap_or_default();
        let is_possible = methods.contains(&VerificationMethod::SasV1);
        latest.request = Some(request.clone());
        self.note(person, latest);
        if !is_possible {
            self.break_off(person, &request, OTHER_WAY).await;
        } else if let Err(error) = request.accept_with_methods(vec![VerificationMethod::SasV1]).await {
            tracing::debug!(%error, "a verification in Matrix could not be begun");
            self.break_off(person, &request, UNSENT).await;
        }
    }

    fn note(&self, person: &UserId, latest: Latest) {
        lock(&self.verifying).latest.insert(person.to_string(), latest);
    }

    async fn break_off(&self, person: &UserId, request: &VerificationRequest, sentence: &str) {
        lock(&self.verifying).put(person, Stage::Ended(sentence.to_owned()));
        if let Ok(Err(error)) = timeout(LEAVE_OFF, request.cancel()).await {
            tracing::debug!(%error, "a client in Matrix could not be told that a verification has ended");
        }
    }

    /// The SDK does it only with a sync that brings something from device to device, which can take any time.
    async fn look_at_the_time(&self, machine: &OlmMachine, person: &UserId) {
        let late = lock(&self.verifying).latest.get(person.as_str()).and_then(|latest| {
            let request = latest.request.clone()?;
            let sas = machine.get_verification(person, &latest.flow);
            let is_late = matches!(sas, Some(OwnWay::SasV1(sas)) if sas.timed_out()) || latest.began.elapsed() > LIMIT;
            is_late.then_some(request)
        });
        if let Some(request) = late {
            self.break_off(person, &request, TOO_LATE).await;
        }
    }

    /// Does what is next in the verification of the person, but never says that the emoji are the same.
    async fn go_on(&self, person: &UserId) {
        let now = lock(&self.verifying).latest.get(person.as_str()).and_then(|latest| latest.request.clone());
        let Some(request) = now else { return };
        let (stage, sas) = match request.state() {
            VerificationRequestState::Transitioned { verification: Way::SasV1(sas) } => {
                if matches!(sas.state(), SasState::Started { .. }) {
                    let ways = vec![ShortAuthenticationString::Decimal, ShortAuthenticationString::Emoji];
                    if !sas.supports_emoji() {
                        return self.break_off(person, &request, OTHER_WAY).await;
                    }
                    if let Err(error) = sas.accept_with_settings(AcceptSettings::with_allowed_methods(ways)).await {
                        tracing::debug!(%error, "a verification in Matrix could not go on");
                        return self.break_off(person, &request, UNSENT).await;
                    }
                }
                (stage_of(&sas), Some(sas))
            }
            VerificationRequestState::Transitioned { .. } => {
                return self.break_off(person, &request, OTHER_WAY).await;
            }
            VerificationRequestState::Cancelled(info) => (Stage::Ended(why_it_ended(&info)), None),
            // The last word of the client comes after both sides have confirmed.
            VerificationRequestState::Done => {
                let sas = lock(&self.verifying).latest.get(person.as_str()).and_then(|latest| latest.sas.clone());
                (sas.as_ref().map_or_else(|| Stage::Ended(UNSEEN.to_owned()), stage_of), sas)
            }
            _ => (Stage::Agreeing, None),
        };
        let stage = match stage {
            Stage::Verified => match self.why_not_signed(person).await {
                Some(sentence) => Stage::Ended(sentence.to_owned()),
                None => Stage::Verified,
            },
            stage => stage,
        };
        if let Some(latest) = lock(&self.verifying).latest.get_mut(person.as_str()) {
            latest.sas = sas;
            latest.put(stage);
        }
    }

    /// The only place that confirms anything. It is about the very keys whose emoji the owner has seen.
    pub(super) async fn answer(&self, id: i64, matches: bool) -> Result<(), String> {
        let _turn = self.turn.lock().await;
        let is_said = |latest: &Latest| latest.shown.id == id && latest.answered == Some(matches);
        if lock(&self.verifying).latest.values().any(is_said) {
            return Ok(());
        }
        let found = lock(&self.verifying).latest.iter().find_map(|(person, latest)| {
            if latest.shown.id != id || !matches!(latest.shown.stage, Stage::Comparing(_)) {
                return None;
            }
            Some((person.clone(), latest.shown.stage.clone(), latest.request.clone()?, latest.sas.clone()?))
        });
        let Some((person, shown, request, sas)) = found else { return Err(NOT_UNDER_WAY.to_owned()) };
        let Ok(person) = UserId::parse(person) else { return Err(NOT_UNDER_WAY.to_owned()) };
        if stage_of(&sas) != shown {
            self.go_on(&person).await;
            return Err(NOT_UNDER_WAY.to_owned());
        }
        let done = async { if matches { sas.confirm().await } else { sas.mismatch().await } };
        match timeout(ANSWER, done).await {
            Ok(Ok(())) => {}
            // What the client is not told it learns by itself, because it waits for a minute at most.
            _ if !matches => {}
            failed => {
                if let Ok(Err(error)) = failed {
                    tracing::debug!(%error, "a verification in Matrix could not be confirmed");
                }
                self.break_off(&person, &request, UNSENT).await;
                return Err(UNSENT.to_owned());
            }
        }
        if let Some(latest) = lock(&self.verifying).latest.get_mut(person.as_str()) {
            latest.answered = Some(matches);
        }
        self.go_on(&person).await;
        Ok(())
    }

    /// Before the SDK forgets what is under way.
    pub(super) async fn end_verifications(&self) {
        // One that hangs does not hold up the next session.
        let _turn = timeout(LEAVE_OFF, self.turn.lock()).await;
        let mut open = Vec::new();
        for latest in lock(&self.verifying).latest.values_mut() {
            open.extend(latest.request.take());
            if !latest.shown.stage.is_over() {
                latest.put(Stage::Ended(RESTARTED.to_owned()));
            }
        }
        let cancelled = futures_util::future::join_all(open.iter().map(VerificationRequest::cancel));
        if timeout(LEAVE_OFF, cancelled).await.is_err() {
            tracing::debug!("a client in Matrix could not be told that a verification has ended");
        }
    }

    /// Why a message is not answered although it can be read. Before the first verification, everything is. After it,
    /// only what comes, encrypted, from a device that the owner has signed.
    pub(super) async fn why_not(
        &self,
        room: &Room,
        sender: &UserId,
        event: &TimelineEvent,
    ) -> Result<Option<Why>, Trouble> {
        let judged = self.judge(room, sender, event.encryption_info()).await;
        // Nothing that comes later in the room depends on it.
        judged.or_else(|trouble| if let Trouble::Never(_) = trouble { Ok(Some(Why::Unproven)) } else { Err(trouble) })
    }

    async fn judge(
        &self,
        room: &Room,
        sender: &UserId,
        info: Option<&Arc<EncryptionInfo>>,
    ) -> Result<Option<Why>, Trouble> {
        let client = room.client();
        let unreadable = || {
            let reason = "The keys of Kuang for Matrix cannot be read; look at the log.".to_owned();
            Trouble::Later { after: None, reason }
        };
        // The SDK does not judge a key again that it has judged before, so new keys of the account come first.
        match self.trust_in(&client, sender).await.ok_or_else(unreadable)? {
            Trust::Unverified => return Ok(None),
            Trust::Verified if info.is_some_and(|info| info.verification_state == VerificationState::Verified) => {
                return Ok(None);
            }
            _ => {}
        }
        // The homeserver, and whoever has the password, can write it in the name of the owner.
        if info.is_none() && !room.latest_encryption_state().await.map_err(|error| Trouble::of(&error))?.is_encrypted()
        {
            return Ok(Some(Why::OpenRoom));
        }
        // The device may have been signed a moment ago.
        client.encryption().request_user_identity(sender).await.map_err(|error| Trouble::of(&error))?;
        if self.trust_in(&client, sender).await.ok_or_else(unreadable)? == Trust::Changed {
            // Without its own keys, Kuang takes nobody for verified.
            let kuang = client.encryption().get_user_identity(room.own_user_id()).await.map_err(|_| unreadable())?;
            // Those that the owner still has to confirm in the browser are known here and nowhere else.
            let has_keys = kuang.is_some_and(|kuang| kuang.is_verified()) && lock(&self.health).confirm_at.is_none();
            return Ok(Some(if has_keys { Why::NewKeys } else { Why::NoKeys }));
        }
        let Some(info) = info else { return Ok(Some(Why::Unsigned)) };
        let now = match info.session_id() {
            Some(session) => room.get_encryption_info(session, sender).await,
            None => None,
        };
        let now = now.unwrap_or_else(|| Arc::clone(info));
        let state = now.verification_state.clone();
        // Of a key that is from before the verification, the SDK only knows whose device has sent it. A device never
        // changes its own keys, so its signature of now counts.
        let is_signed = match (&state, &now.sender_device) {
            (VerificationState::Unverified(VerificationLevel::UnverifiedIdentity), Some(device)) => {
                let device = client.encryption().get_device(sender, device).await.ok().flatten();
                device.is_some_and(|device| device.is_cross_signed_by_owner())
            }
            _ => false,
        };
        Ok(match state {
            _ if is_signed => None,
            VerificationState::Verified => None,
            VerificationState::Unverified(
                VerificationLevel::None(DeviceLinkProblem::InsecureSource) | VerificationLevel::MismatchedSender,
            ) => Some(Why::Unproven),
            VerificationState::Unverified(_) => Some(Why::Unsigned),
        })
    }
}
