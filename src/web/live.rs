//! What happens in a thread, as the pieces of its page that change.

use std::collections::HashSet;
use std::convert::Infallible;
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::request::Parts;
use axum::http::{HeaderName, StatusCode, header};
use axum::response::sse::{Event as Piece, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{StreamExt, stream};
use html_escape::encode_text;
use oc_kit::OcError;
use oc_kit::identity::User;
use oc_kit::ui::Html;
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::Instant;

use super::chat::{Drafts, context, everything, stop};
use super::turn::turn;
use super::workflows::{Strip, asking, strip};
use super::{Ctx, Id};
use crate::checks::doubt;
use crate::error::Error;
use crate::state::AppState;
use crate::store::RunStatus;
use crate::streams;
use crate::tools::path::{Envelope, Event};

const SPOKEN_CHARS: usize = 300;
/// Workers can change many times in a second, and each look at them asks the database.
const BETWEEN_LOOKS: Duration = Duration::from_secs(1);
/// How long the ages of the workers may stand still.
const AGES: Duration = Duration::from_secs(60);

pub fn routes() -> Router<AppState> {
    Router::new().route("/threads/{id}/live", get(live))
}

/// The events are `thread`, the whole body, first and whenever some were lost; `turn`, one run as it is now; `delta`,
/// the number of a run and more text of its draft; `workers`, those that are open; and `say`, for screen readers. All
/// but the last are HTML.
async fn live(State(st): State<AppState>, ctx: Ctx, Id(id): Id, parts: Parts) -> Result<Response, OcError> {
    let (events, drafts) = st.service.follow(&ctx.user, id).await?;
    let Some(place) = st.streams.claim(ctx.user.id) else {
        let retry = [(header::RETRY_AFTER, streams::RETRY_AFTER)];
        return Ok((StatusCode::TOO_MANY_REQUESTS, retry, streams::refusal()).into_response());
    };
    let live = Live {
        st: st.clone(),
        user: ctx.user,
        thread: id,
        events,
        drafts,
        begun: false,
        first: 0,
        workers: Workers::default(),
    };
    let pieces = stream::unfold(live, |mut live| async {
        match live.next().await {
            Ok(pieces) => pieces.map(|pieces| (stream::iter(pieces.into_iter().map(Ok::<_, Infallible>)), live)),
            Err(error) => {
                // The page connects again and then gets everything anew.
                tracing::error!(thread = live.thread, %error, "a live page is cut off");
                None
            }
        }
    });
    let keep_alive = KeepAlive::new().interval(Duration::from_secs(15));
    let headers = [(HeaderName::from_static("x-accel-buffering"), "no"), (header::CACHE_CONTROL, "no-store")];
    let response = (headers, Sse::new(pieces.flatten()).keep_alive(keep_alive)).into_response();
    Ok(streams::guarded(&st, place, parts, response))
}

struct Live {
    st: AppState,
    user: User,
    thread: i64,
    events: Receiver<Envelope>,
    /// What the page has of the answers that are being written.
    drafts: Drafts,
    begun: bool,
    /// The first run that the page was given.
    first: i64,
    workers: Workers,
}

/// What the page has of the workers, and when to look at them again.
#[derive(Default)]
struct Workers {
    shown: String,
    /// The steps whose approval the page has been asked for.
    asked: HashSet<i64>,
    looked: Option<Instant>,
    next: Option<Instant>,
}

impl Workers {
    fn changed(&mut self) {
        let now = Instant::now();
        let soon = self.looked.map_or(now, |looked| now.max(looked + BETWEEN_LOOKS));
        self.next = Some(self.next.map_or(soon, |next| next.min(soon)));
    }

    /// Gives what there is to say of those that ask for approval since the last look.
    fn take(&mut self, strip: &Strip) -> Vec<String> {
        let now = Instant::now();
        self.looked = Some(now);
        self.next = (!strip.is_empty).then(|| now + AGES);
        strip.html.as_str().clone_into(&mut self.shown);
        let new = strip.asked.iter().filter(|(step, _)| !self.asked.contains(step));
        let new = new.map(|(_, text)| text.clone()).collect();
        self.asked = strip.asked.iter().map(|(step, _)| *step).collect();
        new
    }

    async fn due(&self) {
        match self.next {
            Some(next) => tokio::time::sleep_until(next).await,
            None => std::future::pending().await,
        }
    }
}

impl Live {
    /// Nothing once no more events can come.
    async fn next(&mut self) -> Result<Option<Vec<Piece>>, Error> {
        if !std::mem::replace(&mut self.begun, true) {
            return Ok(Some(vec![self.everything().await?]));
        }
        loop {
            let received = tokio::select! {
                () = self.workers.due() => {
                    let pieces = self.workers().await?;
                    if pieces.is_empty() {
                        continue;
                    }
                    return Ok(Some(pieces));
                }
                received = self.events.recv() => received,
            };
            match received {
                Ok(envelope) if envelope.thread == self.thread => {
                    if matches!(envelope.event, Event::Background) {
                        self.workers.changed();
                        continue;
                    }
                    return self.pieces(envelope).await.map(Some);
                }
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => {
                    (self.events, self.drafts) = self.st.service.follow(&self.user, self.thread).await?;
                    return Ok(Some(vec![self.everything().await?]));
                }
                Err(RecvError::Closed) => return Ok(None),
            }
        }
    }

    async fn everything(&mut self) -> Result<Piece, Error> {
        let (everything, first) = everything(&self.st, &self.user, self.thread, &self.drafts).await?;
        self.first = first;
        let strip = strip(&self.st, &self.user, self.thread).await?;
        self.workers.take(&strip);
        Ok(piece("thread", &Html::join([everything, strip.html])))
    }

    /// The open workers, if the page does not have them as they are.
    async fn workers(&mut self) -> Result<Vec<Piece>, Error> {
        let strip = strip(&self.st, &self.user, self.thread).await?;
        let changed = strip.html.as_str() != self.workers.shown;
        let said = self.workers.take(&strip);
        let mut pieces = Vec::new();
        if changed {
            pieces.push(piece("workers", &strip.html));
        }
        pieces.extend(said.iter().map(|text| Piece::default().event("say").data(spoken(text))));
        Ok(pieces)
    }

    async fn pieces(&mut self, Envelope { run, event, .. }: Envelope) -> Result<Vec<Piece>, Error> {
        // The page would put it above its first turn, as if nothing had been between them.
        if matches!(event, Event::Marked { .. }) && run < self.first {
            return Ok(Vec::new());
        }
        let ended = matches!(event, Event::Ended { .. });
        let said = match event {
            Event::Delta(text) => {
                self.drafts.entry(run).or_default().push_str(&text);
                return Ok(vec![Piece::default().event("delta").data(format!("{run} {}", encode_text(&text)))]);
            }
            Event::DraftDropped => {
                self.drafts.remove(&run);
                None
            }
            Event::Reply { markdown, .. } => {
                self.drafts.remove(&run);
                Some(format!("Kuang: {markdown}"))
            }
            Event::Ended { status, error } => {
                self.drafts.remove(&run);
                error.or_else(|| (status == RunStatus::Cancelled).then(|| "The answer was stopped.".into()))
            }
            Event::ApprovalNeeded { line, why, .. } => Some(asking("Kuang", &line, why.as_deref())),
            Event::Checked { questions, .. } => (!questions.is_empty()).then(|| doubt(&questions)),
            Event::Background
            | Event::Queued
            | Event::Started
            | Event::Checking { .. }
            | Event::Marked { .. }
            | Event::ToolStarted { .. }
            | Event::ToolEnded { .. } => None,
        };
        let (st, user) = (&self.st, &self.user);
        let draft = self.drafts.get(&run).map_or("", String::as_str);
        let changed = turn(&st.service.turn(user, run).await?, st.service.is_owner(user), draft);
        let mut html = vec![changed, stop(st, user, self.thread).await?];
        if ended {
            html.push(context(st, user, self.thread).await?);
        }
        let mut pieces = vec![piece("turn", &Html::join(html))];
        pieces.extend(said.map(|text| Piece::default().event("say").data(spoken(&text))));
        Ok(pieces)
    }
}

fn piece(name: &str, html: &Html) -> Piece {
    Piece::default().event(name).data(html.as_str())
}

/// On one line, and short enough to be heard to the end.
fn spoken(text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= SPOKEN_CHARS {
        return text;
    }
    let start: String = text.chars().take(SPOKEN_CHARS).collect();
    format!("{start} … The rest is in the conversation.")
}
