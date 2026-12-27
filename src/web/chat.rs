//! The page of a thread and the ways to change one.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use askama::Template;
use axum::Router;
use axum::extract::rejection::FormRejection;
use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderName, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use oc_kit::OcError;
use oc_kit::identity::User;
use oc_kit::ui::{Html, Icon, StatusBar};
use serde::Deserialize;

use super::turn::turn;
use super::{Ctx, Hx, workbench};
use crate::api::sentence;
use crate::error::Error;
use crate::service::Sent;
use crate::state::AppState;
use crate::store::{Origin, Thread};

/// What the model has written so far of answers that are not saved yet, by run.
pub(super) type Drafts = HashMap<i64, String>;

/// How many of the last messages are known again when they come a second time.
const SENT_KEYS: usize = 1000;
const HX_REFRESH: HeaderName = HeaderName::from_static("hx-refresh");

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(latest))
        .route("/threads", post(new_thread))
        .route("/threads/{id}", get(thread))
        .route("/threads/{id}/messages", post(send))
}

#[derive(Template)]
#[template(path = "chat.html")]
struct Chat {
    thread: Thread,
    threads: Vec<Thread>,
    turns: Html,
    stop: Html,
    key: Html,
    note: Html,
    error: Option<String>,
    text: String,
    /// False for a page of older messages, where nothing happens any more.
    live: bool,
}

/// What a page says about the message that was just sent.
#[derive(Default)]
struct Outcome {
    note: Html,
    error: Option<String>,
    text: String,
}

/// The messages that were sent from a page, so that a second press of the button does not send one twice.
#[derive(Clone, Default)]
pub struct SentKeys(Arc<Mutex<VecDeque<(i64, String)>>>);

impl SentKeys {
    /// False when the user has sent this one before.
    fn claim(&self, user: i64, key: &str) -> bool {
        let mut sent = self.lock();
        if sent.iter().any(|(by, known)| *by == user && known == key) {
            return false;
        }
        if sent.len() == SENT_KEYS {
            sent.pop_front();
        }
        sent.push_back((user, key.to_owned()));
        true
    }

    /// After a failure, so that the same message can be sent again.
    fn release(&self, user: i64, key: &str) {
        self.lock().retain(|(by, known)| *by != user || known != key);
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<(i64, String)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

async fn latest(State(st): State<AppState>, ctx: Ctx) -> Result<Response, OcError> {
    let newest = st.service.threads(&ctx.user).await?.into_iter().next();
    let thread = match newest {
        Some(thread) => thread,
        None => st.service.open_thread(&ctx.user, None, Origin::Web).await?,
    };
    page(&st, &ctx, thread.id, None, Outcome::default()).await
}

async fn new_thread(State(st): State<AppState>, ctx: Ctx) -> Result<Redirect, OcError> {
    let thread = st.service.open_thread(&ctx.user, None, Origin::Web).await?;
    Ok(Redirect::to(&format!("/threads/{}", thread.id)))
}

#[derive(Deserialize)]
struct Before {
    before: Option<i64>,
}

async fn thread(
    State(st): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
    Query(query): Query<Before>,
) -> Result<Response, OcError> {
    page(&st, &ctx, id, query.before, Outcome::default()).await
}

async fn page(st: &AppState, ctx: &Ctx, id: i64, before: Option<i64>, outcome: Outcome) -> Result<Response, OcError> {
    let user = &ctx.user;
    let thread = st.service.thread(user, id).await?;
    let trail = [(format!("/threads/{id}"), thread.name.clone())];
    let title = thread.name.clone();
    // The stream brings the draft. Without JavaScript nothing would put the answer in its place.
    let turns = turns(st, user, id, before, &HashMap::new()).await?;
    let body = Html::render(&Chat {
        threads: st.service.threads(user).await?,
        turns,
        stop: stop(st, user, id).await?,
        key: key(),
        note: outcome.note,
        error: outcome.error,
        text: outcome.text,
        live: before.is_none(),
        thread,
    });
    let mut page = workbench(st, ctx, &trail, &title, body);
    if before.is_none() {
        page.extra_js = vec![st.assets.url("chat.js")];
        page.shortcuts.splice(0..0, [("Enter", "Send the message"), ("Shift+Enter", "Start a new line")]);
        let live = Html::raw("<span data-oc-live><span>Not live</span></span>");
        page.statusbar = Some(StatusBar { items: vec![live, context(st, user, id).await?] });
    }
    Ok(page.into_response())
}

/// The whole body of the thread, as the stream sends it after every connect.
pub(super) async fn everything(st: &AppState, user: &User, thread: i64, drafts: &Drafts) -> Result<Html, Error> {
    Ok(Html::join([
        turns(st, user, thread, None, drafts).await?,
        stop(st, user, thread).await?,
        context(st, user, thread).await?,
    ]))
}

async fn turns(st: &AppState, user: &User, thread: i64, before: Option<i64>, drafts: &Drafts) -> Result<Html, Error> {
    let (turns, earlier) = st.service.turns(user, thread, before.unwrap_or(i64::MAX)).await?;
    let owner = st.service.is_owner(user);
    let mut html = String::from("<div class=\"kg-turns\" id=\"kg-turns\">\n");
    if let Some(first) = turns.first().filter(|_| earlier) {
        let link = format!("<p><a href=\"/threads/{thread}?before={}\">Earlier messages</a></p>\n", first.run.id);
        html.push_str(&link);
    }
    for one in &turns {
        html.push_str(turn(one, owner, drafts.get(&one.run.id).map_or("", String::as_str)).as_str());
    }
    html.push_str("</div>\n");
    Ok(Html::raw(html))
}

/// The button that stops the run under way, in an element that is there without one too.
pub(super) async fn stop(st: &AppState, user: &User, thread: i64) -> Result<Html, Error> {
    let button = st.service.open_run(user, thread).await?.map(|run| {
        format!(
            "<form method=\"post\" action=\"/runs/{run}/cancel\"><button type=\"submit\" class=\"oc-btn\" \
             id=\"kg-stop-run\" hx-post=\"/runs/{run}/cancel\" hx-swap=\"none\" hx-sync=\"this:drop\">Stop</button></form>"
        )
    });
    Ok(Html::raw(format!("<div class=\"kg-stop\" id=\"kg-stop\">{}</div>\n", button.unwrap_or_default())))
}

pub(super) async fn context(st: &AppState, user: &User, thread: i64) -> Result<Html, Error> {
    #[derive(Template)]
    #[template(
        source = "<span class=\"kg-context\" id=\"kg-context\">{{ percent }}% of context · {{ model }}</span>\n",
        ext = "html"
    )]
    struct Context<'a> {
        percent: u64,
        model: &'a str,
    }
    let percent = st.service.context_percent(user, thread).await?;
    Ok(Html::render(&Context { percent, model: st.service.model() }))
}

