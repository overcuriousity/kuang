//! What the pages of memories, skills and tasks share: the log of changes with its ways back, and words for where something
//! came from.

use askama::Template;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::post;
use oc_kit::OcError;
use oc_kit::trash::UNDO_MS;
use oc_kit::ui::{Html, HxAttrs, Icon, Select};

use super::turn::visible;
use super::{Ctx, Id, checks, loops, memories, owners_only, skills, tasks};
use crate::engine::prompt::shown;
use crate::service::learned::{Logged, MergeBehind, Touched};
use crate::state::AppState;
use crate::store::changes::{Area, Change, Kind, Source, Undone, What};
use crate::store::memories::Memory;
use crate::tools::path::one_line;

pub fn routes() -> Router<AppState> {
    Router::new().route("/changes/{id}/undo", post(undo)).route("/changes/{id}/merge", post(undo_with_merge))
}

/// Why something was not done, above the page.
#[derive(Clone, Template)]
#[template(
    source = "<p class=\"oc-notice oc-notice--danger\" role=\"alert\">{{ Icon::Danger }}<span class=\"oc-notice__text\">\
              {{ before }}{% if let Some((id, place)) = link %}<a href=\"{{ place }}\">change {{ id }}</a>{% endif %}\
              {{ after }}</span></p>\n",
    ext = "html"
)]
pub(super) struct Refused {
    before: String,
    /// A later change, and where it stands.
    link: Option<(i64, String)>,
    after: &'static str,
}

impl From<String> for Refused {
    fn from(sentence: String) -> Self {
        Self { before: sentence, link: None, after: "" }
    }
}

/// The status and the sentence of an error that belongs into the page.
pub(super) fn refusal(error: OcError) -> Result<(StatusCode, String), OcError> {
    match error {
        OcError::Unprocessable(sentence) => Ok((StatusCode::UNPROCESSABLE_ENTITY, sentence)),
        OcError::Conflict(sentence) => Ok((StatusCode::CONFLICT, sentence)),
        error => Err(error),
    }
}

/// The last changes of an area, or those from one on.
#[derive(Template)]
#[template(path = "changes.html")]
struct Log {
    changes: Vec<ChangeView>,
    newest: Option<&'static str>,
    older: Option<String>,
}

struct ChangeView {
    id: i64,
    /// Such as `Deleted by you`.
    what: String,
    created: String,
    run: Option<i64>,
    undone_by: Option<i64>,
    /// The later change that has to be undone first, and where it stands.
    later: Option<(i64, String)>,
    is_gone: bool,
    items: Vec<ItemView>,
}

struct ItemView {
    /// Where it stands. Nothing for what was deleted for good.
    place: Option<String>,
    name: String,
    text: Html,
    /// What it said before, of a task that says something else now.
    before: Option<Html>,
    /// Of one that may have text from outside in it: where it was written, and the run in which, unless the change names
    /// that one already.
    outside: Option<(&'static str, Option<i64>)>,
}

fn address(area: Area) -> &'static str {
    match area {
        Area::Memories => "/memories",
        Area::Skills => "/skills",
        Area::Tasks => "/tasks",
        Area::Checks => "/checks",
        Area::Dreams => "/loops",
    }
}

/// Where a change stands, with those before it below.
pub(super) fn place_of(area: Area, change: i64) -> String {
    format!("{}?changes={change}#change-{change}", address(area))
}

/// `from` is the first change that is shown. Without it, that is the newest.
pub(super) async fn log(st: &AppState, ctx: &Ctx, area: Area, from: Option<i64>) -> Result<Html, OcError> {
    let before = from.and_then(|from| from.checked_add(1));
    let (changes, older) = st.service.changes(&ctx.user, Some(area), before).await.map_err(owners_only)?;
    let older = changes
        .last()
        .filter(|_| older)
        .map(|last| format!("{}?changes={}#changes", address(area), last.change.id - 1));
    let view = |logged: Logged| {
        let is_gone = logged.is_gone();
        let Logged { change, items, later, .. } = logged;
        ChangeView {
            id: change.id,
            what: match change.undoes {
                Some(undone) => format!("Change {undone} undone by {}", who(&change)),
                None if change.by == Source::Update && change.what == What::Approved => {
                    "Put in use by the update".to_owned()
                }
                None => format!("{} by {}", done_by(&change), who(&change)),
            },
            created: shown(change.created_at, &st.settings.timezone, "%Y-%m-%d %H:%M"),
            run: change.run_id,
            undone_by: change.undone_by,
            later: later.map(|later| (later, place_of(area, later))),
            is_gone,
            items: touched(items, change.run_id),
        }
    };
    let changes = changes.into_iter().map(view).collect();
    Ok(Html::render(&Log { changes, newest: from.map(|_| address(area)), older }))
}

