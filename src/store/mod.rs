//! All SQL lives here. Each change is saved before the engine acts on it.

mod acts;
mod asked;
pub mod cases;
pub mod changes;
mod chats;
mod checks;
mod clean_files;
mod collect;
pub mod decisions;
pub mod drafts;
mod dream_log;
mod dreams;
mod dreamt;
mod effects;
mod failing;
mod files;
mod firing;
mod forecasts;
pub mod harvests;
pub mod index;
mod judges;
mod keeping;
mod lineage;
mod measure;
pub mod memories;
mod messages;
mod missed;
mod nights;
pub mod origins;
mod outbox;
pub mod overview;
mod pairs;
mod purged;
mod reactions;
mod received;
mod runs;
mod settings;
mod settle;
pub mod shown;
pub mod skills;
pub(crate) mod sources;
mod tasks;
mod telling;
mod texts;
mod threads;
mod turns;
mod types;
mod unjudged;
mod verdicts;
mod workers;

use std::sync::Arc;

use sqlx::{Sqlite, SqlitePool, Transaction};

pub(crate) use asked::{Asking, Topic};
pub use chats::{Chat, Due, KnownChat};
pub use checks::*;
pub use collect::Collected;
pub use dream_log::{Dream, DreamEnd, Dreamt};
pub(crate) use dream_log::{ForecastRow, NightOfDreams, RecipeRow};
pub(crate) use dreams::Dreamable;
pub use dreams::{DreamOf, ForecastState};
pub(crate) use dreamt::Replacing;
pub(crate) use effects::Effect;
pub(crate) use failing::{Blame, Drawn, Failing, Remedy, Useless, Way};
pub use files::{KeptFile, NewFile};
pub use firing::*;
pub use forecasts::Forecast;
pub(crate) use forecasts::Wrote;
pub use judges::Moved;
pub(crate) use judges::{Asked, Measuring};
pub use measure::*;
pub(crate) use messages::{answer, final_answer, first_answer_stands};
pub(crate) use missed::{Cause, Missed, NewText, Next};
pub(crate) use nights::Night;
pub use outbox::{FailedParcel, Outgoing, ParcelKind};
pub use received::{Heard, Received, Transcript};
pub(crate) use received::{NOTHING_TO_STOP, Stopping};
pub(crate) use runs::STOPPED_WHILE_RUNNING;
pub use settings::*;
pub use settle::*;
pub use sources::Strictness;
pub(crate) use tasks::text_before;
pub use tasks::*;
pub(crate) use texts::{Earlier, Led};
pub use types::*;
pub(crate) use unjudged::{Entry, Kinds};
pub(crate) use workers::DEEPEST;
pub use workers::*;

use crate::background::keeper::Nudge;
use crate::error::Error;

#[derive(Debug, Clone)]
pub struct Store {
    pool: SqlitePool,
    /// Here, so that no change that concerns the keeper can be made without it.
    nudge: Nudge,
    /// As `nudge`, for the librarian.
    librarian_nudge: Nudge,
    /// The same for what has arrived from a messenger.
    inbox_nudge: Nudge,
    /// The same for what a chat of a messenger may have to be told.
    courier_nudge: Nudge,
    /// The username of the owner, to whom their chats in a messenger belong. Empty where none can arrive.
    owner: Arc<str>,
}

impl Store {
    /// Only clones of it reach the same loops. What is changed through another one is noticed late.
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            pool,
            nudge: Nudge::default(),
            librarian_nudge: Nudge::default(),
            inbox_nudge: Nudge::default(),
            courier_nudge: Nudge::default(),
            owner: "".into(),
        }
    }

    /// Needed before [`Store::receive`].
    pub fn owned_by(self, owner: &str) -> Self {
        Self { owner: owner.trim().into(), ..self }
    }

    /// Has the keeper look at the workers. Whatever changes them through the store does so itself.
    pub fn nudge(&self) {
        self.nudge.nudge();
    }

    pub(crate) async fn nudged(&self) {
        self.nudge.nudged().await;
    }

    /// Has the librarian look whether there is something to do. Whatever makes a memory or a skill active, ends a run or
    /// changes its verdict through the store does so itself.
    pub fn nudge_librarian(&self) {
        self.librarian_nudge.nudge();
    }

    pub(crate) async fn librarian_nudged(&self) {
        self.librarian_nudge.nudged().await;
    }

    pub(crate) async fn inbox_nudged(&self) {
        self.inbox_nudge.nudged().await;
    }

    pub(crate) fn nudge_inbox(&self) {
        self.inbox_nudge.nudge();
    }

    pub(crate) async fn courier_nudged(&self) {
        self.courier_nudge.nudged().await;
    }

    /// A deferred transaction that reads and then writes fails at once when another writer got in between.
    async fn write(&self) -> Result<Transaction<'static, Sqlite>, Error> {
        Ok(self.pool.begin_with("BEGIN IMMEDIATE").await?)
    }
}

/// `1 run`, `2 runs`
pub(crate) fn counted(count: u32, what: &str) -> String {
    format!("{count} {what}{}", if count == 1 { "" } else { "s" })
}
