//! Tells the owner once a day, in the chat that they have used last, what the loops have changed. Nothing if they have
//! changed nothing. It asks no model.

use std::sync::Arc;

use time::OffsetDateTime;

use crate::engine::Engine;
use crate::error::Error;
use crate::evolution::night::Window;
use crate::memory::librarian::{Did, Job};
use crate::store::Store;

pub struct TellingParts {
    pub store: Store,
    pub owner: String,
    pub engine: Arc<Engine>,
    /// Nobody is told anything in the night, but after it, with what it has changed.
    pub night: Window,
    pub timezone: String,
}

pub struct Telling {
    parts: TellingParts,
}

impl Telling {
    pub fn new(parts: TellingParts) -> Self {
        Self { parts }
    }
}

impl Job for Telling {
    fn name(&self) -> &'static str {
        "telling"
    }

    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        let TellingParts { store, owner, engine, night, timezone } = &self.parts;
        if !store.is_something_to_tell(now, timezone).await? {
            return Ok(Did::Nothing);
        }
        if let Some(end) = night.end_if_in(now, timezone) {
            return Ok(Did::NotBefore(end));
        }
        let Some(changes) = store.tell_acts(owner, now, timezone).await? else { return Ok(Did::Nothing) };
        for notice in &changes.notices {
            engine.send_notice(notice);
        }
        for thread in changes.touched {
            engine.send_background(thread);
        }
        Ok(Did::Nothing)
    }
}