fn touched(items: Vec<Touched>, by: Option<i64>) -> Vec<ItemView> {
    let has_version = items.iter().any(|item| matches!(item, Touched::Version(..)));
    let mark = |outside: bool, source: Source, run: Option<i64>| {
        outside.then(|| (origin(source), run.filter(|run| Some(*run) != by)))
    };
    let view = |item: Touched| match item {
        Touched::Task(task, before) => {
            let work = visible(&one_line(task.prompt.as_ref().unwrap_or(&task.content)));
            ItemView {
                place: Some(format!("/tasks#task-{}", task.id)),
                name: format!("Task {}", task.id),
                text: work,
                before: before.map(|before| visible(&one_line(&before))),
                outside: task.outside.then(|| ("Its text", task.prompt_run.or(task.content_run))),
            }
        }
        Touched::Source(strictness) => ItemView {
            place: Some("/memories".to_owned()),
            name: "How strict saving is".to_owned(),
            text: visible(&strictness.told()),
            before: None,
            outside: None,
        },
        Touched::Threshold(moved) => ItemView {
            place: Some("/checks".to_owned()),
            name: "What counts as yes".to_owned(),
            text: visible(&moved.told()),
            before: None,
            outside: None,
        },
        Touched::Recipe(id, phase, why) => ItemView {
            place: Some(format!("/loops#recipe-{id}")),
            name: format!("Recipe {id}, {}", phase.in_words()),
            text: visible(&one_line(&why)),
            before: None,
            outside: None,
        },
        Touched::Forecast(id, text) => ItemView {
            place: Some(format!("/loops#forecast-{id}")),
            name: format!("Prediction {id}"),
            text: visible(&one_line(&text)),
            before: None,
            outside: None,
        },
        Touched::Gone(kind, item) => ItemView {
            place: None,
            name: gone(kind, item),
            text: visible("Deleted for good"),
            before: None,
            outside: None,
        },
        Touched::Memory(memory) => ItemView {
            place: Some(memories::place_of(memory.id)),
            name: format!("Memory {}", memory.id),
            text: visible(&one_line(&memory.content)),
            before: None,
            outside: mark(memory.outside, memory.source, memory.run_id),
        },
        Touched::Skill(skill) => ItemView {
            place: Some(format!("/skills/{}", skill.name)),
            name: format!("Skill {}", skill.name),
            text: Html::default(),
            before: None,
            // The version beside it says so itself.
            outside: skill
                .current
                .filter(|_| !has_version)
                .and_then(|version| mark(version.outside, version.author(), version.run_id)),
        },
        Touched::Version(name, version) => ItemView {
            place: Some(format!("/skills/{name}#version-{}", version.id)),
            name: format!("Version {} of {name}", version.version),
            text: visible(&one_line(&version.summary)),
            before: None,
            outside: mark(version.outside, version.author(), version.run_id),
        },
    };
    items.into_iter().map(view).collect()
}

/// The numbers of skills and their versions stand nowhere else.
fn gone(kind: Kind, item: i64) -> String {
    match kind {
        Kind::Memory => format!("Memory {item}"),
        Kind::Task => format!("Task {item}"),
        Kind::Recipe | Kind::Forecast => "A dream".to_owned(),
        Kind::Skill | Kind::Version | Kind::Source | Kind::Threshold => "A skill".to_owned(),
    }
}

fn verb(what: What) -> &'static str {
    match what {
        What::Added => "Saved",
        What::Edited => "Changed",
        What::Merged => "Merged",
        What::Approved => "Approved",
        What::Rejected => "Rejected",
        What::Deleted => "Deleted",
        What::Restored => "Brought back",
        What::Chosen => "Put in use",
        What::Undone => "Undone",
    }
}

/// As [`verb`], with the words for what only a judge or a loop does.
fn done_by(change: &Change) -> &'static str {
    match (change.what, change.area()) {
        (What::Merged, _) if change.is_contradiction => "Contradiction resolved",
        (What::Rejected, Area::Tasks) => "Paused",
        (What::Approved, Area::Dreams) => "Expected from now on",
        (What::Rejected, Area::Dreams) => "No longer expected",
        (What::Added, Area::Dreams) if change.by == Source::Regulator => "Replaced",
        (What::Edited, Area::Tasks) => "Rewritten",
        (What::Rejected, Area::Skills) if change.by == Source::Regulator => "Suspended",
        (What::Added | What::Edited, Area::Skills) if change.by == Source::Regulator => "Rewritten",
        (What::Deleted, _) if change.by == Source::Regulator => "Retired",
        (what, _) => verb(what),
    }
}

