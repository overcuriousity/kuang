//! The memories of the owner, and the search in them and in earlier messages.

use askama::Template;
use axum::Router;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use oc_kit::OcError;
use oc_kit::ui::{Html, Icon, Select};
use serde::Deserialize;
use url::form_urlencoded;

use super::learned::{Refused, done, log, number, origin, refusal, select};
use super::turn::visible;
use super::{Ctx, Fields, Id, owners_only, workbench};
use crate::engine::prompt::shown;
use crate::service::learned::{MemoryAction, MemoryDetail, MemoryQuery, SavedMemory};
use crate::state::AppState;
use crate::store::changes::Area;
use crate::store::harvests::Unread;
use crate::store::memories::{Memory, MemoryState, Source};
use crate::tools::memory::{FoundMessage, Speaker};
use crate::tools::path::readable_lines;

const STATES: [(&str, &str, Option<MemoryState>); 6] = [
    ("", "In use", Some(MemoryState::Active)),
    ("waiting", "Waiting", Some(MemoryState::Waiting)),
    ("replaced", "Replaced", Some(MemoryState::Replaced)),
    ("rejected", "Rejected", Some(MemoryState::Rejected)),
    ("deleted", "Deleted", Some(MemoryState::Deleted)),
    ("all", "All", None),
];
/// Those that something makes by now.
const SOURCES: [(&str, Source); 5] = [
    ("owner", Source::Owner),
    ("chat", Source::Chat),
    ("worker", Source::Worker),
    ("harvest", Source::Harvest),
    ("merge", Source::Merge),
];

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/memories", get(memories).post(add))
        .route("/memories/unread", post(read_again))
        .route("/memories/{id}/edit", post(edit))
        .route("/memories/{id}/{action}", post(act))
}

/// What the address of the page says. A form sends the fields that nobody has filled in as empty ones.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct Asked {
    q: String,
    state: String,
    source: String,
    before: String,
    /// The first change in the log.
    changes: String,
    /// The change that was just made.
    done: String,
    /// The memory that says already what was to be added.
    known: String,
}

impl Asked {
    fn query(&self) -> Result<MemoryQuery, OcError> {
        let state = STATES.iter().find(|(name, ..)| *name == self.state).ok_or(OcError::NotFound)?.2;
        let source = Some(&self.source).filter(|name| !name.is_empty());
        let named = |name: &String| SOURCES.iter().find(|(known, _)| known == name).ok_or(OcError::NotFound);
        let source = source.map(named).transpose()?.map(|(_, source)| *source);
        Ok(MemoryQuery { text: self.q.trim().to_owned(), state, source, before: number(&self.before)? })
    }

    /// Neither searched nor filtered nor a later page.
    fn is_plain(&self) -> bool {
        [&self.q, &self.state, &self.source, &self.before].iter().all(|field| field.trim().is_empty())
    }

    /// Of the memories that are asked for, those before this one.
    fn page_from(&self, before: &str) -> String {
        let fields = [("q", self.q.as_str()), ("state", &self.state), ("source", &self.source), ("before", before)];
        let set = fields.into_iter().filter(|(_, value)| !value.is_empty());
        let query = form_urlencoded::Serializer::new(String::new()).extend_pairs(set).finish();
        if query.is_empty() { "/memories".into() } else { format!("/memories?{query}") }
    }
}

/// Where a memory stands, whatever its state is.
pub(super) fn place_of(memory: i64) -> String {
    format!("/memories?state=all&before={}#memory-{memory}", memory.saturating_add(1))
}

pub(super) fn state_name(state: MemoryState) -> &'static str {
    STATES.iter().find(|(.., of)| *of == Some(state)).map_or("", |(_, name, _)| name)
}

#[derive(Template)]
#[template(path = "memories.html")]
struct MemoriesPage {
    is_off: bool,
    refused: Html,
    waiting: Option<Queue>,
    text: String,
    filters: [Select; 2],
    add: Option<AddForm>,
    title: &'static str,
    /// What a search has found, in a sentence.
    count: Option<String>,
    memories: Vec<View>,
    empty: Option<&'static str>,
    newest: Option<String>,
    older: Option<String>,
    messages: Vec<MessageView>,
    unread: Option<Unread>,
    log: Html,
}

