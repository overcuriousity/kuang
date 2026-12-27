//! What a run may do and what it is told, read from what is saved so that a restart changes none of it.

use crate::config::Limits;
use crate::engine::Engine;
use crate::error::Error;
use crate::store::{DEEPEST, Run, RunKind, Worker};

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
    pub lite: bool,
    /// The model describes its calls about tasks and workers in plain words.
    pub plain_calls: bool,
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
            lite: false,
            plain_calls: false,
        }
    }

    pub fn can_start_workers(&self) -> bool {
        self.owner && self.depth < DEEPEST
    }

    /// Any other run ends without waiting, and the report of its workers starts a new one.
    pub(super) fn waits_for_workers(&self) -> bool {
        // Whoever the owner is by now, those it has started are still there.
        self.kind == RunKind::Worker && self.depth < DEEPEST
    }
}

impl Engine {
    pub(super) fn scope_of_chats(&self, owner: bool) -> Scope {
        Scope { plain_calls: self.parts.plain_calls, ..Scope::chat(owner, self.parts.limits.clone()) }
    }

    pub(super) async fn scope(&self, run: &Run) -> Result<Scope, Error> {
        let parts = &self.parts;
        let owner = parts.path.is_owner(&parts.store.username(run).await?);
        let chat = Scope { kind: run.kind, hops: run.hops, ..self.scope_of_chats(owner) };
        if run.kind != RunKind::Worker {
            return Ok(chat);
        }
        let worker = parts.store.worker(run.id).await?.ok_or(Error::Impossible)?;
        let limits = Limits { rounds: parts.workers.rounds, minutes: u32::MAX, tokens: parts.limits.tokens };
        Ok(Scope { depth: worker.depth, profile: Some(worker.profile.clone()), limits, worker: Some(worker), ..chat })
    }
}