fn who(change: &Change) -> &'static str {
    match change.by {
        Source::Owner => "you",
        Source::Chat => "Kuang in a chat",
        Source::Worker => "a worker",
        Source::Harvest | Source::Merge | Source::Draft | Source::Dream => "Kuang in the background",
        Source::Import => "an import",
        Source::Update => "the update",
        Source::Judge => "a judge",
        Source::Regulator if change.items.iter().any(|changed| changed.kind == Kind::Forecast) => {
            "Kuang, by its checks"
        }
        Source::Regulator if change.area() == Area::Dreams => "Kuang, by what became of its dreams",
        Source::Regulator => "Kuang, by how its runs went",
    }
}

/// Where something was written.
pub(super) fn origin(source: Source) -> &'static str {
    match source {
        Source::Owner => "Written by you",
        Source::Chat => "From a chat",
        Source::Worker => "From a worker",
        Source::Harvest => "Found in a conversation",
        Source::Merge => "Merged from others",
        Source::Draft => "Drafted from confirmed runs",
        Source::Dream => "Dreamt by Kuang, a guess",
        Source::Import => "Imported",
        Source::Update => "From the update",
        Source::Judge => "From a judge",
        Source::Regulator => "Rewritten by Kuang after failures",
    }
}

/// Says what was just done, with the way back.
#[derive(Template)]
#[template(
    source = "<div class=\"oc-notice oc-notice--success\" role=\"status\"\
              {% if merge.is_none() %} data-oc-autohide=\"{{ UNDO_MS }}\"{% endif %}>\
              {{ Icon::Success }}<span class=\"oc-notice__text\">{{ text }}\
              {% if let Some(merge) = merge %}{% if !ended %}.{% endif %} {{ merge.told }}.{% endif %}</span>\
              {% if can_undo %}<form method=\"post\" action=\"/changes/{{ id }}/undo\">\
              <button type=\"submit\" class=\"oc-btn\">Undo</button></form>{% endif %}\
              {% if let Some(merge) = merge %}<form method=\"post\" action=\"/changes/{{ id }}/merge\">\
              <button type=\"submit\" class=\"oc-btn\">{{ merge.way_back }}</button></form>{% endif %}</div>\n",
    ext = "html"
)]
struct Done {
    id: i64,
    text: Html,
    /// With the full stop of a memory that is quoted in it.
    ended: bool,
    can_undo: bool,
    /// Of the memory that this has put out of use.
    merge: Option<Before>,
}

/// Another change had put others out of use for a memory.
struct Before {
    told: String,
    /// Undoes both.
    way_back: &'static str,
}

impl From<MergeBehind> for Before {
    fn from(MergeBehind { memory, instead_of, is_contradiction, .. }: MergeBehind) -> Self {
        let others = others(&instead_of, is_contradiction);
        let way_back = if is_contradiction { "Bring both back" } else { "Undo the merge instead" };
        Self { told: format!("Memory {memory} had taken the place of {others}"), way_back }
    }
}

/// Nothing for a change that was undone since, or that never was.
pub(super) async fn done(st: &AppState, ctx: &Ctx, change: i64) -> Result<Html, OcError> {
    let logged = match st.service.change(&ctx.user, change).await.map_err(owners_only) {
        Err(OcError::NotFound) => return Ok(Html::default()),
        logged => logged?,
    };
    let is_gone = logged.is_gone();
    let Logged { change, items, later, merge } = logged;
    if change.undone_by.is_some() {
        return Ok(Html::default());
    }
    let text = match change.undoes {
        Some(undone) => format!("Change {undone} is undone"),
        None => told(&change, &items),
    };
    // Undoing that would only be the thing itself again, and the log offers it.
    let can_undo = change.undoes.is_none() && later.is_none() && !is_gone;
    let merge = merge.filter(|_| later.is_none()).map(Before::from);
    Ok(Html::render(&Done { id: change.id, ended: text.ends_with(".'"), text: visible(&text), can_undo, merge }))
}

/// `memory 3, which is not in use either`
fn others(memories: &[i64], is_contradiction: bool) -> String {
    match memories {
        [one] if is_contradiction => format!("memory {one}, which contradicts it and is not in use either"),
        [one] => format!("memory {one}, which is not in use either"),
        many => {
            let many: Vec<String> = many.iter().map(|id| format!("memory {id}")).collect();
            format!("{}, which are not in use either", many.join(" and "))
        }
    }
}