fn key() -> Html {
    Html::raw(format!("<input type=\"hidden\" name=\"key\" id=\"kg-key\" value=\"{}\">\n", uuid::Uuid::new_v4()))
}

#[derive(Deserialize)]
struct Message {
    #[serde(default)]
    text: String,
    /// New for every page and every message that was sent from it.
    #[serde(default)]
    key: String,
}

async fn send(
    State(st): State<AppState>,
    ctx: Ctx,
    Hx(hx): Hx,
    Path(id): Path<i64>,
    form: Result<Form<Message>, FormRejection>,
) -> Result<Response, OcError> {
    let message = match form {
        Ok(Form(message)) => message,
        Err(rejected) => return Ok((rejected.status(), sentence(rejected.status())).into_response()),
    };
    let user = &ctx.user;
    if !message.key.is_empty() && !st.sent.claim(user.id, &message.key) {
        return Ok(if hx {
            [(HX_REFRESH, "true")].into_response()
        } else {
            Redirect::to(&format!("/threads/{id}")).into_response()
        });
    }
    // Browsers send the line breaks of a text field as CRLF.
    let text = message.text.replace("\r\n", "\n");
    match st.service.send(user, id, &text, None).await {
        Ok(Sent::Run(run)) if hx => {
            let turn = turn(&st.service.turn(user, run).await?, st.service.is_owner(user), "");
            // Without the Stop button: this may arrive after the run has ended, and the stream brings the button.
            Ok(Html::join([turn, key()]).into_response())
        }
        Ok(Sent::Run(run)) => Ok(Redirect::to(&format!("/threads/{id}#run-{run}")).into_response()),
        Ok(Sent::Reply(reply)) if hx => Ok(Html::join([note(&reply), key()]).into_response()),
        Ok(Sent::Reply(reply)) => page(&st, &ctx, id, None, Outcome { note: note(&reply), ..Outcome::default() }).await,
        Err(error) => {
            st.sent.release(user.id, &message.key);
            let error = OcError::from(error);
            let status = error.status();
            if hx || !(status == StatusCode::UNPROCESSABLE_ENTITY || status == StatusCode::CONFLICT) {
                return Err(error);
            }
            let outcome = Outcome { error: Some(error.to_string()), text, ..Outcome::default() };
            Ok((status, page(&st, &ctx, id, None, outcome).await?).into_response())
        }
    }
}

/// The answer to a command, which is not saved and stays until the next message.
fn note(reply: &str) -> Html {
    Html::raw(format!("<p class=\"kg-text kg-note\" id=\"kg-note\">{}</p>\n", html_escape::encode_text(reply)))
}
