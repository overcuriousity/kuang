//! Asks judges how the owner's runs went: by what the owner wrote next, and whether an answer does what it was asked for.

use std::sync::Arc;
use std::time::Instant;

use time::OffsetDateTime;

use crate::checks::{Evidence, Facts, Judgement, follow_up, looking_back};
use crate::engine::Engine;
use crate::error::Error;
use crate::memory::librarian::{Did, Job, Planned};
use crate::store::{Asking, CheckAnswer, Message, Role, Run, RunKind, RunStatus, Store, final_answer};

const NO_ANSWER: &str = "No judge gave an answer that can be used.";

pub struct VerdictParts {
    pub store: Store,
    /// Has the judges, and the backends that check answers.
    pub engine: Arc<Engine>,
    /// The username in `app.owner`. Nobody is asked about the runs of others.
    pub owner: String,
}

pub struct Verdicts {
    parts: VerdictParts,
    planned: Planned<Asking>,
}

impl Verdicts {
    pub fn new(parts: VerdictParts) -> Self {
        Self { parts, planned: Planned::default() }
    }

    /// Nothing if there is nothing to ask about it.
    async fn evidence(&self, asking: Asking) -> Result<Option<Evidence>, Error> {
        let VerdictParts { store, engine, owner } = &self.parts;
        let run = store.run(asking.run).await?;
        if run.status != RunStatus::Done || !store.username(&run).await?.eq_ignore_ascii_case(owner.trim()) {
            return Ok(None);
        }
        // As the owner has it before them, also if a correction has led to nothing.
        let answer = final_answer(store.run_messages(&run).await?, store.first_answer_stands(run.id).await?);
        let Some(answer) = answer.filter(|answer| !answer.text.trim().is_empty()) else { return Ok(None) };
        let redactor = engine.redactor();
        if let Some(next) = asking.follow_up {
            let Some((next, _)) = store.message_in_thread(next).await? else { return Ok(None) };
            let asked = self.asked(&run).await?;
            return Ok(Some(follow_up(asked.as_deref(), &answer.text, &next.content, redactor)));
        }
        let conversation = store.conversation_then(&run).await?;
        let is_asked = |m: &&Message| m.run_id == run.id && m.role == Role::User && !m.hidden;
        if run.kind != RunKind::Chat || conversation.messages.iter().find(is_asked).is_none() {
            return Ok(None);
        }
        let steps = store.steps(run.id).await?;
        let facts = Facts::about(answer, &run, Vec::new(), &steps, &conversation, Vec::new());
        Ok(Some(looking_back(&run, &facts, &conversation, redactor)))
    }

    /// The message that has led to the answer. A report follows from the last one before it, and a reminder from none.
    async fn asked(&self, run: &Run) -> Result<Option<String>, Error> {
        if run.kind != RunKind::Chat {
            return Ok(None);
        }
        Ok(self.parts.store.last_said(run.thread_id, run.id).await?.map(|message| message.content))
    }
}

impl Job for Verdicts {
    fn name(&self) -> &'static str {
        "verdicts"
    }

    async fn wants_model(&self, now: OffsetDateTime) -> Result<bool, Error> {
        let next = self.parts.store.next_asking(now).await?;
        self.planned.keep(now, next);
        Ok(next.is_some())
    }

    /// Asks about one run.
    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        let started = Instant::now();
        let VerdictParts { store, engine, owner } = &self.parts;
        if store.pair_follow_ups(owner.trim()).await? {
            return Ok(Did::Something);
        }
        let next = match self.planned.take(now) {
            Some(next) => next,
            None => store.next_asking(now).await?,
        };
        let Some(asking) = next else { return Ok(Did::Nothing) };
        let Some(evidence) = self.evidence(asking).await? else {
            store.leave_unasked(asking).await?;
            return Ok(Did::Something);
        };
        let asker = engine.judging();
        // Before the request, because that may end the judge, and then nobody could say whose fault it was.
        if asking.tried {
            asker.is_there().await?;
        }
        let Judgement { checks, failure, .. } = engine.judge(&evidence, asking.question).await;
        let check = checks.first().ok_or(Error::Impossible)?;
        let is_answered = check.answer != CheckAnswer::Unknown;
        if !is_answered && let Some(error) = failure {
            store.note_failed_asking(asking).await?;
            // One that is away says nothing about the text, which would otherwise be passed over.
            if !asking.tried && !asker.is_about_the_text(&error).await {
                return Err(Error::Endpoint(error.to_string()));
            }
        }
        store.end_asking(asking, check, now + started.elapsed()).await?;
        if !is_answered {
            // So the job pauses, and a judge that hangs does not hold up the others for each of the runs.
            return Err(Error::Endpoint(NO_ANSWER.to_owned()));
        }
        let (run, question, answer) = (asking.run, asking.question, check.answer);
        tracing::debug!(run, %question, %answer, "a judge was asked how a run went");
        Ok(Did::Something)
    }
}
