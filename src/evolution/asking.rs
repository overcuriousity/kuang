//! How the librarian asks a judge about runs of the owner that have ended: one run in each step, and what comes of no answer.

use std::time::Instant;

use time::OffsetDateTime;

use crate::error::Error;
use crate::llm::LlmError;
use crate::memory::asking::{Asker, NO_ANSWER};
use crate::memory::librarian::Did;
use crate::store::{Answer, Asking, Run, RunStatus, Store, final_answer};

/// What a job asks about a run, and what it makes of the answer.
pub(super) trait Asks: Sync {
    type Evidence: Send + Sync;
    type Said: Send + Sync;

    fn store(&self) -> &Store;

    /// The language model that may have to answer.
    fn asker(&self) -> impl Future<Output = Asker<'_>> + Send;

    /// Nothing if there is nothing to ask about it.
    fn evidence(&self, asking: Asking) -> impl Future<Output = Result<Option<Self::Evidence>, Error>> + Send;

    fn ask(
        &self,
        asking: Asking,
        evidence: &Self::Evidence,
    ) -> impl Future<Output = Result<Asked<Self::Said>, Error>> + Send;

    /// Saves the answer, or that there was none, and counts the try in the same transaction.
    fn save(
        &self,
        asking: Asking,
        said: &Self::Said,
        now: OffsetDateTime,
    ) -> impl Future<Output = Result<(), Error>> + Send;
}

pub(super) struct Asked<S> {
    pub(super) said: S,
    /// There is something in it that can be used.
    pub(super) is_answered: bool,
    /// Why the language model gave no answer at all.
    pub(super) failure: Option<LlmError>,
}

/// Asks about one run.
pub(super) async fn ask_about(job: &impl Asks, asking: Asking, now: OffsetDateTime) -> Result<Did, Error> {
    let started = Instant::now();
    let store = job.store();
    let Some(evidence) = job.evidence(asking).await? else {
        store.leave_unasked(asking).await?;
        return Ok(Did::Something);
    };
    let asker = job.asker().await;
    // Before the request, because that may end the judge, and then nobody could say whose fault it was.
    if asking.tried {
        asker.is_there().await?;
    }
    let Asked { said, is_answered, failure } = job.ask(asking, &evidence).await?;
    if !is_answered && let Some(error) = failure {
        store.note_failed_asking(asking).await?;
        // One that is away says nothing about the text, which would otherwise be passed over.
        if !asking.tried && !asker.is_about_the_text(&error).await {
            return Err(Error::Endpoint(error.to_string()));
        }
    }
    job.save(asking, &said, now + started.elapsed()).await?;
    if !is_answered {
        // So the job pauses, and a judge that hangs does not hold up the others for each of the runs.
        return Err(Error::Endpoint(NO_ANSWER.to_owned()));
    }
    tracing::debug!(run = asking.run, topic = ?asking.topic, "a judge was asked about a run that has ended");
    Ok(Did::Something)
}

/// The run and its answer, if it has ended well and is one of the owner. `owner` is the username.
pub(super) async fn answered(store: &Store, owner: &str, run: i64) -> Result<Option<(Run, Answer)>, Error> {
    // The answer of a chat is still there, but not what was done for it, and the judge would take that for nothing.
    if store.is_emptied(run).await? {
        return Ok(None);
    }
    let run = store.run(run).await?;
    if run.status != RunStatus::Done || !store.username(&run).await?.eq_ignore_ascii_case(owner.trim()) {
        return Ok(None);
    }
    // As the owner has it before them, also if a correction has led to nothing.
    let answer = final_answer(store.run_messages(&run).await?, store.first_answer_stands(run.id).await?);
    Ok(answer.filter(|answer| !answer.text.trim().is_empty()).map(|answer| (run, answer)))
}
