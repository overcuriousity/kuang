//! The messengers: how they are, what they were not able to send, and the verification of Kuang in Matrix.

use std::hash::{DefaultHasher, Hash, Hasher};

use askama::Template;
use axum::Router;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{Html as Body, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use oc_kit::OcError;
use oc_kit::trash::UNDO_MS;
use oc_kit::ui::{Html, Icon, IconSize};
use serde::Deserialize;

use super::learned::{Refused, refusal};
use super::turn::visible;
use super::{Ctx, Fields, Id, owners_only, workbench};
use crate::channels::{ChatKind, Checking, Emoji, Stage, State as Health, Trust};
use crate::engine::prompt::shown;
use crate::service::channels::{ChatDetail, Failed, Messenger, Setup};
use crate::state::AppState;
use crate::store::ParcelKind;
use crate::tools::path::one_line;

const TIME: &str = "%Y-%m-%d %H:%M";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/connections", get(connections))
        .route("/connections/live", get(live))
        .route("/connections/verification/{id}", post(answer))
        .route("/connections/outbox/{id}/{action}", post(act))
}

#[derive(Template)]
#[template(path = "connections.html")]
struct ConnectionsPage {
    refused: Option<Html>,
    messengers: Html,
    verification: Option<Html>,
    chats: Vec<ChatView>,
    failed: Vec<FailedView>,
    all_failed: usize,
}

/// Says what was discarded, with the way back.
#[derive(Template)]
#[template(
    source = "<div class=\"oc-notice oc-notice--success\" role=\"status\" data-oc-autohide=\"{{ UNDO_MS }}\">\
              {{ Icon::Success }}<span class=\"oc-notice__text\">Discarded what was not sent</span>\
              <form method=\"post\" action=\"/connections/outbox/{{ id }}/restore\"><button type=\"submit\" \
              class=\"oc-btn\">Undo</button></form></div>\n",
    ext = "html"
)]
struct Undo {
    id: i64,
}

/// Asks for itself again and again, and says for that what the page has.
#[derive(Template)]
#[template(path = "messengers.html")]
struct Messengers {
    messengers: Vec<MessengerView>,
    seen: String,
    /// In seconds. While somebody compares emoji, more often.
    every: u32,
}

#[derive(Template)]
#[template(path = "verification.html")]
struct VerificationView {
    people: Vec<(String, Trust)>,
    latest: Vec<Checked>,
    /// In the place of the one that the page has.
    is_swapped: bool,
}

struct Checked {
    id: i64,
    person: String,
    device: Option<Html>,
    stage: Stage,
}

struct MessengerView {
    key: String,
    name: &'static str,
    state: Html,
    /// With commands in backticks.
    sentence: Option<Vec<(bool, String)>>,
    confirm_at: Option<String>,
}

struct ChatView {
    id: i64,
    name: String,
    thread: Option<i64>,
    kind: &'static str,
    is_open: bool,
    waiting: u32,
    reason: Option<String>,
    next: Option<String>,
}

struct FailedView {
    id: i64,
    what: &'static str,
    chat: String,
    thread: Option<i64>,
    text: Option<Html>,
    /// It is only the start, or its lines were put together.
    is_cut: bool,
    error: String,
    when: Option<String>,
    is_begun: bool,
}

impl VerificationView {
    /// Whether emoji are to be expected, or were there a moment ago.
    fn is_open(&self) -> bool {
        !self.latest.is_empty() || self.people.iter().any(|(_, trust)| *trust != Trust::Verified)
    }

    fn emoji(stage: &Stage) -> Option<&[Emoji]> {
        if let Stage::Comparing(emoji) = stage { Some(emoji) } else { None }
    }
}

/// Every other piece stands in backticks.
fn pieces(sentence: &str) -> Vec<(bool, String)> {
    let pieces = sentence.split('`').enumerate();
    pieces.map(|(number, piece)| (number % 2 == 1, piece.to_owned())).collect()
}

fn status(kind: &str, icon: Icon, text: &str) -> Html {
    let icon = icon.sized(IconSize::Row);
    Html::raw(format!("<span class=\"oc-status oc-status--{kind}\">{icon}<span>{text}</span></span>"))
}

