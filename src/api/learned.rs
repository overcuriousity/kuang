//! Memories, skills and their changes, and the search. All of it is for the owner only.

use axum::Json;
use axum::extract::{Path, Query, State};
use oc_kit::OcError;
use oc_kit::identity::users::User;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::{IntoParams, ToSchema};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::types::ErrorBody;
use super::{Answer, ApiUser, Sends};
use crate::service::learned::{
    Logged, MemoryAction, MemoryDetail, MemoryQuery, SavedMemory, SkillAction, Touched, VersionAction, WaitingVersion,
};
use crate::state::AppState;
use crate::store::changes::{Area, Kind, Source, Undone, What};
use crate::store::memories::{Memory, MemoryState};
use crate::store::skills::{Skill, SkillState, SkillVersion, VersionState};
use crate::tools::memory::{FoundMessage, Speaker};

pub(super) fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(memories, add_memory))
        .routes(routes!(edit_memory, delete_memory))
        .routes(routes!(approve_memory))
        .routes(routes!(reject_memory))
        .routes(routes!(restore_memory))
        .routes(routes!(search))
        .routes(routes!(changes))
        .routes(routes!(undo))
        .routes(routes!(skills, add_skill))
        .routes(routes!(skill, edit_skill, delete_skill))
        .routes(routes!(restore_skill))
        .routes(routes!(use_version))
        .routes(routes!(approve_version))
        .routes(routes!(reject_version))
}

#[derive(Clone, Copy, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum StateOfMemories {
    Waiting,
    Active,
    Replaced,
    Rejected,
    Deleted,
    All,
}

impl From<StateOfMemories> for Option<MemoryState> {
    fn from(state: StateOfMemories) -> Self {
        match state {
            StateOfMemories::Waiting => Some(MemoryState::Waiting),
            StateOfMemories::Active => Some(MemoryState::Active),
            StateOfMemories::Replaced => Some(MemoryState::Replaced),
            StateOfMemories::Rejected => Some(MemoryState::Rejected),
            StateOfMemories::Deleted => Some(MemoryState::Deleted),
            StateOfMemories::All => None,
        }
    }
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct MemoriesQuery {
    /// Without one, you get the active ones.
    state: Option<StateOfMemories>,
    source: Option<Source>,
    /// The id of the oldest memory you have.
    before: Option<i64>,
}

#[derive(Serialize, ToSchema)]
struct MemoryView {
    id: i64,
    content: String,
    state: MemoryState,
    source: Source,
    /// You have said or written it, so nothing but you changes it.
    stated: bool,
    /// It was written with content from elsewhere than you in view.
    outside: bool,
    /// Why it waits for you, such as `because Kuang had text from a web page, a file or a command before it when it
    /// wrote this`.
    why: Option<String>,
    /// Your own words for it.
    quote: Option<String>,
    /// The run that has saved it. Of one that was found later in a conversation, the run in which you said it.
    run: Option<i64>,
    replaced_by: Option<i64>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
}

impl From<SavedMemory> for SavedView {
    fn from(SavedMemory { memory, is_known, instead_of, change }: SavedMemory) -> Self {
        Self { memory: memory.into(), known: is_known, instead_of, change }
    }
}

impl From<Memory> for MemoryView {
    fn from(memory: Memory) -> Self {
        Self {
            why: memory.why_it_waits().map(str::to_owned),
            id: memory.id,
            content: memory.content,
            state: memory.state,
            source: memory.source,
            stated: memory.stated,
            outside: memory.outside,
            quote: memory.quote,
            run: memory.run_id,
            replaced_by: memory.replaced_by,
            created_at: memory.created_at,
        }
    }
}

#[derive(Serialize, ToSchema)]
struct MemoriesView {
    /// Memory is off in the configuration: nothing is added, and Kuang is given none of these.
    off: bool,
    /// Those that wait for your approval, at most 20. Only without parameters.
    waiting: Vec<MemoryView>,
    /// There are more that wait.
    more_waiting: bool,
    memories: Vec<MemoryView>,
    /// There are older ones, which `before` gives.
    older: bool,
}

fn views(memories: Vec<MemoryDetail>) -> Vec<MemoryView> {
    memories.into_iter().map(|detail| detail.memory.into()).collect()
}

/// At most 20 memories, the newest first. Without parameters, those that wait for you too.
#[utoipa::path(get, path = "/memories", params(MemoriesQuery),
    responses((status = 200, body = MemoriesView), (status = 403, body = ErrorBody)))]
