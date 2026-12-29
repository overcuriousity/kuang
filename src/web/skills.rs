//! The skills of the owner, and a page for each with its versions and the runs that have read it.

use askama::Template;
use axum::Router;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use oc_kit::OcError;
use oc_kit::ui::{Html, Icon};
use serde::Deserialize;

use super::diff::compared;
use super::learned::{Refused, done, log, number, origin, refusal};
use super::markdown::to_html;
use super::turn::visible;
use super::{Ctx, Fields, owners_only, workbench};
use crate::engine::prompt::shown;
use crate::service::learned::{SkillAction, VersionAction, WaitingVersion};
use crate::state::AppState;
use crate::store::Verdict;
use crate::store::changes::Area;
use crate::store::skills::{Reader, Skill, SkillVersion, VersionState, Versioned, WhyItWaits};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/skills", get(skills).post(add))
        .route("/skills/{name}", get(skill))
        .route("/skills/{name}/edit", post(edit))
        .route("/skills/{name}/delete", post(delete))
        .route("/skills/{name}/restore", post(restore))
        .route("/skills/{name}/versions/{number}/{action}", post(act))
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct Asked {
    /// The first change in the log.
    changes: String,
    /// The change that was just made.
    done: String,
}

/// The fields of a form that may have been refused.
#[derive(Default)]
struct SkillForm {
    name: String,
    summary: String,
    documentation: String,
    refused: Option<String>,
}

#[derive(Template)]
#[template(path = "skills.html")]
struct SkillsPage {
    is_off: bool,
    refused: Html,
    waiting: Vec<Html>,
    add: Option<(bool, SkillForm)>,
    skills: Vec<SkillView>,
    log: Html,
}

