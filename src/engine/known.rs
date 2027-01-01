//! Which memories and skills a prompt is given: decided once for each run, and saved so that a restart changes nothing.

use std::collections::{HashMap, HashSet};

use jiff::civil::Date;
use time::{Duration, OffsetDateTime};

use crate::dream::forecasts::coming;
use crate::engine::advance::{Engine, EngineParts};
use crate::engine::prompt::{ForecastList, Lists, MemoryList, SkillList};
use crate::engine::scope::Scope;
use crate::error::Error;
use crate::evolution::odds::Counts;
use crate::memory::search::{Found, RANK_OFFSET, Wanted};
use crate::memory::valid::{FEWEST_CHARS, own_words};
use crate::store::changes::Kind;
use crate::store::memories::{Memory, MemoryFilter, MemoryState};
use crate::store::skills::{Skill, SkillFilter};
use crate::store::{Forecast, ForecastState, Run, RunKind};
use crate::tools::defs::{RECALL, SKILL};

/// Of the context of the model: what is left has to hold the conversation, and `fit` cannot shorten memories.
pub(crate) const PART_OF_CONTEXT: u32 = 10;
/// The same for skills.
pub(crate) const PART_FOR_SKILLS: u32 = 20;
/// How many are tried beyond those that are shown, in the place of some that are too long.
const FURTHER: u32 = 100;
/// How many dreams a prompt has at most, without those that have proved useful. They are guesses, and could fill it.
const MOST_GUESSES: usize = 3;
/// How many predictions a prompt has at most.
const MOST_EXPECTED: usize = 3;
/// As long as the longest period of a prediction, and an hour more for the clocks.
const LATELY: Duration = Duration::hours(13);

impl Engine {
    /// They are the owner's, and a worker is told what it needs. One that reads pages is better off without the rest.
    fn lists_memories(&self, scope: &Scope) -> bool {
        self.parts.memory.enabled && scope.owner && scope.kind != RunKind::Worker
    }

    /// For workers too, but only for a run that can read them.
    fn lists_skills(&self, scope: &Scope) -> bool {
        self.parts.skills.enabled && self.parts.path.may_use(scope, SKILL)
    }

    /// For those whom they are about, as memories are. They need no memory to be made, and so none to be shown.
    fn lists_forecasts(&self, scope: &Scope) -> bool {
        let evolution = &self.parts.evolution;
        evolution.enabled && evolution.dreams && scope.owner && scope.kind != RunKind::Worker
    }

    /// The memories, skills and predictions that the prompt of the run was given at its start, without its tasks. One that is
    /// no longer active is gone at once.
    pub(super) async fn known_in(&self, run: &Run, scope: &Scope) -> Result<Lists, Error> {
        let EngineParts { store, timezone, .. } = &self.parts;
        let (of_memories, of_skills) = (self.lists_memories(scope), self.lists_skills(scope));
        let of_forecasts = self.lists_forecasts(scope);
        if (of_memories || of_skills || of_forecasts) && !store.has_looked_up(run.id).await? {
            let subject = Wanted::new(self.subject(run, scope).await?);
            let memories = if of_memories { self.memories_about(&subject, run, scope).await? } else { Vec::new() };
            let skills = if of_skills { self.skills_about(&subject, run, scope).await? } else { Vec::new() };
            // Before the other one, which says that all is decided.
            if of_forecasts {
                store.expect(run.id, &self.coming_at(run.created_at).await?).await?;
            }
            store.look_up(run.id, &memories, &skills, self.parts.leave_out).await?;
        }
        let memories = if of_memories { store.shown_memories(run.id).await? } else { Vec::new() };
        let skills = if of_skills { store.shown_skills(run.id).await? } else { Vec::new() };
        // The texts stay unmarked, as they are for any memory or skill. What the run writes is another matter: it can
        // repeat one of these.
        let from_outside: Vec<i64> =
            skills.iter().filter_map(|skill| skill.current.as_ref()).filter(|of| of.outside).map(|of| of.id).collect();
        if !run.outside
            && (memories.iter().any(|memory| memory.outside) && !store.uncleared_memories(&[run.id]).await?.is_empty()
                || !from_outside.is_empty() && !store.uncleared_versions_among(&from_outside).await?.is_empty())
        {
            store.mark_outside(run.id).await?;
        }
        let (mut memories, mut skills) = (MemoryList::new(&memories), SkillList::new(skills));
        // Not only where something is missing: the runs that are compared are to differ in nothing else.
        if store.leaves_out(run.id).await? {
            if memories.is_some() || of_memories && store.has_withheld(run.id, Kind::Memory).await? {
                memories = Some(MemoryList::incomplete(memories, self.parts.path.may_use(scope, RECALL)));
            }
            if skills.is_some() || of_skills && store.has_withheld(run.id, Kind::Skill).await? {
                skills = Some(SkillList::incomplete(skills));
            }
        }
        let expected = if of_forecasts { store.expected_by(run.id).await? } else { Vec::new() };
        Ok(Lists { memories, skills, tasks: None, expected: ForecastList::new(&expected, run.created_at, timezone) })
    }