async fn memories(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Query(MemoriesQuery { state, source, before }): Query<MemoriesQuery>,
) -> Answer<MemoriesView> {
    let (waiting, more_waiting) = if state.is_none() && source.is_none() && before.is_none() {
        let query = MemoryQuery { state: Some(MemoryState::Waiting), ..MemoryQuery::default() };
        st.service.memories(&user, &query).await?
    } else {
        (Vec::new(), false)
    };
    let state = state.unwrap_or(StateOfMemories::Active).into();
    let (memories, older) =
        st.service.memories(&user, &MemoryQuery { text: String::new(), state, source, before }).await?;
    let off = !st.settings.memory.enabled;
    Ok(Json(MemoriesView { off, waiting: views(waiting), more_waiting, memories: views(memories), older }))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct MemoryText {
    /// One fact, as a sentence.
    content: String,
}

#[derive(Serialize, ToSchema)]
struct SavedView {
    memory: MemoryView,
    /// It was there before, with this text.
    known: bool,
    /// The memory that was edited, which this one has taken the place of.
    instead_of: Option<i64>,
    /// Nothing when nothing has changed.
    change: Option<i64>,
}

/// Add a memory in your own words. It is active at once.
#[utoipa::path(post, path = "/memories", request_body = MemoryText,
    responses((status = 200, body = SavedView), (status = 403, body = ErrorBody), (status = 409, body = ErrorBody),
        (status = 422, body = ErrorBody)))]
async fn add_memory(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Sends(text): Sends<MemoryText>,
) -> Answer<SavedView> {
    let saved = st.service.add_memory(&user, &text.content).await?;
    Ok(Json(saved.into()))
}

/// Put another text in the place of a memory that is active or waits. The answer has the new one, because the text of
/// a memory never changes.
#[utoipa::path(patch, path = "/memories/{id}", params(("id" = i64, Path)), request_body = MemoryText,
    responses((status = 200, body = SavedView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, body = ErrorBody), (status = 422, body = ErrorBody)))]
async fn edit_memory(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Sends(text): Sends<MemoryText>,
) -> Answer<SavedView> {
    let saved = st.service.edit_memory(&user, id, &text.content).await?;
    Ok(Json(saved.into()))
}

async fn act_on_memory(st: &AppState, user: &User, id: i64, action: MemoryAction) -> Answer<ChangeView> {
    made(st, user, st.service.memory_action(user, id, action).await?).await
}

/// Approve a memory that waits. Its number stands for the text that you have read: another text has another number.
#[utoipa::path(post, path = "/memories/{id}/approve", params(("id" = i64, Path)),
    responses((status = 200, body = ChangeView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "It does not wait any more.", body = ErrorBody),
        (status = 422, description = "Another one says the same.", body = ErrorBody)))]
async fn approve_memory(ApiUser(user): ApiUser, State(st): State<AppState>, Path(id): Path<i64>) -> Answer<ChangeView> {
    act_on_memory(&st, &user, id, MemoryAction::Approve).await
}

/// Reject a memory that waits.
#[utoipa::path(post, path = "/memories/{id}/reject", params(("id" = i64, Path)),
    responses((status = 200, body = ChangeView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "It does not wait any more.", body = ErrorBody)))]
