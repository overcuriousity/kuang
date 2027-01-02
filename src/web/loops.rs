//! What each loop of Kuang is for, what it has measured and done, and taking back all that came from one place.

use askama::Template;
use axum::Router;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use oc_kit::OcError;
use oc_kit::ui::{Html, Icon, Page, Select};
use serde::Deserialize;

use super::learned::{self, Refused, refusal, select};
use super::turn::visible;
use super::{Ctx, Fields, dreams, memories, owners_only, workbench};
use crate::engine::prompt::shown;
use crate::service::loops::{Acted, JudgeView, LoopView, Loops};
use crate::state::AppState;
use crate::store::changes::Kind;
use crate::store::origins::{Left, Origin, TakenBack, Thing};
use crate::tools::path::one_line;

pub fn routes() -> Router<AppState> {
    Router::new().route("/loops", get(loops)).route("/loops/undo", post(undo))
}

#[derive(Template)]
#[template(path = "loops.html")]
struct LoopsPage {
    refused: Html,
    taken: Option<TakenView>,
    on: bool,
    days: u32,
    loops: Vec<OneLoop>,
    left_out: Vec<String>,
    judges: Vec<JudgeView>,
    cases: String,
    night: String,
    /// What the last night has deleted.
    deleted: Vec<String>,
    dreaming: Html,
    kind: Select,
    place: String,
}

struct OneLoop {
    view: LoopView,
    last: Option<LastView>,
}

struct LastView {
    at: String,
    what: Html,
    why: String,
    /// The number, and where it stands in the log.
    change: Option<(i64, String)>,
    undone: bool,
    outside: bool,
}

struct TakenView {
    said: String,
    back: Vec<Html>,
    left: Vec<Html>,
}

#[derive(Template)]
#[template(
    source = "<li class=\"kg-item\"><a class=\"oc-link--data\" href=\"{{ place }}\">{{ name }}</a>\
              {% if !text.as_str().is_empty() %}<span class=\"kg-text\">{{ text }}</span>{% endif %}\
              {% if outside %}<span class=\"oc-secondary\">With text from a web page, a file or a command</span>{% endif %}\
              {% if let Some(why) = why %}<span class=\"oc-secondary\">{{ why }}</span>{% endif %}</li>",
    ext = "html"
)]
struct ThingView {
    place: String,
    name: String,
    text: Html,
    outside: bool,
    why: Option<String>,
}

impl ThingView {
    fn new(Thing { kind, item, text, outside }: Thing, why: Option<String>) -> Self {
        let (place, name, text) = match kind {
            Kind::Memory => (memories::place_of(item), format!("Memory {item}"), visible(&one_line(&text))),
            Kind::Task => ("/tasks".to_owned(), format!("Task {item}"), visible(&one_line(&text))),
            Kind::Skill | Kind::Version => {
                (format!("/skills/{text}#version-{item}"), format!("Skill {text}"), Html::default())
            }
            Kind::Source | Kind::Threshold => ("/memories#changes".to_owned(), text, Html::default()),
            Kind::Recipe | Kind::Forecast => ("/loops#dreaming".to_owned(), text, Html::default()),
        };
        Self { place, name, text, outside, why }
    }
}