    async fn coming_at(&self, now: OffsetDateTime) -> Result<Vec<(Forecast, Date)>, Error> {
        let mut kept = self.parts.store.open_forecasts().await?;
        kept.retain(|forecast| forecast.state == ForecastState::Kept);
        let wrote = if kept.is_empty() { Vec::new() } else { self.parts.store.owner_wrote_since(now - LATELY).await? };
        Ok(coming(kept, &wrote, now, &self.parts.timezone, MOST_EXPECTED))
    }

    /// As [`Engine::expected_memories`], for a request that is made now.
    pub(super) async fn expected_forecasts(&self, scope: &Scope) -> Result<Option<ForecastList>, Error> {
        if !self.lists_forecasts(scope) {
            return Ok(None);
        }
        let now = OffsetDateTime::now_utc();
        let coming: Vec<_> = self.coming_at(now).await?.into_iter().map(|(of, day)| (of.form, day)).collect();
        Ok(ForecastList::new(&coming, now, &self.parts.timezone))
    }

    /// What the prompt has to do with: the objective of a worker, or what the user wrote last. In a run that a report has
    /// begun, that is the message before it.
    async fn subject(&self, run: &Run, scope: &Scope) -> Result<String, Error> {
        if let Some(worker) = &scope.worker {
            return Ok(worker.objective.clone());
        }
        let said = self.parts.store.last_said(run.thread_id, run.id).await?;
        Ok(said.map(|message| own_words(&message.content)).unwrap_or_default())
    }

    /// The numbers of all active memories if there is room for them. Otherwise those come first that have to do with
    /// what the user wrote last, then the newest that the owner has stated, as far as they fit. How useful each has been
    /// moves it up or down among these.
    async fn memories_about(&self, subject: &Wanted, run: &Run, scope: &Scope) -> Result<Vec<i64>, Error> {
        let EngineParts { store, memory, search, evolution, .. } = &self.parts;
        let few = self.few_memories().await?;
        if let Some(few) = &few
            && self.chosen_memories(few.clone(), scope).len() == few.len()
        {
            return Ok(few.iter().map(|memory| memory.id).collect());
        }
        let most = memory.shown.saturating_add(FURTHER);
        let mut ranked = numbers(run, search.memories_for(subject, most as usize).await);
        ranked.extend(store.newest_stated(most).await?);
        // There are places for these too, only not enough room for all.
        ranked.extend(few.iter().flatten().rev().map(|memory| memory.id));

        let mut ranked: Vec<i64> = without_repeats(ranked).collect();
        if evolution.enabled {
            let counts = store.usefulness(&ranked).await?;
            ranked = by_usefulness(ranked, &counts);
        }

        let guesses = store.unproved_dreams(&ranked).await?;
        let mut choice = Choice::of_memories(memory.shown, self.room(scope, PART_OF_CONTEXT));
        for id in ranked {
            if choice.is_over() {
                break;
            }
            if let Some(memory) = store.memory(id).await?.filter(|memory| memory.state == MemoryState::Active) {
                let is_guess = guesses.contains(&id);
                let has_room =
                    choice.chosen.iter().filter(|memory| guesses.contains(&memory.id)).count() < MOST_GUESSES;
                if !is_guess || has_room {
                    choice.offer(memory);
                }
            }
        }
        Ok(choice.chosen.iter().map(|memory| memory.id).collect())
    }