/// What waits for the owner, before everything else.
struct Queue {
    count: u32,
    memories: Vec<View>,
    /// There are more than are shown.
    more: bool,
}

struct AddForm {
    is_open: bool,
    text: String,
    refused: Option<String>,
}

struct View {
    id: i64,
    text: Html,
    /// Why it waits.
    why: Option<String>,
    /// Unless that is clear from where it stands.
    state: Option<&'static str>,
    origin: &'static str,
    created: String,
    run: Option<i64>,
    outside: bool,
    stated: bool,
    quote: Option<Quote>,
    /// The address and the name of the conversation, in place of a quotation.
    found_in: Option<(String, String)>,
    /// The number of that one, and where it stands.
    replaced_by: Option<(i64, String)>,
    /// The number, where it stands, the text and the owner's words of each.
    instead_of: Vec<(i64, String, Html, Option<Html>)>,
    merge: Option<i64>,
    is_active: bool,
    is_gone: bool,
    edit: Option<EditForm>,
}

enum Quote {
    /// The memory itself is one.
    Same,
    Words(Html),
}

struct EditForm {
    text: String,
    refused: Option<String>,
}

struct MessageView {
    id: i64,
    speaker: &'static str,
    created: String,
    thread: String,
    place: String,
    outside: bool,
    doubted: bool,
    passage: Html,
}

impl View {
    /// `is_off`: memory is, so it can only be looked at and taken away.
    fn new(detail: MemoryDetail, timezone: &str, is_off: bool) -> Self {
        let MemoryDetail { memory, found_in, instead_of, merge } = detail;
        let why = memory.why_it_waits().map(|why| format!("Waits for you, {why}."));
        let Memory { id, content, state, source, stated, outside, replaced_by, run_id, quote, created_at } = memory;
        let waits = state == MemoryState::Waiting;
        let is_active = state == MemoryState::Active;
        Self {
            id,
            text: visible(&content),
            why: waits.then(|| why.unwrap_or_else(|| "Waits for you.".to_owned())),
            state: (!waits && !is_active).then(|| state_name(state)),
            origin: origin(source),
            created: shown(created_at, timezone, "%Y-%m-%d %H:%M"),
            run: run_id,
            outside,
            stated: stated && source != Source::Owner,
            quote: quote.map(|quote| if quote == content { Quote::Same } else { Quote::Words(visible(&quote)) }),
            found_in: found_in.map(|found| (place_in(found.thread, found.run), found.thread_name)),
            replaced_by: replaced_by.map(|by| (by, place_of(by))),
            instead_of: instead_of
                .into_iter()
                .map(|gone| (gone.id, place_of(gone.id), visible(&gone.content), gone.quote.as_deref().map(visible)))
                .collect(),
            merge: merge.filter(|_| is_active),
            is_active,
            is_gone: matches!(state, MemoryState::Rejected | MemoryState::Deleted),
            // Without what is hidden, or saving would keep it unseen.
            edit: ((waits || is_active) && !is_off)
                .then_some(EditForm { text: readable_lines(&content), refused: None }),
        }
    }

    fn waits(&self) -> bool {
        self.why.is_some()
    }
}

/// Where a run stands in its conversation.
fn place_in(thread: i64, run: i64) -> String {
    format!("/threads/{thread}?before={}#run-{run}", run + 1)
}

impl MessageView {
    fn new(found: FoundMessage, timezone: &str) -> Self {
        let FoundMessage { message, thread_name, speaker, passage, doubted } = found;
        Self {
            id: message.id,
            speaker: match speaker {
                Speaker::User => "You",
                Speaker::Attachment => "Attachment",
                Speaker::Kuang => "Kuang",
            },
            created: shown(message.created_at, timezone, "%Y-%m-%d %H:%M"),
            thread: thread_name,
            place: place_in(message.thread_id, message.run_id),
            outside: message.outside,
            doubted,
            passage: visible(&passage),
        }
    }
}

/// What the page says about something that was not done.
#[derive(Default)]
struct Outcome {
    status: StatusCode,
    refused: Html,
    /// The text that could not be added, and why.
    add: Option<(String, String)>,
    /// The memory that could not be changed, the text for it, and why.
    edit: Option<(i64, String, String)>,
}