fn messenger(messenger: &Messenger, timezone: &str) -> MessengerView {
    let (state, sentence) = match &messenger.setup {
        Setup::Missing(sentence) => (Html::raw("<span class=\"oc-secondary\">Off</span>"), Some(sentence)),
        Setup::Running(Health::Starting) => (Html::raw("<span class=\"oc-secondary\">Starting</span>"), None),
        Setup::Running(Health::Connected { since, hint }) => {
            let since = shown(*since, timezone, &format!("Connected since {TIME}"));
            (status("success", Icon::Success, &since), hint.as_ref())
        }
        Setup::Running(Health::Failing(sentence)) => (status("danger", Icon::Danger, "Does not work"), Some(sentence)),
    };
    let is_web = |address: &String| address.starts_with("https://") || address.starts_with("http://");
    MessengerView {
        key: messenger.name.title().to_ascii_lowercase(),
        name: messenger.name.title(),
        state,
        sentence: sentence.map(|sentence| pieces(sentence)),
        confirm_at: messenger.confirm_at.clone().filter(is_web),
    }
}

/// The part of the page that changes by itself: the messengers, and the verification if one of them has any. `seen` is
/// what the page has of both; of the verification nothing is given if that is the same, because it is read out.
fn live_part(st: &AppState, messengers: &[Messenger], seen: Option<&str>) -> Option<(Html, Option<Html>)> {
    let all = messengers.iter();
    let messengers: Vec<_> = all.clone().map(|one| messenger(one, &st.settings.timezone)).collect();
    let mut view = None;
    for verification in all.filter_map(|messenger| messenger.verification.as_ref()) {
        let latest = verification.latest.iter().map(|Checking { id, person, device, stage }| Checked {
            id: *id,
            person: person.clone(),
            device: device.as_ref().map(|device| visible(&one_line(device))),
            stage: stage.clone(),
        });
        let people = verification.people.clone();
        view = Some(VerificationView { people, latest: latest.collect(), is_swapped: false });
    }
    let is_under_way = view.as_ref().is_some_and(|view| view.latest.iter().any(|latest| !latest.stage.is_over()));
    let mut fresh = Messengers { messengers, seen: String::new(), every: if is_under_way { 2 } else { 5 } };
    let of_messengers = hash(&Html::render(&fresh));
    let of_verification = view.as_ref().map_or(0, |view| hash(&Html::render(view)));
    fresh.seen = format!("{of_messengers:x}-{of_verification:x}");
    let (had_messengers, had_verification) = seen.and_then(|seen| seen.split_once('-')).unwrap_or_default();
    let is_heard = had_verification == format!("{of_verification:x}");
    if is_heard && had_messengers == format!("{of_messengers:x}") {
        return None;
    }
    let verification = view.filter(|_| !is_heard).map(|mut view| {
        view.is_swapped = seen.is_some();
        Html::render(&view)
    });
    Some((Html::render(&fresh), verification))
}

fn hash(html: &Html) -> u64 {
    let mut hasher = DefaultHasher::new();
    html.to_string().hash(&mut hasher);
    hasher.finish()
}

fn chat(chat: &ChatDetail, timezone: &str) -> ChatView {
    let ChatDetail { known, is_encrypted, waits_for } = chat;
    ChatView {
        id: known.chat.id,
        name: known.name.clone(),
        thread: (known.chat.kind == ChatKind::Owner).then_some(known.chat.thread),
        kind: match known.chat.kind {
            ChatKind::Owner => "With you",
            ChatKind::Guest => "With a guest",
            ChatKind::Group => "Group",
        },
        is_open: *is_encrypted == Some(false),
        waiting: known.waiting,
        reason: waits_for.clone(),
        next: known.next_at.map(|at| shown(at, timezone, TIME)),
    }
}

fn failed(failed: &Failed, timezone: &str) -> FailedView {
    let Failed { parcel, chat, name, text } = failed;
    let start = text.as_ref().map(|text| one_line(text));
    let is_cut = start != *text;
    FailedView {
        id: parcel.id,
        what: match parcel.kind {
            ParcelKind::Answer => "An answer",
            ParcelKind::Correction => "A correction",
            ParcelKind::Doubt => "What a check says of an answer",
            ParcelKind::Approval => "A question for your approval",
            ParcelKind::Failure => "Why an answer failed",
            ParcelKind::Reply => "The answer to a command",
            ParcelKind::File => "A file",
        },
        chat: name.clone(),
        thread: (chat.kind == ChatKind::Owner).then_some(chat.thread),
        text: start.map(|start| visible(&start)),
        is_cut,
        error: parcel.error.clone(),
        when: parcel.failed_at.map(|at| shown(at, timezone, TIME)),
        is_begun: parcel.is_begun,
    }
}