    /// As [`Engine::memories_about`]. What the owner has written stands in for what the owner has stated.
    async fn skills_about(&self, subject: &Wanted, run: &Run, scope: &Scope) -> Result<Vec<i64>, Error> {
        let EngineParts { store, skills, search, .. } = &self.parts;
        let few = self.few_skills().await?;
        if let Some(few) = &few
            && self.chosen_skills(few.clone(), scope).len() == few.len()
        {
            return Ok(few.iter().map(|skill| skill.id).collect());
        }
        let most = skills.shown.saturating_add(FURTHER);
        let mut ranked = numbers(run, search.skills_for(subject, most as usize).await);
        ranked.extend(store.newest_skills_of_owner(most).await?);
        ranked.extend(few.iter().flatten().map(|skill| skill.id));

        let mut choice = Choice::of_skills(skills.shown, self.room(scope, PART_FOR_SKILLS));
        for id in without_repeats(ranked) {
            if choice.is_over() {
                break;
            }
            let usable = |skill: &Skill| skill.is_active() && skill.current.is_some();
            if let Some(skill) = store.skill_with_id(id).await?.filter(usable) {
                choice.offer(skill);
            }
        }
        Ok(choice.chosen.iter().map(|skill| skill.id).collect())
    }

    /// In tokens.
    fn room(&self, scope: &Scope, part: u32) -> u32 {
        self.answering(scope).primary().context_size / part
    }

    fn chosen_memories(&self, memories: Vec<Memory>, scope: &Scope) -> Vec<Memory> {
        Choice::of_memories(self.parts.memory.shown, self.room(scope, PART_OF_CONTEXT)).among(memories)
    }

    fn chosen_skills(&self, skills: Vec<Skill>, scope: &Scope) -> Vec<Skill> {
        Choice::of_skills(self.parts.skills.shown, self.room(scope, PART_FOR_SKILLS)).among(skills)
    }

    /// All active ones, but only the newest guesses, if there are no more than are shown, the oldest first, so that a new one
    /// leaves the text before it as it was.
    async fn few_memories(&self) -> Result<Option<Vec<Memory>>, Error> {
        let most = self.parts.memory.shown;
        if most == 0 {
            return Ok(Some(Vec::new()));
        }
        let mut active = self.newest_memories(most.saturating_add(1)).await?;
        if active.len() > most as usize {
            return Ok(None);
        }
        let ids: Vec<i64> = active.iter().map(|memory| memory.id).collect();
        let guesses = self.parts.store.unproved_dreams(&ids).await?;
        let mut left = MOST_GUESSES;
        active.retain(|memory| {
            let fits = !guesses.contains(&memory.id) || left > 0;
            if guesses.contains(&memory.id) {
                left = left.saturating_sub(1);
            }
            fits
        });
        active.reverse();
        Ok(Some(active))
    }

    /// All that can be read if there are no more than are listed.
    async fn few_skills(&self) -> Result<Option<Vec<Skill>>, Error> {
        let most = self.parts.skills.shown;
        if most == 0 {
            return Ok(Some(Vec::new()));
        }
        let usable = self.first_skills(most.saturating_add(1)).await?;
        Ok(Some(usable).filter(|usable| usable.len() <= most as usize))
    }

    async fn newest_memories(&self, limit: u32) -> Result<Vec<Memory>, Error> {
        let filter = MemoryFilter { state: Some(MemoryState::Active), source: None, before: None, limit };
        self.parts.store.memories(&filter).await
    }

    /// By name.
    async fn first_skills(&self, limit: u32) -> Result<Vec<Skill>, Error> {
        self.parts.store.skills(&SkillFilter { state: None, usable: true, limit: Some(limit) }).await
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
        if expected.is_empty() {
            expected = self.newest_memories(self.parts.memory.shown).await?;
        }
        let list = MemoryList::new(&self.chosen_memories(expected, scope));
        let is_hinted = self.parts.leave_out.is_on();
        Ok(list.map(|list| {
            if is_hinted { MemoryList::incomplete(Some(list), self.parts.path.may_use(scope, RECALL)) } else { list }
        }))
    }

