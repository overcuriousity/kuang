//! The messengers, for the owner only.

use axum::Json;
use axum::extract::{Path, State};
use oc_kit::identity::users::User;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::types::ErrorBody;
use super::{Answer, ApiUser, Sends};
use crate::channels::{ChannelName, ChatKind, Checking, Emoji, Stage, State as Health, Trust};
use crate::service::channels::{ChatDetail, Connections, Failed, Messenger, Setup};
use crate::state::AppState;
use crate::store::ParcelKind;

pub(super) fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(connections))
        .routes(routes!(answer_verification))
        .routes(routes!(retry_parcel))
        .routes(routes!(discard_parcel))
        .routes(routes!(restore_parcel))
}

#[derive(Serialize, ToSchema)]
struct ConnectionsView {
    messengers: Vec<MessengerView>,
    /// The newest messages that were given up.
    failed: Vec<FailedView>,
    /// How many there are in all.
    all_failed: u32,
    /// The time zone of the server.
    timezone: String,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum StateView {
    /// It is not configured.
    Off,
    Starting,
    Connected,
    Failing,
}

#[derive(Serialize, ToSchema)]
struct MessengerView {
    name: ChannelName,
    state: StateView,
    #[serde(with = "time::serde::rfc3339::option")]
    connected_since: Option<OffsetDateTime>,
    /// What is wrong or what you may want to do.
    about: Option<String>,
    /// Where you have to confirm something in the browser. Kuang goes on by itself then.
    confirm_at: Option<String>,
    /// Your addresses, with whether Kuang knows their keys. Only for Matrix.
    people: Vec<PersonView>,
    verifications: Vec<VerificationView>,
    chats: Vec<ChatView>,
}

#[derive(Serialize, ToSchema)]
struct PersonView {
    address: String,
    trust: Trust,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum StageView {
    Agreeing,
    /// You have to say whether your client shows the same emoji.
    Comparing,
    /// You have confirmed it here, and not in your client yet.
    Confirmed,
    Verified,
    Ended,
}

#[derive(Serialize, ToSchema)]
struct VerificationView {
    /// Another one for each row of emoji.
    id: i64,
    person: String,
    device: Option<String>,
    stage: StageView,
    emoji: Vec<Emoji>,
    /// Why it has ended without a result.
    reason: Option<String>,
}

#[derive(Serialize, ToSchema)]
struct ChatView {
    id: i64,
    name: String,
    kind: ChatKind,
    /// Only of your own chats, because the threads of others are not yours.
    thread: Option<i64>,
    /// Missing while it is not known.
    encrypted: Option<bool>,
    /// How many messages wait to be sent.
    waiting: u32,
    waits_for: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    next_at: Option<OffsetDateTime>,
}

#[derive(Serialize, ToSchema)]
struct FailedView {
    id: i64,
    messenger: ChannelName,
    chat: String,
    kind: ParcelKind,
    /// The text or the name of the file, but only of your own chats.
    text: Option<String>,
    reason: String,
    /// The first part of it was sent.
    begun: bool,
    #[serde(with = "time::serde::rfc3339::option")]
    failed_at: Option<OffsetDateTime>,
}

impl StateView {
    /// With what is wrong or what the owner may want to do.
    pub(super) fn of(health: Health) -> (Self, Option<String>) {
        match health {
            Health::Starting => (Self::Starting, None),
            Health::Connected { hint, .. } => (Self::Connected, hint),
            Health::Failing(sentence) => (Self::Failing, Some(sentence)),
        }
    }
}

impl From<Messenger> for MessengerView {
    fn from(messenger: Messenger) -> Self {
        let Messenger { name, setup, confirm_at, verification, chats } = messenger;
        let connected_since = match &setup {
            Setup::Running(Health::Connected { since, .. }) => Some(*since),
            _ => None,
        };
        let (state, about) = match setup {
            Setup::Missing(sentence) => (StateView::Off, Some(sentence)),
            Setup::Running(health) => StateView::of(health),
        };
        let verification = verification.unwrap_or_default();
        let people = verification.people.into_iter().map(|(address, trust)| PersonView { address, trust });
        let verifications = verification.latest.into_iter().map(Into::into).collect();
        let chats = chats.into_iter().map(Into::into).collect();
        Self { name, state, connected_since, about, confirm_at, people: people.collect(), verifications, chats }
    }
}

impl From<Checking> for VerificationView {
    fn from(Checking { id, person, device, stage }: Checking) -> Self {
        let (stage, emoji, reason) = match stage {
            Stage::Agreeing => (StageView::Agreeing, Vec::new(), None),
            Stage::Comparing(emoji) => (StageView::Comparing, emoji, None),
            Stage::Confirmed => (StageView::Confirmed, Vec::new(), None),
            Stage::Verified => (StageView::Verified, Vec::new(), None),
            Stage::Ended(reason) => (StageView::Ended, Vec::new(), Some(reason)),
        };
        Self { id, person, device, stage, emoji, reason }
    }
}

impl From<ChatDetail> for ChatView {
    fn from(ChatDetail { known, is_encrypted, waits_for }: ChatDetail) -> Self {
        Self {
            id: known.chat.id,
            name: known.name,
            kind: known.chat.kind,
            thread: (known.chat.kind == ChatKind::Owner).then_some(known.chat.thread),
            encrypted: is_encrypted,
            waiting: known.waiting,
            waits_for,
            next_at: known.next_at,
        }
    }
}

impl From<Failed> for FailedView {
    fn from(Failed { parcel, chat, name, text }: Failed) -> Self {
        Self {
            id: parcel.id,
            messenger: chat.channel,
            chat: name,
            kind: parcel.kind,
            text,
            reason: parcel.error,
            begun: parcel.is_begun,
            failed_at: parcel.failed_at,
        }
    }
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct Compared {
    /// Your client shows the same emoji in the same order. With `false` nothing is verified.
    matches: bool,
}

async fn now(st: &AppState, user: &User) -> Answer<ConnectionsView> {
    let Connections { messengers, failed, all_failed } = st.service.connections(user).await?;
    Ok(Json(ConnectionsView {
        messengers: messengers.into_iter().map(Into::into).collect(),
        failed: failed.into_iter().map(Into::into).collect(),
        all_failed,
        timezone: st.service.timezone().to_owned(),
    }))
}

/// The messengers: how they are, their chats, what was not sent, and the verification of Kuang in Matrix.
#[utoipa::path(get, path = "/connections", 
    responses((status = 200, body = ConnectionsView), (status = 403, body = ErrorBody)))]
async fn connections(State(st): State<AppState>, ApiUser(user): ApiUser) -> Answer<ConnectionsView> {
    now(&st, &user).await
}

/// Say whether your Matrix client and Kuang show the same emoji.
#[utoipa::path(
    post,
    path = "/connections/verification/{id}",
    params(("id" = i64, Path)),
    request_body = Compared,
    responses(
        (status = 200, body = ConnectionsView),
        (status = 403, body = ErrorBody),
        (status = 409, description = "It is no longer under way.", body = ErrorBody),
    )
)]
async fn answer_verification(
    State(st): State<AppState>,
    ApiUser(user): ApiUser,
    Path(id): Path<i64>,
    Sends(Compared { matches }): Sends<Compared>,
) -> Answer<ConnectionsView> {
    st.service.answer_verification(&user, id, matches).await?;
    now(&st, &user).await
}

