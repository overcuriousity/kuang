//! What Kuang measures of its own work, and taking back all that came from one place. For the owner only.

use axum::Json;
use axum::extract::State;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::types::ErrorBody;
use super::{Answer, ApiUser, Sends};
use crate::service::loops::Loops;
use crate::state::AppState;
use crate::store::changes::Kind;
use crate::store::origins::{Left, Origin, TakenBack, Thing};

pub(super) fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(loops)).routes(routes!(undo_from))
}

/// Exactly one of these.
#[derive(Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum TakeBackFrom {
    /// The address of a page that was fetched, also one that led to it.
    Page(String),
    /// The path of a file in the workspace, or its name.
    File(String),
    Run(i64),
}

impl From<TakeBackFrom> for Origin {
    fn from(from: TakeBackFrom) -> Self {
        match from {
            TakeBackFrom::Page(address) => Self::Page(address),
            TakeBackFrom::File(path) => Self::File(path),
            TakeBackFrom::Run(run) => Self::Run(run),
        }
    }
}

#[derive(Serialize, ToSchema)]
struct TakenBackView {
    taken_back: Vec<ThingView>,
    /// What had to stay, with the reason.
    left: Vec<LeftView>,
    /// When something can be learned from there again, as a sentence.
    again: &'static str,
}

#[derive(Serialize, ToSchema)]
struct ThingView {
    kind: Kind,
    /// The number of a memory or a task.
    id: Option<i64>,
    /// The text of a memory or a task, and the name of a skill.
    text: String,
    /// It was written with content from elsewhere than you in view.
    outside: bool,
}

#[derive(Serialize, ToSchema)]
struct LeftView {
    #[serde(flatten)]
    thing: ThingView,
    why: String,
}

impl From<Thing> for ThingView {
    fn from(Thing { kind, item, text, outside }: Thing) -> Self {
        Self { kind, id: matches!(kind, Kind::Memory | Kind::Task).then_some(item), text, outside }
    }
}

/// What each loop by which Kuang gets better is for, what it has measured, and what it did last, with how often each judge is
/// right, the number of test cases, the night, and what Kuang dreams and expects.
#[utoipa::path(get, path = "/loops", responses((status = 200, body = Loops), (status = 403, body = ErrorBody)))]
async fn loops(ApiUser(user): ApiUser, State(st): State<AppState>) -> Answer<Loops> {
    Ok(Json(st.service.loops(&user).await?))
}

/// Take back all that came from one page, file or run, and nothing else. Each part is a change that can be undone in turn.
/// Nothing is learned again from a page or a file while it says the same, and nothing more from a run. What a command has
/// read or fetched is not known, so that only its run can be taken back.
#[utoipa::path(post, path = "/loops/undo", request_body = TakeBackFrom,
    responses((status = 200, body = TakenBackView), (status = 403, body = ErrorBody),
        (status = 422, description = "No run is known to have read that.", body = ErrorBody)))]
async fn undo_from(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Sends(from): Sends<TakeBackFrom>,
) -> Answer<TakenBackView> {
    let TakenBack { back, left, again } = st.service.undo_from(&user, &from.into()).await?;
    let left = left.into_iter().map(|Left { thing, why }| LeftView { thing: thing.into(), why });
    let taken_back = back.into_iter().map(ThingView::from).collect();
    Ok(Json(TakenBackView { taken_back, left: left.collect(), again }))
}
