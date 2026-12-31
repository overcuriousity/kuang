//! Asks a judge which of its memories an answer relied on and which misled it, once it is known how the run went. A skill
//! needs no such question: it was used if it was read.

use std::sync::Arc;

use time::OffsetDateTime;

use super::asking::{Asked, Asks, answered, ask_about};
use crate::checks::{self, Decider, Matter, calls, used};
use crate::error::Error;
use crate::memory::asking::{Asker, LONGEST};
use crate::memory::librarian::{Did, Job, Planned};
use crate::store::{Asking, Effect, Store};
use crate::tools::redact::Redactor;
use crate::tools::shorten;

/// More are not asked about, so that one request has room for all.
const MOST_MEMORIES: usize = 10;
/// Of each. With this, those that are asked about take less than half of the usual `context_chars` of a decision model, which
/// is what [`Decider`] gives to them in one request.
const MEMORY_CHARS: usize = 1_000;

pub struct EffectParts {
    pub store: Store,
    /// As the librarian asks it.
    pub decider: Arc<Decider>,
    pub redactor: Redactor,
    /// The username in `app.owner`. Nobody is asked about the runs of others.
    pub owner: String,
}

pub struct Effects {
    parts: EffectParts,
    planned: Planned<Asking>,
}

pub(super) struct Used {
    text: String,
    /// By number, with what the judge is shown of each.
    memories: Vec<(i64, String)>,
}

impl Effects {
    pub fn new(parts: EffectParts) -> Self {
        Self { parts, planned: Planned::default() }
    }
}

impl Asks for Effects {
    type Evidence = Used;
    type Said = Vec<Effect>;

    fn store(&self) -> &Store {
        &self.parts.store
    }

    async fn asker(&self) -> Asker<'_> {
        self.parts.decider.asker(&[Matter::Relied, Matter::Misled]).await
    }

    async fn evidence(&self, asking: Asking) -> Result<Option<Used>, Error> {
        let EffectParts { store, redactor, owner, .. } = &self.parts;
        let Some((run, answer)) = answered(store, owner, asking.run).await? else { return Ok(None) };
        let Some(asked) = store.last_said(run.thread_id, run.id).await? else { return Ok(None) };
        let given = store.given_to(run.id).await?.memories.into_iter().take(MOST_MEMORIES);
        // Before the cut, because half a secret is no longer recognised.
        let shown = |text: &str| shorten(&redactor.clean(text), MEMORY_CHARS);
        let memories: Vec<_> = given.map(|memory| (memory.id, shown(&memory.content))).collect();
        if memories.is_empty() {
            return Ok(None);
        }
        let calls = calls(&store.steps(run.id).await?);
        let conversation = store.conversation_then(&run).await?;
        Ok(Some(Used { text: used(&run, &asked, &conversation, &calls, &answer.text, redactor), memories }))
    }

    async fn ask(&self, _: Asking, Used { text, memories }: &Used) -> Result<Asked<Vec<Effect>>, Error> {
        let decider = &self.parts.decider;
        let about =
            |(_, about): &'_ (i64, String)| [Matter::Relied, Matter::Misled].map(|matter| (matter, about.clone()));
        let questions: Vec<(Matter, String)> = memories.iter().flat_map(about).collect();
        let asked: Vec<_> = questions.iter().map(|(matter, about)| checks::Asked { matter: *matter, about }).collect();
        let (decided, failure) = decider.ask_or_fail(text, &asked, LONGEST).await;
        let effect = |((memory, _), decided): (&(i64, String), &[Option<checks::Decided>])| {
            // Half an answer about a memory is none.
            let [Some(relied), Some(misled)] = decided else { return None };
            let judge = |of: &checks::Decided| format!("{} {}", of.judge, decider.wording(of.matter));
            let judge = format!("{}, {}", judge(relied), judge(misled));
            Some(Effect { memory: *memory, relied: relied.is_yes(), misled: misled.is_yes(), judge })
        };
        let said: Vec<Effect> = memories.iter().zip(decided.chunks(2)).filter_map(effect).collect();
        Ok(Asked { is_answered: !said.is_empty(), said, failure })
    }

    async fn save(&self, asking: Asking, said: &Vec<Effect>, now: OffsetDateTime) -> Result<(), Error> {
        self.parts.store.end_using(asking, said, now).await
    }
}

impl Job for Effects {
    fn name(&self) -> &'static str {
        "effects"
    }

    async fn wants_model(&self, now: OffsetDateTime) -> Result<bool, Error> {
        let next = self.parts.store.next_used(now).await?;
        self.planned.keep(now, next);
        Ok(next.is_some())
    }

    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        let next = match self.planned.take(now) {
            Some(next) => next,
            None => self.parts.store.next_used(now).await?,
        };
        let Some(asking) = next else { return Ok(Did::Nothing) };
        ask_about(self, asking, now).await
    }
}
