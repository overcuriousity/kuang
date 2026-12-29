//! What a run may do and what it is told, read from what is saved so that a restart changes none of it.

use crate::config::Limits;
use crate::engine::Engine;
use crate::error::Error;
use crate::store::{DEEPEST, Run, RunKind, ThreadSettings, Worker};

#[derive(Debug, Clone)]
pub struct Scope {
    /// The run belongs to the owner and not to a guest.
    pub owner: bool,
    pub kind: RunKind,
    /// How many levels of workers lead to this one; 0 for any other run.
    pub depth: u8,
    pub hops: u32,
    /// Names the only tools of a worker.
    pub profile: Option<String>,
    /// A worker's time is not among them, because it is counted in seconds and can be extended.
    pub limits: Limits,
    pub worker: Option<Worker>,
    /// The backend that is asked first, if the thread has one of its own.
    pub backend: Option<String>,
    /// The thread does without workers.
    pub lite: bool,
    /// After how many rounds of calls a chat has to give the rest to workers; 0 is no limit.
    pub inline_rounds: u32,
    /// The model describes its calls about tasks and workers, and the skills it saves, in plain words.
    pub plain_calls: bool,
    /// The conversation has images, so a model that sees them is asked first.
    pub has_images: bool,
}

impl Scope {
    /// Of a chat run that a user began.
    pub fn chat(owner: bool, limits: Limits) -> Self {
        Self {
            owner,
            kind: RunKind::Chat,
            depth: 0,
            hops: 0,
            profile: None,
            limits,
            worker: None,
            backend: None,
            lite: false,
            inline_rounds: 0,
            plain_calls: false,
            has_images: false,
        }
    }

    pub fn can_start_workers(&self) -> bool {
        self.may_have_started_workers() && !self.lite
    }

    /// Also when the thread has become lite since.
    pub(super) fn may_have_started_workers(&self) -> bool {
        self.owner && self.depth < DEEPEST
    }

    /// Any other run ends without waiting, and the report of its workers starts a new one.
    pub(super) fn waits_for_workers(&self) -> bool {
        // Whoever the owner is by now, those it has started are still there.
        self.kind == RunKind::Worker && self.depth < DEEPEST
    }
}

impl Engine {
    pub(super) async fn scope_of_chats(&self, thread: i64, owner: bool) -> Result<Scope, Error> {
        let parts = &self.parts;
        // Only the language is a guest's to set. The rest can be there from a time as the owner.
        let own = if owner { parts.store.settings(thread).await? } else { ThreadSettings::default() };
        let ThreadSettings { backend, lite, inline_rounds, plain_calls, language: _ } = own;
        Ok(Scope {
            backend,
            lite: lite.unwrap_or_default(),
            inline_rounds: inline_rounds.unwrap_or(parts.workers.inline_rounds),
            plain_calls: plain_calls.unwrap_or(parts.plain_calls),
            ..Scope::chat(owner, parts.limits.clone())
        })
    }

    pub(super) async fn scope(&self, run: &Run) -> Result<Scope, Error> {
        let parts = &self.parts;
        let owner = parts.path.is_owner(&parts.store.username(run).await?);
        let of_chat = async |thread| -> Result<Scope, Error> {
            Ok(Scope { kind: run.kind, hops: run.hops, ..self.scope_of_chats(thread, owner).await? })
        };
        if run.kind != RunKind::Worker {
            return of_chat(run.thread_id).await;
        }
        let worker = parts.store.worker(run.id).await?.ok_or(Error::Impossible)?;
        let chat = of_chat(worker.thread).await?;
        let limits = Limits { rounds: parts.workers.rounds, minutes: u32::MAX, tokens: parts.limits.tokens };
        Ok(Scope { depth: worker.depth, profile: Some(worker.profile.clone()), limits, worker: Some(worker), ..chat })
    }
}
