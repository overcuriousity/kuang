//! The page of a thread and the ways to change one.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use askama::Template;
use axum::Router;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::{HeaderName, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use oc_kit::OcError;
use oc_kit::identity::User;
use oc_kit::ui::{Html, Icon, StatusBar};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::errors::signed_out;
use super::turn::turn;
use super::{Ctx, Fields, Hx, Id, workbench};
use crate::engine::to_the_end;
use crate::error::Error;
use crate::service::Sent;
use crate::state::AppState;
use crate::store::{Origin, Thread};

/// What the model has written so far of answers that are not saved yet, by run.
pub(super) type Drafts = HashMap<i64, String>;

/// How many of the last messages are known again when they come a second time.
const SENT_KEYS: usize = 1000;
/// The keys that the pages send are shorter, and a long one would only fill the memory.
const KEY_BYTES: usize = 64;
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
pub struct SentKeys(Arc<Mutex<VecDeque<SentKey>>>);

#[derive(Clone, PartialEq, Eq)]
struct SentKey {
    user: i64,
    key: String,
    /// Of the thread and the text. After a lost response the text can be edited, which makes it another message under
    /// the same key.
    digest: [u8; 32],
}

/// Forgotten again when it is dropped, unless the message was sent.
struct Claim {
    keys: SentKeys,
    sent: SentKey,
    kept: bool,
}

impl SentKeys {
    /// Nothing when the user has sent this very message before.
    fn claim(&self, user: i64, key: &str, thread: i64, text: &str) -> Option<Claim> {
        let digest = Sha256::new().chain_update(thread.to_be_bytes()).chain_update(text).finalize().into();
        let new = SentKey { user, key: key.to_owned(), digest };
        // Without a key, nothing tells a repeat from a message that is meant.
        if key.is_empty() {
            return Some(Claim { keys: self.clone(), sent: new, kept: true });
        }
        let mut sent = self.lock();
        if sent.contains(&new) {
            return None;
        }
        if sent.len() == SENT_KEYS {
            sent.pop_front();
        }
        sent.push_back(new.clone());
        Some(Claim { keys: self.clone(), sent: new, kept: false })
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<SentKey>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Claim {
    fn keep(mut self) {
        self.kept = true;
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if !self.kept {
            self.keys.lock().retain(|sent| *sent != self.sent);
        }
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
    Id(id): Id,
    query: Result<Query<Before>, QueryRejection>,
) -> Result<Response, OcError> {
    let Query(Before { before }) = query.map_err(|_| OcError::NotFound)?;
    page(&st, &ctx, id, before, Outcome::default()).await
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
    struct Context {
        percent: u64,
        model: String,
    }
    let percent = st.service.context_percent(user, thread).await?;
    Ok(Html::render(&Context { percent, model: st.service.model(user, thread).await? }))
}

fn key() -> Html {
    Html::raw(format!("<input type=\"hidden\" name=\"key\" id=\"kg-key\" value=\"{}\">\n", uuid::Uuid::new_v4()))
}

#[derive(Default, Deserialize)]
struct Message {
    #[serde(default)]
    text: String,
    /// New for every page and every message that was sent from it.
    #[serde(default)]
    key: String,
}

/// For a browser without JavaScript whose session has ended.
#[derive(Template)]
#[template(path = "signed_out.html")]
struct NotSent {
    thread: i64,
    key: String,
    text: String,
}

async fn send(
    State(st): State<AppState>,
    ctx: Result<Ctx, Response>,
    Hx(hx): Hx,
    Id(id): Id,
    form: Result<Fields<Message>, Response>,
) -> Result<Response, OcError> {
    let message = match (&ctx, form) {
        (_, Ok(Fields(message))) => message,
        (Ok(_), Err(rejected)) => return Ok(rejected),
        (Err(_), Err(_)) => Message::default(),
    };
    // Browsers send the line breaks of a text field as CRLF.
    let text = message.text.replace("\r\n", "\n");
    let ctx = match ctx {
        Ok(ctx) => ctx,
        // To the sign-in, which the text would not survive.
        Err(refused) if refused.status().is_redirection() && !text.is_empty() => {
            let body = Html::render(&NotSent { thread: id, key: message.key, text });
            return Ok(signed_out(&st, StatusCode::UNAUTHORIZED, "Message not sent", body));
        }
        Err(refused) => return Ok(refused),
    };
    if message.key.len() > KEY_BYTES {
        return Err(OcError::Unprocessable(
            "The key of this message is too long; reload the page and send it again.".into(),
        ));
    }
    let user = &ctx.user;
    let Some(claim) = st.sent.claim(user.id, &message.key, id, &text) else {
        return Ok(if hx {
            [(HX_REFRESH, "true")].into_response()
        } else {
            Redirect::to(&format!("/threads/{id}")).into_response()
        });
    };
    let (service, sender, message) = (st.service.clone(), user.clone(), text.clone());
    // The claim goes along, because the message can still be saved when nobody waits for the response any more.
    let sent = to_the_end(async move {
        let sent = service.send(&sender, id, &message, None).await?;
        claim.keep();
        Ok(sent)
    });
    match sent.await {
        Ok(Sent::Run(run)) if hx => {
            let turn = turn(&st.service.turn(user, run).await?, st.service.is_owner(user), "");
            // Without the Stop button: this may arrive after the run has ended, and the stream brings the button.
            Ok(Html::join([turn, key()]).into_response())
        }
        Ok(Sent::Run(run)) => Ok(Redirect::to(&format!("/threads/{id}#run-{run}")).into_response()),
        Ok(Sent::Reply(reply)) if hx => Ok(Html::join([note(&reply), key()]).into_response()),
        Ok(Sent::Reply(reply)) => page(&st, &ctx, id, None, Outcome { note: note(&reply), ..Outcome::default() }).await,
        Err(error) => {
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
