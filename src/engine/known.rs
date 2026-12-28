//! Which memories a prompt is given: decided once for each run, and saved so that a restart changes nothing.

use crate::engine::advance::{Engine, EngineParts};
use crate::engine::prompt::MemoryList;
use crate::engine::scope::Scope;
use crate::error::Error;
use crate::memory::valid::{FEWEST_CHARS, typed};
use crate::store::memories::{Memory, MemoryFilter, MemoryState};
use crate::store::{Run, RunKind};

/// Of the context of the model: what is left has to hold the conversation, and `fit` cannot shorten memories.
pub(crate) const PART_OF_CONTEXT: u32 = 10;
/// How many are tried beyond those that are shown, in the place of some that are too long.
const FURTHER: u32 = 100;

impl Engine {
    /// They are the owner's, and a worker is told what it needs. One that reads pages is better off without the rest.
    fn lists_memories(&self, scope: &Scope) -> bool {
        self.parts.memory.enabled && scope.owner && scope.kind != RunKind::Worker
    }

    /// The memories that the prompt of the run was given at its start. One that is no longer active is gone at once.
    pub(super) async fn memories_of(&self, run: &Run, scope: &Scope) -> Result<Option<MemoryList>, Error> {
        if !self.lists_memories(scope) {
            return Ok(None);
        }
        let store = &self.parts.store;
        if !store.has_looked_up(run.id).await? {
            store.look_up(run.id, &self.memories_about(run, scope).await?, &[]).await?;
        }
        Ok(MemoryList::new(&store.shown_memories(run.id).await?))
    }

    /// The numbers of all active memories if there is room for them. Otherwise those come first that have to do with
    /// what the user wrote last, then the newest that the owner has stated, as far as they fit.
    async fn memories_about(&self, run: &Run, scope: &Scope) -> Result<Vec<i64>, Error> {
        let EngineParts { store, memory, search, .. } = &self.parts;
        let few = self.few_memories().await?;
        if let Some(few) = &few
            && Choice::of(few.clone(), few.len(), self.room(scope)).chosen.len() == few.len()
        {
            return Ok(few.iter().map(|memory| memory.id).collect());
        }
        // In a run that a report has begun, this is the message before it.
        let said = store.last_said(run.thread_id, run.id).await?;
        let said = said.as_ref().map(|message| typed(&message.content)).unwrap_or_default();
        let most = memory.shown.saturating_add(FURTHER);
        let mut ranked: Vec<i64> = match search.memories(said, most as usize).await {
            Ok(found) => found.into_iter().map(|found| found.item).collect(),
            Err(error) => {
                tracing::error!(run = run.id, ?error, "the memories for a prompt could not be searched");
                Vec::new()
            }
        };
        ranked.extend(store.newest_stated(most).await?);
        // There are places for these too, only not enough room for all.
        ranked.extend(few.iter().flatten().rev().map(|memory| memory.id));

        let mut choice = Choice::new(memory.shown as usize, self.room(scope));
        for id in ranked {
            if choice.is_over() {
                break;
            }
            if choice.chosen.iter().any(|memory| memory.id == id) {
                continue;
            }
            if let Some(memory) = store.memory(id).await?.filter(|memory| memory.state == MemoryState::Active) {
                choice.offer(memory);
            }
        }
        Ok(choice.chosen.iter().map(|memory| memory.id).collect())
    }

    /// In tokens.
    fn room(&self, scope: &Scope) -> u32 {
        self.base(scope).primary().context_size / PART_OF_CONTEXT
    }

    /// All active ones if there are no more than are shown, the oldest first, so that a new one leaves the text before
    /// it as it was.
    async fn few_memories(&self) -> Result<Option<Vec<Memory>>, Error> {
        let most = self.parts.memory.shown;
        if most == 0 {
            return Ok(Some(Vec::new()));
        }
        let mut active = self.newest_memories(most.saturating_add(1)).await?;
        active.reverse();
        Ok(Some(active).filter(|active| active.len() <= most as usize))
    }

    async fn newest_memories(&self, limit: u32) -> Result<Vec<Memory>, Error> {
        let filter = MemoryFilter { state: Some(MemoryState::Active), source: None, before: None, limit };
        self.parts.store.memories(&filter).await
    }

    /// For an estimate of what the next request of a chat thread takes. Which ones it will be given depends on what the
    /// user writes, so those of the last run stand in for them, or else the newest.
    pub(super) async fn expected_memories(&self, scope: &Scope, thread: i64) -> Result<Option<MemoryList>, Error> {
        if !self.lists_memories(scope) {
            return Ok(None);
        }
        let store = &self.parts.store;
        let mut expected = self.few_memories().await?.unwrap_or_default();
        if expected.is_empty()
            && let Some(run) = store.last_looked_up(thread).await?
        {
            expected = store.shown_memories(run).await?;
        }
        let most = self.parts.memory.shown;
        if expected.is_empty() {
            expected = self.newest_memories(most).await?;
        }
        Ok(MemoryList::new(&Choice::of(expected, most as usize, self.room(scope)).chosen))
    }
}

/// Memories in the order in which they are offered. One that is too long for the room that is left is passed over.
struct Choice {
    chosen: Vec<Memory>,
    most: usize,
    /// In bytes, as three of them are taken for a token.
    left: usize,
}

impl Choice {
    fn new(most: usize, room: u32) -> Self {
        Self { chosen: Vec::new(), most, left: (room as usize * 3).saturating_sub(MemoryList::HEADING.len()) }
    }

    fn of(memories: Vec<Memory>, most: usize, room: u32) -> Self {
        let mut choice = Self::new(most, room);
        memories.into_iter().for_each(|memory| choice.offer(memory));
        choice
    }

    fn is_full(&self) -> bool {
        self.chosen.len() >= self.most
    }

    /// Nor is there room for the shortest memory. One that is offered all the same is still looked at, because without
    /// its hidden characters it can be shorter.
    fn is_over(&self) -> bool {
        self.is_full() || self.left < MemoryList::BEFORE.len() + FEWEST_CHARS
    }

    fn offer(&mut self, memory: Memory) {
        let length = MemoryList::line(&memory).len();
        if !self.is_full() && length <= self.left {
            self.left -= length;
            self.chosen.push(memory);
        }
    }
}

#[cfg(test)]
mod tests {
    use time::OffsetDateTime;

    use super::*;
    use crate::store::memories::Source;

    #[test]
    fn with_no_room_for_the_shortest_memory_the_choice_is_over() {
        let memory = |chars: usize| Memory {
            id: 1,
            content: "x".repeat(chars),
            state: MemoryState::Active,
            source: Source::Owner,
            stated: true,
            outside: false,
            replaced_by: None,
            run_id: None,
            quote: None,
            created_at: OffsetDateTime::UNIX_EPOCH,
        };
        let after = |left: usize| {
            let mut choice = Choice { chosen: Vec::new(), most: 9, left: MemoryList::line(&memory(50)).len() + left };
            assert!(!choice.is_over());
            choice.offer(memory(50));
            choice.is_over()
        };
        let shortest = MemoryList::line(&memory(10)).len();
        assert!(!after(shortest));
        assert!(after(shortest - 1));
    }
}