async fn reject_memory(ApiUser(user): ApiUser, State(st): State<AppState>, Path(id): Path<i64>) -> Answer<ChangeView> {
    act_on_memory(&st, &user, id, MemoryAction::Reject).await
}

/// Delete an active memory. It can be brought back.
#[utoipa::path(delete, path = "/memories/{id}", params(("id" = i64, Path)),
    responses((status = 200, body = ChangeView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "It is not active.", body = ErrorBody)))]
async fn delete_memory(ApiUser(user): ApiUser, State(st): State<AppState>, Path(id): Path<i64>) -> Answer<ChangeView> {
    act_on_memory(&st, &user, id, MemoryAction::Delete).await
}

/// Bring a deleted or a rejected memory back.
#[utoipa::path(post, path = "/memories/{id}/restore", params(("id" = i64, Path)),
    responses((status = 200, body = ChangeView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "It is neither deleted nor rejected.", body = ErrorBody),
        (status = 422, description = "Another one says the same.", body = ErrorBody)))]
async fn restore_memory(ApiUser(user): ApiUser, State(st): State<AppState>, Path(id): Path<i64>) -> Answer<ChangeView> {
    act_on_memory(&st, &user, id, MemoryAction::Restore).await
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct SearchQuery {
    q: String,
}

#[derive(Serialize, ToSchema)]
struct SearchView {
    memories: Vec<MemoryView>,
    messages: Vec<FoundView>,
    /// How many of your messages cannot be found yet.
    not_indexed: u32,
    /// The time zone of the server.
    timezone: String,
}

#[derive(Serialize, ToSchema)]
struct FoundView {
    message: i64,
    thread: i64,
    thread_name: String,
    run: i64,
    speaker: Speaker,
    /// The part of the message that fits best.
    passage: String,
    /// It may hold what came from elsewhere than you.
    outside: bool,
    /// A check has found something wrong with this answer.
    doubted: bool,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
}

impl From<FoundMessage> for FoundView {
    fn from(FoundMessage { message, thread_name, speaker, passage, doubted }: FoundMessage) -> Self {
        Self {
            message: message.id,
            thread: message.thread_id,
            thread_name,
            run: message.run_id,
            speaker,
            passage,
            outside: message.outside,
            doubted,
            created_at: message.created_at,
        }
    }
}

/// Search the active memories and your earlier messages, by words and by meaning. The best come first, at most 50
/// memories and 20 messages.
#[utoipa::path(get, path = "/search", params(SearchQuery),
    responses((status = 200, body = SearchView), (status = 403, body = ErrorBody), (status = 422, body = ErrorBody)))]