fn told(change: &Change, items: &[Touched]) -> String {
    let what = change.what;
    // An edit makes a new memory, unless another one said the text already.
    if what == What::Edited && change.items.iter().all(|changed| changed.before.is_some()) {
        let replaced = items.iter().find_map(|item| match item {
            Touched::Memory(Memory { id, replaced_by: Some(by), .. }) => Some((id, by)),
            _ => None,
        });
        if let Some((id, by)) = replaced {
            return format!("Memory {by} says that already, so it has taken the place of memory {id}");
        }
    }
    let versions = items.iter().find_map(|item| match item {
        Touched::Version(name, version) => Some((name, version.version)),
        _ => None,
    });
    let skill = items.iter().find_map(|item| match item {
        Touched::Skill(skill) => Some(skill),
        _ => None,
    });
    match (what, versions, skill) {
        (What::Edited, Some((name, number)), _) => format!("Changed {name}, now version {number}"),
        (What::Approved | What::Rejected, Some((name, number)), _) => {
            format!("{} version {number} of {name}", verb(what))
        }
        (What::Chosen, _, Some(skill)) => {
            let number = skill.current.as_ref().map(|version| version.version).unwrap_or_default();
            format!("Version {number} of {} is in use", skill.name)
        }
        (_, Some((name, _)), _) => format!("{} '{name}'", verb(what)),
        (_, _, Some(skill)) => format!("{} '{}'", verb(what), skill.name),
        // The last one is the newest, which has taken the place of the others.
        _ => match items.last() {
            Some(Touched::Memory(memory)) => format!("{} '{}'", verb(what), one_line(&memory.content)),
            _ => verb(what).to_owned(),
        },
    }
}

pub(super) fn select(name: &str, label: &str, options: Vec<(String, String)>, selected: &str) -> Select {
    Select { name: name.into(), label: label.into(), options, selected: selected.into(), attrs: HxAttrs::new() }
}

/// Of an address. Empty is nothing.
pub(super) fn number(text: &str) -> Result<Option<i64>, OcError> {
    if text.is_empty() {
        return Ok(None);
    }
    text.parse().map(Some).map_err(|_| OcError::NotFound)
}

async fn undo(State(st): State<AppState>, ctx: Ctx, Id(id): Id) -> Result<Response, OcError> {
    let undone = st.service.undo(&ctx.user, id).await;
    after_undo(&st, &ctx, id, undone.map_err(owners_only)).await
}

async fn undo_with_merge(State(st): State<AppState>, ctx: Ctx, Id(id): Id) -> Result<Response, OcError> {
    let undone = st.service.undo_with_merge(&ctx.user, id).await;
    after_undo(&st, &ctx, id, undone.map_err(owners_only)).await
}

async fn after_undo(
    st: &AppState,
    ctx: &Ctx,
    change: i64,
    undone: Result<Undone, OcError>,
) -> Result<Response, OcError> {
    let (status, refused) = match undone {
        Ok(Undone::Done(by)) => {
            let area = area_of(st, ctx, by).await?;
            return Ok(Redirect::to(&format!("{}?done={by}", address(area))).into_response());
        }
        Ok(Undone::Later(later)) => {
            let link = Some((later, place_of(area_of(st, ctx, later).await?, later)));
            let before = format!("Change {change} cannot be undone yet, because of the later ");
            (StatusCode::CONFLICT, Refused { before, link, after: ". Undo that one first." })
        }
        Ok(Undone::TaskChanged(task)) => {
            let sentence = format!("Change {change} cannot be undone, because task {task} was changed since.");
            (StatusCode::CONFLICT, sentence.into())
        }
        Ok(Undone::Gone) => {
            let sentence = format!("What change {change} was about was deleted for good, so it cannot be undone.");
            (StatusCode::CONFLICT, sentence.into())
        }
        Ok(Undone::NotUndoable) => (StatusCode::CONFLICT, format!("Change {change} is undone already.").into()),
        Err(error) => refusal(error).map(|(status, sentence)| (status, sentence.into()))?,
    };
    match area_of(st, ctx, change).await? {
        Area::Memories => memories::refused(st, ctx, status, refused).await,
        Area::Skills => skills::refused(st, ctx, status, refused).await,
        Area::Tasks => tasks::refused(st, ctx, status, refused).await,
        Area::Checks => checks::refused(st, ctx, status, refused).await,
        Area::Dreams => loops::refused(st, ctx, status, refused).await,
    }
}

async fn area_of(st: &AppState, ctx: &Ctx, change: i64) -> Result<Area, OcError> {
    Ok(st.service.change(&ctx.user, change).await.map_err(owners_only)?.change.area())
}
