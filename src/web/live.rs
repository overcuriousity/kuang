//! What happens in a thread, as the pieces of its page that change.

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

use super::chat::{Drafts, context, everything, stop};
use super::turn::turn;
use super::{Ctx, Id};
use crate::error::Error;
use crate::state::AppState;
use crate::store::RunStatus;
use crate::streams;
use crate::tools::path::{Envelope, Event};

const SPOKEN_CHARS: usize = 300;

pub fn routes() -> Router<AppState> {
    Router::new().route("/threads/{id}/live", get(live))
}

/// The events are `thread`, the whole body, first and whenever some were lost; `turn`, one run as it is now; `delta`,
/// the number of a run and more text of its draft; and `say`, for screen readers. All but the last are HTML.
async fn live(State(st): State<AppState>, ctx: Ctx, Id(id): Id, parts: Parts) -> Result<Response, OcError> {
    let (events, drafts) = st.service.follow(&ctx.user, id).await?;
    let Some(place) = st.streams.claim(ctx.user.id) else {
        let retry = [(header::RETRY_AFTER, streams::RETRY_AFTER)];
        return Ok((StatusCode::TOO_MANY_REQUESTS, retry, streams::refusal()).into_response());
    };
    let live = Live { st: st.clone(), user: ctx.user, thread: id, events, drafts, begun: false };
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
}

impl Live {
    /// Nothing once no more events can come.
    async fn next(&mut self) -> Result<Option<Vec<Piece>>, Error> {
        if !std::mem::replace(&mut self.begun, true) {
            return Ok(Some(vec![self.everything().await?]));
        }
        loop {
            match self.events.recv().await {
                Ok(envelope) if envelope.thread == self.thread => return self.pieces(envelope).await.map(Some),
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => {
                    (self.events, self.drafts) = self.st.service.follow(&self.user, self.thread).await?;
                    return Ok(Some(vec![self.everything().await?]));
                }
                Err(RecvError::Closed) => return Ok(None),
            }
        }
    }

    async fn everything(&self) -> Result<Piece, Error> {
        Ok(piece("thread", &everything(&self.st, &self.user, self.thread, &self.drafts).await?))
    }

    async fn pieces(&mut self, Envelope { run, event, .. }: Envelope) -> Result<Vec<Piece>, Error> {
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
            Event::ApprovalNeeded { line, .. } => Some(format!("Kuang asks for approval. {line}")),
            // The page has no place for it yet.
            Event::Background => return Ok(Vec::new()),
            Event::Queued | Event::Started | Event::ToolStarted { .. } | Event::ToolEnded { .. } => None,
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