async fn memories(
    State(st): State<AppState>,
    ctx: Ctx,
    asked: Result<Query<Asked>, QueryRejection>,
) -> Result<Response, OcError> {
    let Query(asked) = asked.map_err(|_| OcError::NotFound)?;
    page(&st, &ctx, asked, Outcome::default()).await
}

/// The page with the reason why something was not undone.
pub(super) async fn refused(
    st: &AppState,
    ctx: &Ctx,
    status: StatusCode,
    refused: Refused,
) -> Result<Response, OcError> {
    page(st, ctx, Asked::default(), Outcome { status, refused: Html::render(&refused), ..Outcome::default() }).await
}

async fn page(st: &AppState, ctx: &Ctx, asked: Asked, outcome: Outcome) -> Result<Response, OcError> {
    let (service, user, timezone) = (&st.service, &ctx.user, &st.settings.timezone);
    let is_off = !st.settings.memory.enabled;
    let counts = service.waiting(user).await.map_err(owners_only)?;
    let query = asked.query()?;
    let mut edit = outcome.edit;
    let mut view = |detail: MemoryDetail| {
        let typed = edit.take_if(|(id, ..)| *id == detail.memory.id);
        let mut view = View::new(detail, timezone, is_off);
        if let Some((_, text, sentence)) = typed {
            view.edit = Some(EditForm { text, refused: Some(sentence) });
        }
        view
    };

    let waiting = if asked.is_plain() && counts.memories > 0 {
        let query = MemoryQuery { state: Some(MemoryState::Waiting), ..MemoryQuery::default() };
        let (memories, more) = service.memories(user, &query).await?;
        Some(Queue { count: counts.memories, memories: memories.into_iter().map(&mut view).collect(), more })
    } else {
        None
    };
    let (found, older) = service.memories(user, &query).await?;
    let last = found.last().map(|detail| detail.memory.id.to_string());
    // Messages have neither a state nor a source.
    let is_search = !query.text.is_empty();
    let (messages, missing) = if is_search && query.state == Some(MemoryState::Active) && query.source.is_none() {
        service.find_messages(user, &query.text).await?
    } else {
        (Vec::new(), 0)
    };
    let is_first = asked.is_plain() && !counts.has_memories;
    let empty = match () {
        () if !found.is_empty() || is_search => None,
        () if is_first && is_off => Some("No memories."),
        () if is_first => Some("No memories yet. Add one above, or tell Kuang in the chat what to remember."),
        () if asked.is_plain() => Some("None in use yet."),
        () => Some("No such memories. Choose another state or source."),
    };
    let sources = SOURCES.iter().map(|(name, source)| ((*name).to_owned(), origin(*source).to_owned()));
    let sources = std::iter::once((String::new(), "All".to_owned())).chain(sources);
    let states = STATES.iter().map(|(name, text, _)| ((*name).to_owned(), (*text).to_owned()));
    let (text, sentence) = outcome.add.map_or_else(Default::default, |(text, why)| (text, Some(why)));
    let body = Html::render(&MemoriesPage {
        is_off,
        refused: outcome.refused,
        waiting,
        text: asked.q.clone(),
        filters: [
            select("state", "State", states.collect(), &asked.state),
            select("source", "From", sources.collect(), &asked.source),
        ],
        add: (!is_off).then(|| AddForm { is_open: is_first || sentence.is_some(), text, refused: sentence }),
        title: STATES.iter().find(|(name, ..)| *name == asked.state).map_or("", |(_, title, _)| title),
        count: is_search.then(|| counted(found.len(), messages.len(), missing)),
        empty,
        newest: query.before.map(|_| asked.page_from("")),
        older: last.filter(|_| older).map(|last| asked.page_from(&last)),
        memories: found.into_iter().map(&mut view).collect(),
        messages: messages.into_iter().map(|found| MessageView::new(found, timezone)).collect(),
        unread: service.unread(user).await?,
        log: log(st, ctx, Area::Memories, number(&asked.changes)?).await?,
    });
    let mut page = workbench(st, ctx, &[("/memories".into(), "Memories".into())], "Memories", body);
    page.shortcuts.push(("/", "Go to the search"));
    if let Some(change) = number(&asked.done)? {
        page.notices = done(st, ctx, change).await?;
    } else if let Some(known) = number(&asked.known)? {
        page.notices = match service.memory(user, known).await.map_err(OcError::from) {
            Ok(Memory { id, .. }) => Html::render(&Known { id, place: place_of(id) }),
            Err(OcError::NotFound) => Html::default(),
            Err(error) => return Err(error),
        };
    }
    Ok((outcome.status, page).into_response())
}

