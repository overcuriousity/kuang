//! Asks judges how the owner's runs went: by what the owner wrote next, and whether an answer does what it was asked for.

use std::sync::Arc;

use time::OffsetDateTime;

use super::asking::{Asked, Asks, answered, ask_about};
use crate::checks::{Evidence, Facts, Judgement, follow_up, looking_back};
use crate::engine::Engine;
use crate::error::Error;
use crate::memory::asking::Asker;
use crate::memory::librarian::{Did, Job, Planned};
use crate::store::{Asking, CheckAnswer, Message, NewCheck, Question, Role, Run, RunKind, Store, Topic};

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

    /// The message that has led to the answer. A report follows from the last one before it, and a reminder from none.
    async fn asked(&self, run: &Run) -> Result<Option<String>, Error> {
        if run.kind != RunKind::Chat {
            return Ok(None);
        }
        Ok(self.parts.store.last_said(run.thread_id, run.id).await?.map(|message| message.content))
    }
}

impl Asks for Verdicts {
    type Evidence = Evidence;
    type Said = NewCheck;

    fn store(&self) -> &Store {
        &self.parts.store
    }

    async fn asker(&self) -> Asker<'_> {
        self.parts.engine.judging()
    }

    async fn evidence(&self, asking: Asking) -> Result<Option<Evidence>, Error> {
        let VerdictParts { store, engine, owner } = &self.parts;
        let Some((run, answer)) = answered(store, owner, asking.run).await? else { return Ok(None) };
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

    async fn ask(&self, asking: Asking, evidence: &Evidence) -> Result<Asked<NewCheck>, Error> {
        let question = if asking.topic == Topic::FollowUp { Question::FollowUp } else { Question::Answered };
        let Judgement { checks, failure, .. } = self.parts.engine.judge(evidence, question).await;
        let said = checks.into_iter().next().ok_or(Error::Impossible)?;
        Ok(Asked { is_answered: said.answer != CheckAnswer::Unknown, said, failure })
    }

    async fn save(&self, asking: Asking, said: &NewCheck, now: OffsetDateTime) -> Result<(), Error> {
        self.parts.store.end_asking(asking, said, now).await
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
        let VerdictParts { store, owner, .. } = &self.parts;
        if store.pair_follow_ups(owner.trim()).await? {
            return Ok(Did::Something);
        }
        let next = match self.planned.take(now) {
            Some(next) => next,
            None => store.next_asking(now).await?,
        };
        let Some(asking) = next else { return Ok(Did::Nothing) };
        ask_about(self, asking, now).await
    }
}
