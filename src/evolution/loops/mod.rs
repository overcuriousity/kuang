//! The loops that act by themselves. Each is a job of the librarian that takes up what is new in how runs went, asks its
//! rule in `rules.rs`, and saves what it does with what it has counted: a row in `acts`, and one in the log of changes,
//! where the owner can undo it. All of that is one transaction of the store (`src/store/acts.rs`).
//!
//! What was undone is not done again for the same runs, so each loop counts only those that are newer than its last act
//! about the same thing.

use std::sync::{Mutex, PoisonError};

use crate::error::Error;
use crate::llm::LlmError;
use crate::memory::asking::Asker;

pub mod dreams;
pub mod judges;
pub mod memories;
pub mod skills;
pub mod tasks;
pub mod telling;

/// The runs of the last request that failed while its model was away. Only in memory, because after a restart it may fail
/// once more.
#[derive(Default)]
struct Failed(Mutex<Option<Vec<i64>>>);

impl Failed {
    /// Whether a request about these has failed before while its model was away.
    fn is_about(&self, runs: &[i64]) -> bool {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).as_deref() == Some(runs)
    }

    fn forget(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// An error if the model is only away, which says nothing about what was asked, so that it is asked again after a pause.
    /// Not twice in a row if it was there before it was asked: then the text may be what ends it each time.
    async fn unless_away(&self, runs: &[i64], asker: &Asker<'_>, failure: &LlmError) -> Result<(), Error> {
        let is_refused = matches!(failure, LlmError::RateLimited { .. } | LlmError::Unauthorized);
        if !is_refused && (self.is_about(runs) || asker.is_about_the_text(failure).await) {
            return Ok(());
        }
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(runs.to_vec());
        Err(Error::Endpoint(asker.redactor.clean(&failure.to_string())))
    }
}