impl From<TakenBack> for TakenView {
    fn from(TakenBack { back, left, again }: TakenBack) -> Self {
        let count = u32::try_from(back.len()).unwrap_or(u32::MAX);
        let said = match (count, left.is_empty()) {
            (0, true) => format!("Nothing that came from there is in use. {again}"),
            (0, false) => format!("Nothing was taken back. {again}"),
            (count, _) => format!(
                "{} taken back. {again}",
                if count == 1 { "1 entry".to_owned() } else { format!("{count} entries") }
            ),
        };
        Self {
            said,
            back: back.into_iter().map(|thing| Html::render(&ThingView::new(thing, None))).collect(),
            left: left.into_iter().map(|Left { thing, why }| Html::render(&ThingView::new(thing, Some(why)))).collect(),
        }
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct Asked {
    kind: String,
    place: String,
}

impl Asked {
    fn origin(&self) -> Result<Origin, OcError> {
        let place = self.place.trim();
        match self.kind.as_str() {
            "page" => Ok(Origin::Page(place.to_owned())),
            "file" => Ok(Origin::File(place.to_owned())),
            "run" => place.parse().map(Origin::Run).map_err(|_| {
                OcError::Unprocessable(
                    "This is no number of a run. It stands at the top of the page of the run.".into(),
                )
            }),
            _ => Err(OcError::Unprocessable("Choose a page, a file or a run.".into())),
        }
    }
}

/// What the address of the page says.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Place {
    /// The first change in the log of dreams.
    changes: String,
    /// The change that was just made.
    done: String,
}

async fn loops(
    State(st): State<AppState>,
    ctx: Ctx,
    place: Result<Query<Place>, QueryRejection>,
) -> Result<Page, OcError> {
    let Query(Place { changes, done }) = place.map_err(|_| OcError::NotFound)?;
    let (from, done) = (learned::number(&changes)?, learned::number(&done)?);
    let mut page = page(&st, &ctx, Html::default(), None, Asked::default(), from).await?;
    if let Some(change) = done {
        page.notices = learned::done(&st, &ctx, change).await?;
    }
    Ok(page)
}

pub(super) async fn refused(st: &AppState, ctx: &Ctx, status: StatusCode, why: Refused) -> Result<Response, OcError> {
    Ok((status, page(st, ctx, Html::render(&why), None, Asked::default(), None).await?).into_response())
}

async fn undo(State(st): State<AppState>, ctx: Ctx, Fields(asked): Fields<Asked>) -> Result<Response, OcError> {
    // Before anything is said about what was written.
    if !st.service.is_owner(&ctx.user) {
        return Err(OcError::NotFound);
    }
    let done = match asked.origin() {
        Ok(origin) => st.service.undo_from(&ctx.user, &origin).await.map_err(owners_only),
        Err(error) => Err(error),
    };
    match done {
        Ok(taken) => {
            Ok(page(&st, &ctx, Html::default(), Some(taken.into()), Asked::default(), None).await?.into_response())
        }
        Err(error) => {
            let (status, sentence): (StatusCode, String) = refusal(error)?;
            let refused = Html::render(&Refused::from(sentence));
            Ok((status, page(&st, &ctx, refused, None, asked, None).await?).into_response())
        }
    }
}

async fn page(
    st: &AppState,
    ctx: &Ctx,
    refused: Html,
    taken: Option<TakenView>,
    asked: Asked,
    changes: Option<i64>,
) -> Result<Page, OcError> {
    let timezone = &st.settings.timezone;
    let Loops { on, days, loops, left_out, judges, cases, night, dreaming, .. } =
        st.service.loops(&ctx.user).await.map_err(owners_only)?;
    let last = |acted: &Acted| LastView {
        at: shown(acted.at, timezone, "%Y-%m-%d %H:%M"),
        what: visible(&acted.what),
        why: acted.why.clone(),
        change: acted.change.map(|change| (change, learned::place_of(acted.area, change))),
        undone: acted.undone,
        outside: acted.outside,
    };
    let kinds = [("page", "Web page"), ("file", "File"), ("run", "Run")];
    let kinds = kinds.map(|(name, label)| (name.to_owned(), label.to_owned())).to_vec();
    let body = Html::render(&LoopsPage {
        refused,
        taken,
        on,
        days,
        loops: loops.into_iter().map(|view| OneLoop { last: view.last.as_ref().map(last), view }).collect(),
        left_out: left_out.into_iter().map(|one| one.told).collect(),
        judges,
        cases: cases.told(),
        night: night.told(timezone),
        deleted: night.lines(),
        dreaming: dreams::part(st, ctx, dreaming, changes).await?,
        kind: select("kind", "It came from", kinds, if asked.kind.is_empty() { "page" } else { &asked.kind }),
        place: asked.place,
    });
    Ok(workbench(st, ctx, &[("/loops".into(), "Loops".into())], "Loops", body))
}