struct SkillView {
    name: String,
    is_active: bool,
    /// The summary, the number and the origin of the version in use.
    current: Option<(Html, u32, &'static str)>,
    outside: bool,
    rate: String,
}

#[derive(Template)]
#[template(path = "skill.html")]
struct SkillPage {
    is_off: bool,
    refused: Html,
    skill: SkillView,
    waiting: Vec<Html>,
    documentation: Option<Html>,
    edit: Option<SkillForm>,
    versions: Vec<VersionView>,
    /// The run, the version it has read, how it has ended and when.
    readers: Vec<(i64, u32, &'static str, String)>,
}

struct VersionView {
    id: i64,
    number: u32,
    summary: Html,
    documentation: Html,
    created: String,
    origin: &'static str,
    outside: bool,
    run: Option<i64>,
    in_use: bool,
    is_rejected: bool,
    can_use: bool,
}

/// An entry for a version that the owner is to decide about.
#[derive(Template)]
#[template(path = "waiting_version.html")]
struct WaitingView {
    id: i64,
    name: String,
    number: u32,
    why: &'static str,
    made_of: Vec<i64>,
    created: String,
    origin: &'static str,
    outside: bool,
    run: Option<i64>,
    summary: Html,
    documentation: Html,
    /// The number of the version in use, and what is different in the summary and in the documentation.
    changes: Option<(u32, Option<Html>, Html)>,
    /// It stands on the page of all skills, which is where the owner stays then.
    is_listed: bool,
}

impl SkillView {
    fn new(skill: &Skill) -> Self {
        let runs = skill.rate.met + skill.rate.not_met;
        Self {
            name: skill.name.clone(),
            is_active: skill.is_active(),
            current: skill
                .current
                .as_ref()
                .map(|version| (visible(&version.summary), version.version, origin(version.source))),
            outside: skill.current.as_ref().is_some_and(|version| version.outside),
            rate: match runs {
                0 => "No verdicts yet".into(),
                1 => format!("Right in {} of 1 run", skill.rate.met),
                runs => format!("Right in {} of {runs} runs", skill.rate.met),
            },
        }
    }
}

impl WaitingView {
    fn new(waiting: WaitingVersion, timezone: &str, is_listed: bool) -> Self {
        let WaitingVersion { of: Versioned { skill, version }, why, made_of } = waiting;
        let changes = skill.current.map(|current| {
            let summary = (current.summary != version.summary).then(|| compared(&current.summary, &version.summary));
            (current.version, summary, compared(&current.documentation, &version.documentation))
        });
        Self {
            id: version.id,
            name: skill.name,
            number: version.version,
            why: match why {
                WhyItWaits::Draft => "because Kuang has drafted it by itself",
                WhyItWaits::InUseFromOutside => "because the version in use was written with outside content in view",
                WhyItWaits::ReadFromOutside => {
                    "because a skill that was written with outside content in view was read before it was written"
                }
                WhyItWaits::Outside => "because outside content was in view when it was written",
                WhyItWaits::InUseOfOwner => "because the version in use is yours",
                WhyItWaits::TakenBack => "because you have undone its approval",
            },
            made_of,
            created: shown(version.created_at, timezone, "%Y-%m-%d %H:%M"),
            origin: origin(version.source),
            outside: version.outside,
            run: version.run_id,
            summary: visible(&version.summary),
            documentation: visible(&version.documentation),
            changes,
            is_listed,
        }
    }
}

/// What the page says about something that was not done.
#[derive(Default)]
struct Outcome {
    status: StatusCode,
    refused: Html,
    form: Option<SkillForm>,
}

impl Outcome {
    fn new(status: StatusCode, refused: Refused) -> Self {
        Self { status, refused: Html::render(&refused), form: None }
    }
}

async fn skills(
    State(st): State<AppState>,
    ctx: Ctx,
    asked: Result<Query<Asked>, QueryRejection>,
) -> Result<Response, OcError> {
    let Query(asked) = asked.map_err(|_| OcError::NotFound)?;
    list(&st, &ctx, asked, Outcome::default()).await
}

/// The page with the reason why something was not undone.
pub(super) async fn refused(
    st: &AppState,
    ctx: &Ctx,
    status: StatusCode,
    refused: Refused,
) -> Result<Response, OcError> {
    list(st, ctx, Asked::default(), Outcome::new(status, refused)).await
}

async fn list(st: &AppState, ctx: &Ctx, asked: Asked, outcome: Outcome) -> Result<Response, OcError> {
    let is_off = !st.settings.skills.enabled;
    let skills = st.service.skills(&ctx.user).await.map_err(owners_only)?;
    let mut waiting = Vec::new();
    for skill in &skills {
        waiting.extend(st.service.waiting_versions(&ctx.user, skill).await?);
    }
    waiting.sort_by_key(|waiting| std::cmp::Reverse(waiting.of.version.id));
    let entry = |waiting| Html::render(&WaitingView::new(waiting, &st.settings.timezone, true));
    let is_open = skills.is_empty() || outcome.form.is_some();
    let body = Html::render(&SkillsPage {
        is_off,
        refused: outcome.refused,
        waiting: waiting.into_iter().map(entry).collect(),
        add: (!is_off).then(|| (is_open, outcome.form.unwrap_or_default())),
        skills: skills.iter().map(SkillView::new).collect(),
        log: log(st, ctx, Area::Skills, number(&asked.changes)?).await?,
    });
    let mut page = workbench(st, ctx, &[("/skills".into(), "Skills".into())], "Skills", body);
    if let Some(change) = number(&asked.done)? {
        page.notices = done(st, ctx, change).await?;
    }
    Ok((outcome.status, page).into_response())
}

/// The name in an address. Without one there is no such page.
type Name = Result<Path<String>, PathRejection>;

fn named(name: Name) -> Result<String, OcError> {
    name.map(|Path(name)| name).map_err(|_| OcError::NotFound)
}

async fn skill(
    State(st): State<AppState>,
    ctx: Ctx,
    name: Name,
    asked: Result<Query<Asked>, QueryRejection>,
) -> Result<Response, OcError> {
    let Query(asked) = asked.map_err(|_| OcError::NotFound)?;
    one(&st, &ctx, &named(name)?, asked, Outcome::default()).await
}

async fn one(st: &AppState, ctx: &Ctx, name: &str, asked: Asked, outcome: Outcome) -> Result<Response, OcError> {
    let (service, user, timezone) = (&st.service, &ctx.user, &st.settings.timezone);
    let is_off = !st.settings.skills.enabled;
    let skill = service.skill(user, name).await.map_err(owners_only)?;
    let is_active = skill.is_active();
    let waiting = service.waiting_versions(user, &skill).await?;
    let in_use = skill.current.as_ref().map(|version| version.id);
    let versions = service.versions(user, &skill).await?;
    // Of a deleted skill, those that wait have no entry of their own.
    let rest = versions.into_iter().filter(|version| !(is_active && version.waits()));
    let version = |version: SkillVersion| VersionView {
        id: version.id,
        number: version.version,
        summary: visible(&version.summary),
        documentation: visible(&version.documentation),
        created: shown(version.created_at, timezone, "%Y-%m-%d %H:%M"),
        origin: origin(version.source),
        outside: version.outside,
        run: version.run_id,
        in_use: in_use == Some(version.id),
        is_rejected: version.state == VersionState::Rejected,
        can_use: is_active && version.state == VersionState::Approved && in_use != Some(version.id),
    };
    let reader = |Reader { run, version, verdict, at }: Reader| {
        let verdict = match verdict {
            Verdict::Met => "Reached",
            Verdict::NotMet => "Not reached",
            Verdict::Blocked => "Blocked",
            Verdict::Unknown => "No verdict",
        };
        (run, version, verdict, shown(at, timezone, "%Y-%m-%d %H:%M"))
    };
    let current = skill.current.as_ref();
    let edit = (is_active && !is_off).then(|| {
        outcome.form.unwrap_or_else(|| SkillForm {
            summary: current.map(|version| version.summary.clone()).unwrap_or_default(),
            documentation: current.map(|version| version.documentation.clone()).unwrap_or_default(),
            ..SkillForm::default()
        })
    });
    let body = Html::render(&SkillPage {
        is_off,
        refused: outcome.refused,
        skill: SkillView::new(&skill),
        waiting: waiting.into_iter().map(|waiting| Html::render(&WaitingView::new(waiting, timezone, false))).collect(),
        documentation: current.map(|version| to_html(&version.documentation)),
        edit,
        versions: rest.map(version).collect(),
        readers: service.readers(user, &skill).await?.into_iter().map(reader).collect(),
    });
    let place = (format!("/skills/{}", skill.name), skill.name.clone());
    let mut page = workbench(st, ctx, &[("/skills".into(), "Skills".into()), place], &skill.name, body);
    if let Some(change) = number(&asked.done)? {
        page.notices = done(st, ctx, change).await?;
    }
    Ok((outcome.status, page).into_response())
}

/// Browsers leave out nothing, but a request by hand may.
#[derive(Deserialize)]
struct Texts {
    #[serde(default)]
    name: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    documentation: String,
}

impl Texts {
    /// Browsers send the line breaks of a text field as CRLF.
    fn form(self) -> SkillForm {
        let documentation = self.documentation.replace("\r\n", "\n");
        SkillForm { name: self.name, summary: self.summary, documentation, refused: None }
    }
}

/// The page of the skill, which says what has changed.
fn place_after(skill: &Skill, change: Option<i64>) -> Response {
    let done = change.map(|change| format!("?done={change}")).unwrap_or_default();
    Redirect::to(&format!("/skills/{}{done}", skill.name)).into_response()
}

async fn add(State(st): State<AppState>, ctx: Ctx, Fields(texts): Fields<Texts>) -> Result<Response, OcError> {
    let form = texts.form();
    let added = st.service.add_skill(&ctx.user, &form.name, &form.summary, &form.documentation).await;
    match added.map_err(owners_only) {
        Ok((skill, change)) => Ok(place_after(&skill, change)),
        Err(error) => {
            let (status, sentence) = refusal(error)?;
            let form = Some(SkillForm { refused: Some(sentence), ..form });
            list(&st, &ctx, Asked::default(), Outcome { status, form, ..Outcome::default() }).await
        }
    }
}

async fn edit(
    State(st): State<AppState>,
    ctx: Ctx,
    name: Name,
    Fields(texts): Fields<Texts>,
) -> Result<Response, OcError> {
    let (name, form) = (named(name)?, texts.form());
    let edited = st.service.edit_skill(&ctx.user, &name, &form.summary, &form.documentation).await;
    match edited.map_err(owners_only) {
        Ok((skill, change)) => Ok(place_after(&skill, change)),
        Err(OcError::Conflict(sentence)) => {
            let outcome = Outcome::new(StatusCode::CONFLICT, sentence.into());
            one(&st, &ctx, &name, Asked::default(), outcome).await
        }
        Err(error) => {
            let (status, sentence) = refusal(error)?;
            let form = Some(SkillForm { refused: Some(sentence), ..form });
            one(&st, &ctx, &name, Asked::default(), Outcome { status, form, ..Outcome::default() }).await
        }
    }
}

async fn delete(State(st): State<AppState>, ctx: Ctx, name: Name) -> Result<Response, OcError> {
    change(&st, &ctx, &named(name)?, SkillAction::Delete).await
}

async fn restore(State(st): State<AppState>, ctx: Ctx, name: Name) -> Result<Response, OcError> {
    change(&st, &ctx, &named(name)?, SkillAction::Restore).await
}

async fn change(st: &AppState, ctx: &Ctx, name: &str, action: SkillAction) -> Result<Response, OcError> {
    match st.service.skill_action(&ctx.user, name, action).await.map_err(owners_only) {
        Ok(change) => Ok(Redirect::to(&format!("/skills?done={change}")).into_response()),
        Err(error) => {
            let (status, sentence) = refusal(error)?;
            refused(st, ctx, status, sentence.into()).await
        }
    }
}

#[derive(Default, Deserialize)]
struct From {
    /// `list` for the page of all skills.
    #[serde(default)]
    back: String,
}

async fn act(
    State(st): State<AppState>,
    ctx: Ctx,
    asked: Result<Path<(String, u32, String)>, PathRejection>,
    Fields(from): Fields<From>,
) -> Result<Response, OcError> {
    let Path((name, number, action)) = asked.map_err(|_| OcError::NotFound)?;
    let action = match action.as_str() {
        "use" => VersionAction::Use,
        "approve" => VersionAction::Approve,
        "reject" => VersionAction::Reject,
        _ => return Err(OcError::NotFound),
    };
    let is_listed = from.back == "list";
    match st.service.version_action(&ctx.user, &name, number, action).await.map_err(owners_only) {
        Ok(change) if is_listed => Ok(Redirect::to(&format!("/skills?done={change}")).into_response()),
        Ok(change) => {
            let skill = st.service.skill(&ctx.user, &name).await?;
            Ok(place_after(&skill, Some(change)))
        }
        Err(error) => {
            let (status, sentence) = refusal(error)?;
            let outcome = Outcome::new(status, sentence.into());
            if is_listed {
                list(&st, &ctx, Asked::default(), outcome).await
            } else {
                one(&st, &ctx, &name, Asked::default(), outcome).await
            }
        }
    }
}