    /// As [`Engine::expected_memories`].
    pub(super) async fn expected_skills(&self, scope: &Scope, thread: i64) -> Result<Option<SkillList>, Error> {
        if !self.lists_skills(scope) {
            return Ok(None);
        }
        let store = &self.parts.store;
        let mut expected = self.few_skills().await?.unwrap_or_default();
        if expected.is_empty()
            && let Some(run) = store.last_looked_up(thread).await?
        {
            expected = store.shown_skills(run).await?;
        }
        if expected.is_empty() {
            expected = self.first_skills(self.parts.skills.shown).await?;
        }
        let list = SkillList::new(self.chosen_skills(expected, scope));
        let is_hinted = self.parts.leave_out.is_on();
        Ok(list.map(|list| if is_hinted { SkillList::incomplete(Some(list)) } else { list }))
    }
}

/// None after a failed search: an answer without them is better than none.
fn numbers(run: &Run, found: Result<Vec<Found>, Error>) -> Vec<i64> {
    match found {
        Ok(found) => found.into_iter().map(|found| found.item).collect(),
        Err(error) => {
            tracing::error!(run = run.id, ?error, "what a prompt is to be given could not be searched");
            Vec::new()
        }
    }
}

fn without_repeats(ranked: Vec<i64>) -> impl Iterator<Item = i64> {
    let mut seen = HashSet::new();
    ranked.into_iter().filter(move |id| seen.insert(*id))
}

/// The best first. One that has never been used stands where it was among the others of its kind.
fn by_usefulness(ranked: Vec<i64>, counts: &HashMap<i64, Counts>) -> Vec<i64> {
    let score = |(id, rank): (i64, u32)| {
        let Counts { good, bad } = counts.get(&id).copied().unwrap_or_default();
        let usefulness = (good + 1.0) / (good + bad + 2.0);
        (id, (0.5 + usefulness) / (RANK_OFFSET + f64::from(rank)))
    };
    let mut scored: Vec<(i64, f64)> = ranked.into_iter().zip(1..).map(score).collect();
    scored.sort_by(|(_, one), (_, other)| other.total_cmp(one));
    scored.into_iter().map(|(id, _)| id).collect()
}

/// Memories or skills in the order in which they are offered. One that is too long for the room that is left is passed
/// over.
struct Choice<T> {
    chosen: Vec<T>,
    most: usize,
    /// In bytes, as three of them are taken for a token.
    left: usize,
    /// As the prompt has it, with its line break.
    line: fn(&T) -> String,
    /// How long a line is at least.
    shortest: usize,
}

impl Choice<Memory> {
    fn of_memories(most: u32, room: u32) -> Self {
        Self::new(most, room, MemoryList::HEADING, MemoryList::line, MemoryList::BEFORE.len() + FEWEST_CHARS)
    }
}

impl Choice<Skill> {
    fn of_skills(most: u32, room: u32) -> Self {
        Self::new(most, room, SkillList::HEADING, SkillList::line, SkillList::SHORTEST)
    }
}

impl<T> Choice<T> {
    fn new(most: u32, room: u32, heading: &str, line: fn(&T) -> String, shortest: usize) -> Self {
        let left = (room as usize * 3).saturating_sub(heading.len());
        Self { chosen: Vec::new(), most: most as usize, left, line, shortest }
    }

    fn among(mut self, offered: Vec<T>) -> Vec<T> {
        offered.into_iter().for_each(|item| self.offer(item));
        self.chosen
    }

    fn is_full(&self) -> bool {
        self.chosen.len() >= self.most
    }

    /// Nor is there room for the shortest one. One that is offered all the same is still looked at, because without its
    /// hidden characters it can be shorter.
    fn is_over(&self) -> bool {
        self.is_full() || self.left < self.shortest
    }

    fn offer(&mut self, item: T) {
        let length = (self.line)(&item).len();
        if !self.is_full() && length <= self.left {
            self.left -= length;
            self.chosen.push(item);
        }
    }
}

#[cfg(test)]
mod tests {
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
            let mut choice = Choice::of_memories(9, 1_000);
            choice.left = MemoryList::line(&memory(50)).len() + left;
            assert!(!choice.is_over());
            choice.offer(memory(50));
            choice.is_over()
        };
        let shortest = MemoryList::line(&memory(10)).len();
        assert!(!after(shortest));
        assert!(after(shortest - 1));
    }
}