async fn search(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Query(SearchQuery { q }): Query<SearchQuery>,
) -> Answer<SearchView> {
    if q.trim().is_empty() {
        return Err(OcError::Unprocessable("Say what to look for.".into()).into());
    }
    let query = MemoryQuery { text: q, state: Some(MemoryState::Active), ..MemoryQuery::default() };
    let (memories, _) = st.service.memories(&user, &query).await?;
    let (messages, not_indexed) = st.service.find_messages(&user, &query.text).await?;
    Ok(Json(SearchView {
        memories: views(memories),
        messages: messages.into_iter().map(FoundView::from).collect(),
        not_indexed,
        timezone: st.service.timezone().to_owned(),
    }))
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct ChangesQuery {
    /// Without one, you get the changes of both.
    area: Option<Area>,
    /// The id of the oldest change you have.
    before: Option<i64>,
}

#[derive(Serialize, ToSchema)]
struct ChangesView {
    changes: Vec<ChangeView>,
    /// There are older ones, which `before` gives.
    older: bool,
    /// The time zone of the server.
    timezone: String,
}

#[derive(Serialize, ToSchema)]
struct ChangeView {
    id: i64,
    what: What,
    by: Source,
    /// The run that has led to it.
    run: Option<i64>,
    /// The change that this one has undone.
    undoes: Option<i64>,
    undone_by: Option<i64>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    items: Vec<ItemView>,
    /// A memory that this has taken out of use had taken the place of others by a merge. They are not back, unless you
    /// undo this change and then the merge.
    merge: Option<MergeView>,
}

/// What a change was about, as that is now.
#[derive(Serialize, ToSchema)]
struct ItemView {
    kind: Kind,
    /// The number of a memory.
    memory: Option<i64>,
    /// The name of a skill.
    skill: Option<String>,
    /// The number of a version of that skill.
    version: Option<u32>,
    /// A memory, or the summary of a version.
    text: Option<String>,
}

#[derive(Serialize, ToSchema)]
struct MergeView {
    /// The merge.
    change: i64,
    /// The memory that had taken the place of the others.
    memory: i64,
    /// The memories that are not in use because of it.
    instead_of: Vec<i64>,
}

impl From<Touched> for ItemView {
    fn from(item: Touched) -> Self {
        let nothing = Self { kind: Kind::Memory, memory: None, skill: None, version: None, text: None };
        match item {
            Touched::Memory(memory) => Self { memory: Some(memory.id), text: Some(memory.content), ..nothing },
            Touched::Skill(skill) => Self { kind: Kind::Skill, skill: Some(skill.name), ..nothing },
            Touched::Version(name, version) => Self {
                kind: Kind::Version,
                skill: Some(name),
                version: Some(version.version),
                text: Some(version.summary),
                ..nothing
            },
        }
    }
}

impl From<Logged> for ChangeView {
    fn from(Logged { change, items, merge, .. }: Logged) -> Self {
        Self {
            id: change.id,
            what: change.what,
            by: change.by,
            run: change.run_id,
            undoes: change.undoes,
            undone_by: change.undone_by,
            created_at: change.created_at,
            items: items.into_iter().map(ItemView::from).collect(),
            merge: merge.map(|merge| MergeView {
                change: merge.change,
                memory: merge.memory,
                instead_of: merge.instead_of,
            }),
        }
    }
}

async fn made(st: &AppState, user: &User, change: i64) -> Answer<ChangeView> {
    Ok(Json(st.service.change(user, change).await?.into()))
}

/// At most 20 changes of memories and skills, the newest first.
#[utoipa::path(get, path = "/changes", params(ChangesQuery),
    responses((status = 200, body = ChangesView), (status = 403, body = ErrorBody)))]
async fn changes(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Query(ChangesQuery { area, before }): Query<ChangesQuery>,
) -> Answer<ChangesView> {
    let (changes, older) = st.service.changes(&user, area, before).await?;
    let changes = changes.into_iter().map(ChangeView::from).collect();
    Ok(Json(ChangesView { changes, older, timezone: st.service.timezone().to_owned() }))
}

/// Undo a change. The answer is the change that has done so, which can be undone in turn.
#[utoipa::path(post, path = "/changes/{id}/undo", params(("id" = i64, Path)),
    responses((status = 200, body = ChangeView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "It is undone already, or a later change has to be undone first, which the \
            sentence names.", body = ErrorBody),
        (status = 422, description = "What would come back does not fit what is there now.", body = ErrorBody)))]
async fn undo(ApiUser(user): ApiUser, State(st): State<AppState>, Path(id): Path<i64>) -> Answer<ChangeView> {
    let sentence = match st.service.undo(&user, id).await? {
        Undone::Done(by) => return made(&st, &user, by).await,
        Undone::Later(later) => {
            format!("Change {id} cannot be undone yet, because of the later change {later}. Undo that one first.")
        }
        Undone::NotUndoable => format!("Change {id} is undone already."),
    };
    Err(OcError::Conflict(sentence).into())
}

