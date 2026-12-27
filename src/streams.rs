//! What every event stream is held to, whether a page or a client opens it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::body::Body;
use axum::http::header;
use axum::http::request::Parts;
use axum::response::Response;
use futures_util::StreamExt;
use oc_kit::auth::AuthState;
use oc_kit::identity::extract::resolve_user;
use tower_sessions::Session;

use crate::state::AppState;

/// Each one holds a connection, of which the server has only so many.
pub const STREAMS: usize = 16;
/// What a client that was refused a stream should wait, in seconds.
pub const RETRY_AFTER: &str = "10";
const RECHECK: Duration = Duration::from_secs(60);

/// How often an open event stream looks again at the credentials it was opened with. A request extension, so that a
/// test need not wait a minute.
#[derive(Debug, Clone, Copy)]
pub struct Recheck(pub Duration);

/// The open event streams of each user.
#[derive(Clone, Default)]
pub struct OpenStreams(Arc<Mutex<HashMap<i64, usize>>>);

impl OpenStreams {
    /// Nothing when the user has as many as are allowed.
    pub fn claim(&self, user: i64) -> Option<Place> {
        let mut open = self.count();
        let count = open.entry(user).or_default();
        if *count >= STREAMS {
            return None;
        }
        *count += 1;
        Some(Place { streams: self.clone(), user })
    }

    fn count(&self) -> MutexGuard<'_, HashMap<i64, usize>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One of a user's streams, given back when it is dropped.
pub struct Place {
    streams: OpenStreams,
    user: i64,
}

impl Drop for Place {
    fn drop(&mut self) {
        if let Some(count) = self.streams.count().get_mut(&self.user) {
            *count -= 1;
        }
    }
}

pub fn refusal() -> String {
    format!("You have {STREAMS} event streams open; close one, then try again.")
}

/// Ends the stream when the server stops or the credentials of the request no longer hold, and gives its place back.
pub fn guarded(st: &AppState, place: Place, parts: Parts, response: Response) -> Response {
    let every = parts.extensions.get::<Recheck>().map_or(RECHECK, |Recheck(every)| *every);
    let (closed, lapsed) = (st.service.closed(), lapsed(parts, st.auth.clone(), place.user, every));
    let over = async move {
        tokio::select! {
            () = closed => {}
            () = lapsed => {}
        }
    };
    response.map(|body| {
        let events = body.into_data_stream().take_until(over);
        Body::from_stream(events.map(move |chunk| {
            let _held = &place;
            chunk
        }))
    })
}

/// Returns once the request's token or session no longer signs the user in.
async fn lapsed(mut parts: Parts, auth: AuthState, user: i64, every: Duration) {
    let bearer = parts.headers.get(header::AUTHORIZATION).and_then(|value| value.to_str().ok());
    let session = !bearer.is_some_and(|value| value.starts_with("Bearer "));
    loop {
        tokio::time::sleep(every).await;
        // A session keeps what it has read, so it would not notice that it was signed out elsewhere.
        if let Some(session) = parts.extensions.get::<Session>().filter(|_| session)
            && (session.load().await.is_err() || session.is_empty().await)
        {
            return;
        }
        match resolve_user(&mut parts, &auth).await {
            Ok(Some(found)) if found.id == user => {}
            _ => return,
        }
    }
}