/// Send a message after all that was given up.
#[utoipa::path(
    post,
    path = "/connections/outbox/{id}/retry",
    params(("id" = i64, Path)),
    responses(
        (status = 200, body = ConnectionsView),
        (status = 403, body = ErrorBody),
        (status = 409, description = "It is not among those that were given up.", body = ErrorBody),
    )
)]
async fn retry_parcel(
    State(st): State<AppState>,
    ApiUser(user): ApiUser,
    Path(id): Path<i64>,
) -> Answer<ConnectionsView> {
    st.service.retry_parcel(&user, id).await?;
    now(&st, &user).await
}

/// Leave a message unsent that was given up.
#[utoipa::path(
    post,
    path = "/connections/outbox/{id}/discard",
    params(("id" = i64, Path)),
    responses(
        (status = 200, body = ConnectionsView),
        (status = 403, body = ErrorBody),
        (status = 409, description = "It is not among those that were given up.", body = ErrorBody),
    )
)]
async fn discard_parcel(
    State(st): State<AppState>,
    ApiUser(user): ApiUser,
    Path(id): Path<i64>,
) -> Answer<ConnectionsView> {
    st.service.discard_parcel(&user, id).await?;
    now(&st, &user).await
}

/// Take back that a message was discarded.
#[utoipa::path(
    post,
    path = "/connections/outbox/{id}/restore",
    params(("id" = i64, Path)),
    responses(
        (status = 200, body = ConnectionsView),
        (status = 403, body = ErrorBody),
        (status = 409, description = "It was not discarded.", body = ErrorBody),
    )
)]
async fn restore_parcel(
    State(st): State<AppState>,
    ApiUser(user): ApiUser,
    Path(id): Path<i64>,
) -> Answer<ConnectionsView> {
    st.service.restore_parcel(&user, id).await?;
    now(&st, &user).await
}