#[derive(Serialize, ToSchema)]
struct SkillView {
    name: String,
    state: SkillState,
    /// The number of the version in use. Of a deleted skill, the one that was. Nothing while none is approved.
    version: Option<u32>,
    /// Of that version, like what follows.
    summary: Option<String>,
    source: Option<Source>,
    /// It was written with content from elsewhere than you in view.
    outside: bool,
    /// How many runs that have read it reached what they were for.
    met: u32,
    not_met: u32,
    /// How many versions wait for your approval.
    waiting: u32,
}

impl From<&Skill> for SkillView {
    fn from(skill: &Skill) -> Self {
        let current = skill.current.as_ref();
        Self {
            name: skill.name.clone(),
            state: skill.state,
            version: current.map(|version| version.version),
            summary: current.map(|version| version.summary.clone()),
            source: current.map(|version| version.source),
            outside: current.is_some_and(|version| version.outside),
            met: skill.rate.met,
            not_met: skill.rate.not_met,
            waiting: if skill.is_active() { skill.waiting } else { 0 },
        }
    }
}

#[derive(Serialize, ToSchema)]
struct SkillDetail {
    #[serde(flatten)]
    skill: SkillView,
    /// The newest first.
    versions: Vec<VersionView>,
}

#[derive(Serialize, ToSchema)]
struct VersionView {
    version: u32,
    state: VersionState,
    summary: String,
    /// In Markdown.
    documentation: String,
    source: Source,
    /// It was written with content from elsewhere than you in view, or after a version that was.
    outside: bool,
    /// Why it waits for you, such as `because the version in use is yours`.
    why: Option<String>,
    /// The confirmed runs that a draft which waits was made of.
    made_of: Vec<i64>,
    /// The run that has saved it.
    run: Option<i64>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
}

impl VersionView {
    fn new(version: SkillVersion, waiting: Option<WaitingVersion>) -> Self {
        Self {
            version: version.version,
            state: version.state,
            summary: version.summary,
            documentation: version.documentation,
            source: version.source,
            outside: version.outside,
            why: waiting.as_ref().map(|waiting| waiting.why.in_words().to_owned()),
            made_of: waiting.map(|waiting| waiting.made_of).unwrap_or_default(),
            run: version.run_id,
            created_at: version.created_at,
        }
    }
}

/// All skills by name, the deleted ones too.
#[utoipa::path(get, path = "/skills",
    responses((status = 200, body = Vec<SkillView>), (status = 403, body = ErrorBody)))]
async fn skills(ApiUser(user): ApiUser, State(st): State<AppState>) -> Answer<Vec<SkillView>> {
    Ok(Json(st.service.skills(&user).await?.iter().map(SkillView::from).collect()))
}

async fn detail(st: &AppState, user: &User, skill: &Skill) -> Answer<SkillDetail> {
    let mut waiting = st.service.waiting_versions(user, skill).await?;
    let versions = st.service.versions(user, skill).await?.into_iter().map(|version| {
        let at = waiting.iter().position(|waiting| waiting.of.version.id == version.id);
        VersionView::new(version, at.map(|at| waiting.swap_remove(at)))
    });
    Ok(Json(SkillDetail { skill: skill.into(), versions: versions.collect() }))
}

/// A skill with all of its versions.
#[utoipa::path(get, path = "/skills/{name}", params(("name" = String, Path)),
    responses((status = 200, body = SkillDetail), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn skill(ApiUser(user): ApiUser, State(st): State<AppState>, Path(name): Path<String>) -> Answer<SkillDetail> {
    let skill = st.service.skill(&user, &name).await?;
    detail(&st, &user, &skill).await
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct NewSkill {
    /// At most 64 letters without accents, digits, - and _.
    name: String,
    /// What it is for. Without one, the first line of the documentation stands in for it.
    #[serde(default)]
    summary: String,
    /// How it is done, in Markdown.
    documentation: String,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct NewText {
    /// What it is for. Without one, the first line of the documentation stands in for it.
    #[serde(default)]
    summary: String,
    /// How it is done, in Markdown.
    documentation: String,
}

/// Add a skill, which is in use at once.
#[utoipa::path(post, path = "/skills", request_body = NewSkill,
    responses((status = 200, body = SkillDetail), (status = 403, body = ErrorBody), (status = 409, body = ErrorBody),
        (status = 422, body = ErrorBody)))]
async fn add_skill(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Sends(new): Sends<NewSkill>,
) -> Answer<SkillDetail> {
    let (skill, _) = st.service.add_skill(&user, &new.name, &new.summary, &new.documentation).await?;
    detail(&st, &user, &skill).await
}

/// Add a version to an active skill, which is in use at once.
#[utoipa::path(patch, path = "/skills/{name}", params(("name" = String, Path)), request_body = NewText,
    responses((status = 200, body = SkillDetail), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, body = ErrorBody), (status = 422, body = ErrorBody)))]
