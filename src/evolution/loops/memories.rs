//! Retires memories that harm, and makes saving stricter where such memories come from.

use std::sync::{Mutex, PoisonError};

use time::{Duration, OffsetDateTime};

use crate::error::Error;
use crate::evolution::rules::{MEMORY_HARMS, SOURCE_REST_HOURS};
use crate::memory::librarian::{Did, Job};
use crate::store::Store;
use crate::store::changes::Source;

/// Those with a question whose threshold decides about saving. The harvest asks `about_user` and `lasting` of each fact,
/// and the tool `append_memory` asks `planted` after text from outside. What the owner writes is asked about by nobody,
/// and a merge only by `relation`, which has no threshold.
const SOURCES: [Source; 3] = [Source::Harvest, Source::Chat, Source::Worker];

pub struct Memories {
    store: Store,
}

impl Memories {
    pub fn new(store: Store) -> Self {
        Self { store }
    }
}

impl Job for Memories {
    fn name(&self) -> &'static str {
        "loop of memories"
    }

    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        Ok(if self.store.weigh_memory(&MEMORY_HARMS, now).await? { Did::Something } else { Did::Nothing })
    }
}

/// Only of use with a decision model, because the answers of a language model have no probability.
pub struct Sources {
    store: Store,
    /// Only in memory, because looking once more after a restart does no harm.
    rests_until: Mutex<Option<OffsetDateTime>>,
}

impl Sources {
    pub fn new(store: Store) -> Self {
        Self { store, rests_until: Mutex::default() }
    }
}

impl Job for Sources {
    fn name(&self) -> &'static str {
        "loop of sources"
    }

    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        let rests_until = || self.rests_until.lock().unwrap_or_else(PoisonError::into_inner);
        let rest = *rests_until();
        if let Some(until) = rest.filter(|until| *until > now) {
            return Ok(Did::NotBefore(until));
        }
        for source in SOURCES {
            self.store.weigh_source(source, now).await?;
        }
        let until = now + Duration::hours(SOURCE_REST_HOURS.into());
        *rests_until() = Some(until);
        Ok(Did::NotBefore(until))
    }
}