/// `1 memory and 3 earlier messages found.`
fn counted(memories: usize, messages: usize, missing: u32) -> String {
    let some = |count: usize, one: &str, many: &str| match count {
        0 => None,
        1 => Some(format!("1 {one}")),
        count => Some(format!("{count} {many}")),
    };
    let found = [some(memories, "memory", "memories"), some(messages, "earlier message", "earlier messages")];
    let found: Vec<String> = found.into_iter().flatten().collect();
    let found = match &found[..] {
        [] => "Nothing found. Try other words.".to_owned(),
        found => format!("{} found.", found.join(" and ")),
    };
    match missing {
        0 => found,
        1 => format!("{found} 1 message is not indexed yet, so it cannot be found."),
        count => format!("{found} {count} messages are not indexed yet, so they cannot be found."),
    }
}

#[derive(Template)]
#[template(
    source = "<div class=\"oc-notice oc-notice--info\" role=\"status\">{{ Icon::Info }}\
              <span class=\"oc-notice__text\"><a href=\"{{ place }}\">Memory {{ id }}</a> says that already.</span>\
              </div>\n",
    ext = "html"
)]
struct Known {
    id: i64,
    place: String,
}

#[derive(Deserialize)]
struct Text {
    content: String,
}

impl Text {
    /// Browsers send the line breaks of a text field as CRLF.
    fn plain(self) -> String {
        self.content.replace("\r\n", "\n")
    }
}

fn place_after(saved: &SavedMemory) -> String {
    match saved.change {
        _ if saved.is_known && saved.instead_of.is_none() => format!("/memories?known={}", saved.memory.id),
        Some(change) => format!("/memories?done={change}#memory-{}", saved.memory.id),
        None => "/memories".into(),
    }
}

async fn add(State(st): State<AppState>, ctx: Ctx, Fields(text): Fields<Text>) -> Result<Response, OcError> {
    let text = text.plain();
    match st.service.add_memory(&ctx.user, &text).await.map_err(owners_only) {
        Ok(saved) => Ok(Redirect::to(&place_after(&saved)).into_response()),
        Err(error) => {
            let (status, sentence) = refusal(error)?;
            let outcome = Outcome { status, add: Some((text, sentence)), ..Outcome::default() };
            page(&st, &ctx, Asked::default(), outcome).await
        }
    }
}

async fn edit(
    State(st): State<AppState>,
    ctx: Ctx,
    Id(id): Id,
    Fields(text): Fields<Text>,
) -> Result<Response, OcError> {
    let text = text.plain();
    match st.service.edit_memory(&ctx.user, id, &text).await.map_err(owners_only) {
        Ok(saved) => Ok(Redirect::to(&place_after(&saved)).into_response()),
        Err(error) => {
            let (status, sentence) = refusal(error)?;
            // There it stands in any case.
            let asked = Asked { state: "all".into(), before: id.saturating_add(1).to_string(), ..Asked::default() };
            page(&st, &ctx, asked, Outcome { status, edit: Some((id, text, sentence)), ..Outcome::default() }).await
        }
    }
}

async fn act(
    State(st): State<AppState>,
    ctx: Ctx,
    asked: Result<Path<(i64, String)>, PathRejection>,
) -> Result<Response, OcError> {
    let Path((id, action)) = asked.map_err(|_| OcError::NotFound)?;
    let action = match action.as_str() {
        "approve" => MemoryAction::Approve,
        "reject" => MemoryAction::Reject,
        "delete" => MemoryAction::Delete,
        "restore" => MemoryAction::Restore,
        _ => return Err(OcError::NotFound),
    };
    match st.service.memory_action(&ctx.user, id, action).await.map_err(owners_only) {
        Ok(change) => Ok(Redirect::to(&format!("/memories?done={change}")).into_response()),
        Err(error) => {
            let (status, sentence) = refusal(error)?;
            refused(&st, &ctx, status, sentence.into()).await
        }
    }
}

async fn read_again(State(st): State<AppState>, ctx: Ctx) -> Result<Redirect, OcError> {
    st.service.read_again(&ctx.user).await.map_err(owners_only)?;
    Ok(Redirect::to("/memories"))
}