async fn edit_skill(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(name): Path<String>,
    Sends(new): Sends<NewText>,
) -> Answer<SkillDetail> {
    let (skill, _) = st.service.edit_skill(&user, &name, &new.summary, &new.documentation).await?;
    detail(&st, &user, &skill).await
}

/// Delete a skill. It can be brought back with its versions.
#[utoipa::path(delete, path = "/skills/{name}", params(("name" = String, Path)),
    responses((status = 200, body = ChangeView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "It is deleted already.", body = ErrorBody)))]
async fn delete_skill(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(name): Path<String>,
) -> Answer<ChangeView> {
    made(&st, &user, st.service.skill_action(&user, &name, SkillAction::Delete).await?).await
}

/// Bring a deleted skill back.
#[utoipa::path(post, path = "/skills/{name}/restore", params(("name" = String, Path)),
    responses((status = 200, body = ChangeView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "It is not deleted.", body = ErrorBody)))]
async fn restore_skill(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(name): Path<String>,
) -> Answer<ChangeView> {
    made(&st, &user, st.service.skill_action(&user, &name, SkillAction::Restore).await?).await
}

async fn act_on_version(
    st: &AppState,
    user: &User,
    (name, version): (String, u32),
    action: VersionAction,
) -> Answer<ChangeView> {
    made(st, user, st.service.version_action(user, &name, version, action).await?).await
}

/// Put an approved version in use.
#[utoipa::path(post, path = "/skills/{name}/versions/{version}/use",
    params(("name" = String, Path), ("version" = u32, Path)),
    responses((status = 200, body = ChangeView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "It is in use already, or not approved.", body = ErrorBody)))]
async fn use_version(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(of): Path<(String, u32)>,
) -> Answer<ChangeView> {
    act_on_version(&st, &user, of, VersionAction::Use).await
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct ApproveQuery {
    /// The number of the version in use that you have compared it with, or 0 for none. If another one is in use by now,
    /// nothing is approved.
    in_use: Option<u32>,
}

/// Approve a version that waits, which puts it in use. Its number stands for the text that you have read: another text
/// has another number.
#[utoipa::path(post, path = "/skills/{name}/versions/{version}/approve",
    params(("name" = String, Path), ("version" = u32, Path), ApproveQuery),
    responses((status = 200, body = ChangeView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "It does not wait any more, or another version is in use by now.", body = ErrorBody)))]
async fn approve_version(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(of): Path<(String, u32)>,
    Query(ApproveQuery { in_use }): Query<ApproveQuery>,
) -> Answer<ChangeView> {
    act_on_version(&st, &user, of, VersionAction::Approve { in_use }).await
}

/// Reject a version that waits.
#[utoipa::path(post, path = "/skills/{name}/versions/{version}/reject",
    params(("name" = String, Path), ("version" = u32, Path)),
    responses((status = 200, body = ChangeView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "It does not wait any more.", body = ErrorBody)))]
async fn reject_version(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(of): Path<(String, u32)>,
) -> Answer<ChangeView> {
    act_on_version(&st, &user, of, VersionAction::Reject).await
}