async fn page(st: &AppState, ctx: &Ctx, refused: Option<String>, notices: Html) -> Result<Response, OcError> {
    let connections = st.service.connections(&ctx.user).await.map_err(owners_only)?;
    let timezone = &st.settings.timezone;
    let (messengers, verification) = live_part(st, &connections.messengers, None).unwrap_or_default();
    let body = ConnectionsPage {
        refused: refused.map(|refused| Html::render(&Refused::from(refused))),
        messengers,
        verification,
        chats: connections.messengers.iter().flat_map(|one| &one.chats).map(|one| chat(one, timezone)).collect(),
        failed: connections.failed.iter().map(|one| failed(one, timezone)).collect(),
        all_failed: connections.all_failed as usize,
    };
    let trail = [("/connections".into(), "Connections".into())];
    let mut page = workbench(st, ctx, &trail, "Connections", Html::render(&body));
    page.notices = notices;
    Ok(page.into_response())
}

#[derive(Default, Deserialize)]
struct Asked {
    /// The entry that was just discarded.
    discarded: Option<i64>,
}

async fn connections(
    State(st): State<AppState>,
    ctx: Ctx,
    asked: Result<Query<Asked>, QueryRejection>,
) -> Result<Response, OcError> {
    let Query(asked) = asked.map_err(|_| OcError::NotFound)?;
    let notices = asked.discarded.map(|id| Html::render(&Undo { id })).unwrap_or_default();
    page(&st, &ctx, None, notices).await
}

#[derive(Deserialize)]
struct Seen {
    #[serde(default)]
    seen: String,
}

async fn live(
    State(st): State<AppState>,
    ctx: Ctx,
    asked: Result<Query<Seen>, QueryRejection>,
) -> Result<Response, OcError> {
    let Query(Seen { seen }) = asked.map_err(|_| OcError::NotFound)?;
    let messengers = st.service.messengers(&ctx.user).map_err(owners_only)?;
    Ok(match live_part(&st, &messengers, Some(&seen)) {
        Some((messengers, verification)) => {
            Body(format!("{messengers}{}", verification.unwrap_or_default())).into_response()
        }
        None => StatusCode::NO_CONTENT.into_response(),
    })
}

#[derive(Deserialize)]
struct Answered {
    /// Not `matches`: a field hides what a form has under the same name, and htmx calls that.
    same: Same,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Same {
    Yes,
    No,
}

async fn answer(
    State(st): State<AppState>,
    ctx: Ctx,
    Id(id): Id,
    fields: Result<Fields<Answered>, Response>,
) -> Result<Response, OcError> {
    if !st.service.is_owner(&ctx.user) {
        return Err(OcError::NotFound);
    }
    let Fields(Answered { same }) = match fields {
        Ok(fields) => fields,
        Err(refused) => return Ok(refused),
    };
    match st.service.answer_verification(&ctx.user, id, same == Same::Yes).await {
        Ok(()) => Ok(Redirect::to("/connections#verification").into_response()),
        Err(error) => refuse(&st, &ctx, owners_only(error)).await,
    }
}

async fn act(
    State(st): State<AppState>,
    ctx: Ctx,
    asked: Result<Path<(i64, String)>, PathRejection>,
) -> Result<Response, OcError> {
    let Path((id, action)) = asked.map_err(|_| OcError::NotFound)?;
    let (service, user) = (&st.service, &ctx.user);
    let (done, place) = match action.as_str() {
        "retry" => (service.retry_parcel(user, id).await, "/connections#chats".to_owned()),
        "discard" => (service.discard_parcel(user, id).await, format!("/connections?discarded={id}")),
        "restore" => (service.restore_parcel(user, id).await, format!("/connections#failed-{id}")),
        _ => return Err(OcError::NotFound),
    };
    match done {
        Ok(()) => Ok(Redirect::to(&place).into_response()),
        Err(error) => refuse(&st, &ctx, owners_only(error)).await,
    }
}

/// The page with why it was not done, if that belongs there.
async fn refuse(st: &AppState, ctx: &Ctx, error: OcError) -> Result<Response, OcError> {
    let (status, sentence) = refusal(error)?;
    Ok((status, page(st, ctx, Some(sentence), Html::default()).await?).into_response())
}
