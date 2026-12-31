//! Asks a judge whether a skill was the reason why a run that had read it failed. What failed for another reason does
//! not count against the skill.

use std::sync::Arc;

use time::OffsetDateTime;

use super::asking::{Asked, Asks, answered, ask_about};
use crate::checks::{self, Decider, Matter, calls, reasoned, used};
use crate::error::Error;
use crate::memory::asking::{Asker, LONGEST};
use crate::memory::librarian::{Did, Job, Planned};
use crate::memory::valid::SkillText;
use crate::store::skills::SkillVersion;
use crate::store::{Asking, Blame, Message, Role, Run, RunKind, RunStatus, Store};
use crate::tools::redact::Redactor;

pub struct CauseParts {
    pub store: Store,
    /// As the librarian asks it.
    pub decider: Arc<Decider>,
    pub redactor: Redactor,
    /// The username in `app.owner`. Nobody is asked about the runs of others.
    pub owner: String,
}

pub struct Causes {
    parts: CauseParts,
    planned: Planned<Asking>,
}

pub(super) struct Followed {
    text: String,
    /// Each with what the judge is shown of it.
    versions: Vec<(i64, String)>,
}

impl Causes {
    pub fn new(parts: CauseParts) -> Self {
        Self { parts, planned: Planned::default() }
    }
}

/// What the run was for: the last message of the user, or what the worker was told.
pub(super) async fn asked_of(store: &Store, run: &Run) -> Result<Option<Message>, Error> {
    if run.kind != RunKind::Worker {
        return store.last_said(run.thread_id, run.id).await;
    }
    Ok(store.run_messages(run).await?.into_iter().find(|message| message.role == Role::User))
}

/// For a judge or a model.
pub(super) fn whole(name: &str, version: &SkillVersion) -> String {
    let (summary, documentation) = (Some(version.summary.clone()), version.documentation.clone());
    SkillText { name: name.to_owned(), summary, documentation }.whole()
}

impl Asks for Causes {
    type Evidence = Followed;
    type Said = Vec<Blame>;

    fn store(&self) -> &Store {
        &self.parts.store
    }

    async fn asker(&self) -> Asker<'_> {
        self.parts.decider.asker(&[Matter::Caused]).await
    }

    async fn evidence(&self, asking: Asking) -> Result<Option<Followed>, Error> {
        let CauseParts { store, redactor, owner, .. } = &self.parts;
        // A run can have failed because it gave no answer. It is one of the owner, or no loop counts it.
        let answer = answered(store, owner, asking.run).await?.map(|(_, answer)| answer.text).unwrap_or_default();
        let run = store.run(asking.run).await?;
        if run.status != RunStatus::Done || !store.username(&run).await?.eq_ignore_ascii_case(owner.trim()) {
            return Ok(None);
        }
        let Some(asked) = asked_of(store, &run).await? else { return Ok(None) };
        let read = store.versions_read_by(run.id).await?.into_iter();
        let versions: Vec<_> = read.map(|(name, version)| (version.id, whole(&name, &version))).collect();
        if versions.is_empty() {
            return Ok(None);
        }
        let calls = calls(&store.steps(run.id).await?);
        let conversation = store.conversation_then(&run).await?;
        let work = used(&run, &asked, &conversation, &calls, &answer, redactor);
        let source = run.outside.then(|| format!("run {}", run.id));
        Ok(Some(Followed {
            text: reasoned(&work, &store.why_failed(&run).await?, source.as_deref(), redactor),
            versions,
        }))
    }

    async fn ask(&self, _: Asking, Followed { text, versions }: &Followed) -> Result<Asked<Vec<Blame>>, Error> {
        let decider = &self.parts.decider;
        let asked: Vec<_> = versions.iter().map(|(_, about)| checks::Asked { matter: Matter::Caused, about }).collect();
        let (decided, failure) = decider.ask_or_fail(text, &asked, LONGEST).await;
        let blame = |((version, _), decided): (&(i64, String), Option<checks::Decided>)| {
            let decided = decided?;
            let judge = format!("{} {}", decided.judge, decider.wording(Matter::Caused));
            Some(Blame { version: *version, is_cause: decided.is_yes(), judge })
        };
        let said: Vec<Blame> = versions.iter().zip(decided).filter_map(blame).collect();
        Ok(Asked { is_answered: !said.is_empty(), said, failure })
    }

    async fn save(&self, asking: Asking, said: &Vec<Blame>, now: OffsetDateTime) -> Result<(), Error> {
        self.parts.store.end_blaming(asking, said, now).await
    }
}

impl Job for Causes {
    fn name(&self) -> &'static str {
        "causes"
    }

    async fn wants_model(&self, now: OffsetDateTime) -> Result<bool, Error> {
        let next = self.parts.store.next_caused(now).await?;
        self.planned.keep(now, next);
        Ok(next.is_some())
    }

    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        let next = match self.planned.take(now) {
            Some(next) => next,
            None => self.parts.store.next_caused(now).await?,
        };
        let Some(asking) = next else { return Ok(Did::Nothing) };
        ask_about(self, asking, now).await
    }
}
