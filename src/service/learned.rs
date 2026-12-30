//! Memories, skills and the index of both.

use oc_kit::OcError;
use oc_kit::identity::users::User;
use time::{Duration, OffsetDateTime};

use super::{Service, ServiceParts, counted, unprocessable};
use crate::error::Error;
use crate::memory::{embed, librarian, valid};
use crate::store::changes::{Area, Change, Kind, MergedInto, Undone};
use crate::store::harvests::Unread;
use crate::store::index::{IndexStatus, MessageFilter};
use crate::store::memories::{Added, FoundIn, Memory, MemoryFilter, MemoryState, NewMemory, Source, Waiting};
use crate::store::shown::Given;
use crate::store::skills::{AddedVersion, NewVersion, Reader, Skill, SkillFilter, SkillVersion, Versioned, WhyItWaits};
use crate::tools::memory::FoundMessage;
use crate::tools::path::flat;

const NO_MEMORY: &str = "Memory and skills are off in the configuration.";
const MEMORY_OFF: &str = "Memory is off in the configuration, so nothing was saved.";
const SKILLS_OFF: &str = "Skills are off in the configuration, so nothing was saved.";
/// How many memories one request gives.
pub const MEMORY_PAGE: u32 = 20;
/// How many changes one request gives.
pub const CHANGE_PAGE: u32 = 20;
/// For so long the owner is told what could not be read.
const LONGEST_UNREAD: Duration = Duration::days(30);
const MOST_FOUND: usize = 50;
const MOST_MESSAGES: usize = 20;
const MOST_READERS: u32 = 20;

/// Which memories are asked for.
#[derive(Debug, Clone, Default)]
pub struct MemoryQuery {
    /// What to look for. Active ones are searched by words and by meaning, and the best come first. Others are found
    /// only if they have all of the words, and the newest come first, as without words.
    pub text: String,
    /// Nothing for all of them.
    pub state: Option<MemoryState>,
    pub source: Option<Source>,
    /// Only those that are older than this one. A search for active ones has no older ones.
    pub before: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct MemoryDetail {
    pub memory: Memory,
    /// Where the harvest has found it, if it has no quotation.
    pub found_in: Option<FoundIn>,
    /// Those whose place it has taken, by an edit or a merge.
    pub instead_of: Vec<Memory>,
    /// The merge that has put it there. Undoing that brings them back.
    pub merge: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct SavedMemory {
    pub memory: Memory,
    /// It was there before.
    pub is_known: bool,
    /// The memory that was edited, when this one has taken its place.
    pub instead_of: Option<i64>,
    /// Nothing when nothing has changed.
    pub change: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryAction {
    Approve,
    Reject,
    Delete,
    /// Of a deleted or a rejected one.
    Restore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillAction {
    Delete,
    Restore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionAction {
    /// Of an approved one.
    Use,
    Approve {
        /// The version that it was compared with, or 0 when none was in use. Another one that is in use by now is a
        /// conflict.
        in_use: Option<u32>,
    },
    Reject,
}

/// A version that the owner is to decide about.
#[derive(Debug, Clone)]
pub struct WaitingVersion {
    pub of: Versioned,
    pub why: WhyItWaits,
    /// The confirmed runs that a draft was made of.
    pub made_of: Vec<i64>,
}

/// A change with what it was about, as that is now.
#[derive(Debug, Clone)]
pub struct Logged {
    pub change: Change,
    pub items: Vec<Touched>,
    /// The later change that has to be undone before this one.
    pub later: Option<i64>,
    pub merge: Option<MergeBehind>,
}

/// The merge by which a memory that a change has taken out of use had taken the place of others.
/// [`Service::undo_with_merge`] undoes both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeBehind {
    pub change: i64,
    pub memory: i64,
    /// The others, which are not in use either.
    pub instead_of: Vec<i64>,
}

#[derive(Debug, Clone)]
pub enum Touched {
    Memory(Memory),
    Skill(Skill),
    /// With the name of its skill.
    Version(String, SkillVersion),
}

impl Service {
    /// Why a request to the embeddings endpoint has failed, if one did since the start.
    pub(crate) fn embeddings_failure(&self) -> Option<String> {
        self.parts.embedder.as_ref().and_then(|embedder| embedder.failure().map(str::to_owned))
    }

    /// Nothing when memory and skills are off.
    pub(super) async fn index_status(&self) -> Result<Option<IndexStatus>, Error> {
        let ServiceParts { store, settings, embedder, .. } = &*self.parts;
        let kinds = librarian::kinds(settings);
        if kinds.is_empty() {
            return Ok(None);
        }
        let model = embedder.as_ref().map(|embedder| embedder.model());
        store.index_status(settings.owner.trim(), &kinds, model).await.map(Some)
    }

    pub(super) async fn memory_command(&self) -> Result<String, Error> {
        let embedder = &self.parts.embedder;
        let Some(status) = self.index_status().await? else { return Ok(NO_MEMORY.to_owned()) };
        let count = |count: Option<u32>| count.map_or_else(|| "off".to_owned(), |count| count.to_string());
        let by_meaning = match embedder {
            None => "off, because app.memory.embeddings is not set".to_owned(),
            Some(embedder) => match embedder.query("test").await {
                Ok(_) => "works".to_owned(),
                Err(error) => format!("does not work. {}", embed::sentence(&error)),
            },
        };
        let mut lines = vec![
            format!("Memories: {}", count(status.memories)),
            format!("Skills: {}", count(status.skills)),
            format!("Waiting for your approval: {}", status.waiting),
            format!("Search by meaning: {by_meaning}"),
        ];
        if status.missing_vectors > 0 {
            lines.push(format!("Without a vector yet: {}", status.missing_vectors));
        }
        if status.messages > 0 {
            lines.push(format!("Messages still to be indexed: {}", status.messages));
        }
        Ok(lines.join("\n"))
    }

    pub(super) async fn rebuild_index(&self) -> Result<String, Error> {
        if librarian::kinds(&self.parts.settings).is_empty() {
            return Ok(NO_MEMORY.to_owned());
        }
        self.parts.store.reset_index().await?;
        let status = self.index_status().await;
        // Also when that has failed, because the index is empty by now.
        if let Some(librarian) = self.librarian.get() {
            librarian.start_over();
        }
        let to_do: Vec<String> = status?
            .into_iter()
            .flat_map(|status| [(status.messages, "message", "to read"), (status.missing_vectors, "vector", "to make")])
            .filter(|(count, ..)| *count > 0)
            .map(|(count, what, to_do)| format!("{} {to_do}", counted(count, what)))
            .collect();
        Ok(if to_do.is_empty() {
            "The index is rebuilt.".to_owned()
        } else {
            format!("The index is being rebuilt, with {}. Until then searches find less.", to_do.join(" and "))
        })
    }

    /// What the navigation says of memories and skills. One small query.
    pub async fn waiting(&self, user: &User) -> Result<Waiting, Error> {
        self.check_owner(user)?;
        self.parts.store.waiting().await
    }

    /// At most [`MEMORY_PAGE`], or 50 that a search for active ones has found, and whether there are older ones.
    pub async fn memories(&self, user: &User, query: &MemoryQuery) -> Result<(Vec<MemoryDetail>, bool), Error> {
        self.check_owner(user)?;
        let store = &self.parts.store;
        let words: Vec<&str> = query.text.split_whitespace().collect();
        let MemoryQuery { state, source, before, .. } = *query;
        if !words.is_empty() && state == Some(MemoryState::Active) {
            let mut memories = Vec::new();
            for found in self.parts.engine.toolbox().search().memories(&query.text, MOST_FOUND).await? {
                let fits = |memory: &Memory| {
                    memory.state == MemoryState::Active && source.is_none_or(|source| memory.source == source)
                };
                memories.extend(store.memory(found.item).await?.filter(fits));
            }
            return Ok((self.with_origins(memories).await?, false));
        }
        let filter = MemoryFilter { state, source, before, limit: MEMORY_PAGE + 1 };
        let mut memories = store.memories_with(&words, &filter).await?;
        let older = memories.len() > MEMORY_PAGE as usize;
        memories.truncate(MEMORY_PAGE as usize);
        Ok((self.with_origins(memories).await?, older))
    }

    async fn with_origins(&self, memories: Vec<Memory>) -> Result<Vec<MemoryDetail>, Error> {
        let ids: Vec<i64> = memories.iter().map(|memory| memory.id).collect();
        let (gone, merges) = (self.parts.store.replaced_by(&ids).await?, self.parts.store.merges_into(&ids).await?);
        let found_in = self.parts.store.found_in(&ids).await?;
        let detail = |memory: Memory| MemoryDetail {
            found_in: found_in.iter().find(|place| place.memory == memory.id).cloned(),
            instead_of: gone.iter().filter(|gone| gone.replaced_by == Some(memory.id)).cloned().collect(),
            merge: merges.iter().find(|merge| merge.memory == memory.id).map(|merge| merge.change),
            memory,
        };
        Ok(memories.into_iter().map(detail).collect())
    }

    /// Whatever its state is.
    pub async fn memory(&self, user: &User, id: i64) -> Result<Memory, Error> {
        self.check_owner(user)?;
        self.parts.store.memory(id).await?.ok_or(Error::Kit(OcError::NotFound))
    }

    /// Earlier messages of the owner, the best match first, and how many cannot be found yet.
    pub async fn find_messages(&self, user: &User, text: &str) -> Result<(Vec<FoundMessage>, u32), Error> {
        self.check_owner(user)?;
        let (toolbox, all) = (self.parts.engine.toolbox(), MessageFilter::default());
        let found = toolbox.find_messages(text, MOST_MESSAGES, all, flat).await?;
        // With memory off, none will be indexed.
        let is_on = self.parts.settings.memory.enabled;
        Ok((found, if is_on { toolbox.search().missing_messages(all).await? } else { 0 }))
    }

    /// Refused with a sentence when the text is no memory.
    pub async fn add_memory(&self, user: &User, text: &str) -> Result<SavedMemory, Error> {
        self.check_owner(user)?;
        check_on(self.parts.settings.memory.enabled, MEMORY_OFF)?;
        let new = NewMemory {
            content: self.fit_for_memory(text)?,
            source: Source::Owner,
            stated: true,
            outside: false,
            quote: None,
            asked: None,
        };
        let (store, now) = (&self.parts.store, OffsetDateTime::now_utc());
        let before = store.newest_change().await?;
        self.saved(store.add_memory(new, now).await?, before).await
    }

    /// Puts the text in the place of the memory.
    pub async fn edit_memory(&self, user: &User, id: i64, text: &str) -> Result<SavedMemory, Error> {
        self.memory(user, id).await?;
        check_on(self.parts.settings.memory.enabled, MEMORY_OFF)?;
        let (store, now) = (&self.parts.store, OffsetDateTime::now_utc());
        let content = self.fit_for_memory(text)?;
        let before = store.newest_change().await?;
        let Some(added) = store.edit_memory(id, &content, now).await? else {
            return Err(nothing_done(&state_of(&self.memory(user, id).await?)));
        };
        let saved = self.saved(added, before).await?;
        // When another one says the text already, only the edited one may have changed.
        let change = match saved.change {
            None => store.changed_after(Kind::Memory, id, before).await?,
            change => change,
        };
        let instead_of = Some(id).filter(|id| *id != saved.memory.id);
        Ok(SavedMemory { change, instead_of, ..saved })
    }

    fn fit_for_memory(&self, text: &str) -> Result<String, Error> {
        valid::memory(&self.parts.redactor.clean_hidden(text)).map_err(|sentence| unprocessable(sentence.to_owned()))
    }

    async fn saved(&self, added: Added, before: i64) -> Result<SavedMemory, Error> {
        let (memory, is_known) = match added {
            Added::New(memory) => (memory, false),
            Added::Known(memory) => (memory, true),
        };
        let change = self.parts.store.changed_after(Kind::Memory, memory.id, before).await?;
        Ok(SavedMemory { memory, is_known, instead_of: None, change })
    }

    /// Gives the change. A conflict when the memory is not in a state for that.
    pub async fn memory_action(&self, user: &User, id: i64, action: MemoryAction) -> Result<i64, Error> {
        self.memory(user, id).await?;
        let store = &self.parts.store;
        let before = store.newest_change().await?;
        let done = match action {
            MemoryAction::Approve => store.approve_memory(id).await?,
            MemoryAction::Reject => store.reject_memory(id).await?,
            MemoryAction::Delete => store.delete_memory(id).await?,
            MemoryAction::Restore => store.restore_memory(id).await?,
        };
        if !done {
            return Err(nothing_done(&match action {
                MemoryAction::Approve | MemoryAction::Reject => decided(&format!("Memory {id}")),
                MemoryAction::Delete | MemoryAction::Restore => state_of(&self.memory(user, id).await?),
            }));
        }
        self.change_made(Kind::Memory, id, before).await
    }

    async fn change_made(&self, kind: Kind, item: i64, before: i64) -> Result<i64, Error> {
        self.parts.store.changed_after(kind, item, before).await?.ok_or(Error::Impossible)
    }

    /// The stretches of the owner's conversations that could not be read for facts in the last 30 days.
    pub async fn unread(&self, user: &User) -> Result<Option<Unread>, Error> {
        self.check_owner(user)?;
        let ServiceParts { store, settings, .. } = &*self.parts;
        let harvests = settings.memory.enabled && settings.memory.harvest;
        let unread = store.unread_stretches(settings.owner.trim(), OffsetDateTime::now_utc() - LONGEST_UNREAD).await?;
        Ok(unread.map(|unread| Unread { again: if harvests { unread.again } else { 0 }, ..unread }))
    }

    /// Has those of [`Service::unread`] tried again for which that is possible.
    pub async fn read_again(&self, user: &User) -> Result<(), Error> {
        self.check_owner(user)?;
        self.parts.store.read_again(self.parts.settings.owner.trim()).await
    }

    /// At most [`CHANGE_PAGE`] that are older than the change `before`, the newest first, and whether there are older
    /// ones. Without an area, those of both.
    pub async fn changes(
        &self,
        user: &User,
        area: Option<Area>,
        before: Option<i64>,
    ) -> Result<(Vec<Logged>, bool), Error> {
        self.check_owner(user)?;
        let (store, limit) = (&self.parts.store, CHANGE_PAGE + 1);
        let mut changes = match area {
            Some(area) => store.changes_in(area, limit, before).await?,
            None => store.changes(limit, before).await?,
        };
        let older = changes.len() > CHANGE_PAGE as usize;
        changes.truncate(CHANGE_PAGE as usize);
        let mut logged = Vec::with_capacity(changes.len());
        let ids: Vec<i64> = changes.iter().map(|change| change.id).collect();
        let later = store.later_changes(&ids).await?;
        for change in changes {
            let later = later.get(&change.id).copied();
            logged.push(self.logged(change, later).await?);
        }
        Ok((logged, older))
    }

    pub async fn change(&self, user: &User, id: i64) -> Result<Logged, Error> {
        self.check_owner(user)?;
        let change = self.parts.store.change(id).await?.ok_or(Error::Kit(OcError::NotFound))?;
        let later = self.parts.store.later_changes(&[id]).await?.remove(&id);
        self.logged(change, later).await
    }

    async fn logged(&self, change: Change, later: Option<i64>) -> Result<Logged, Error> {
        let store = &self.parts.store;
        let mut items = Vec::with_capacity(change.items.len());
        for changed in &change.items {
            items.push(match changed.kind {
                Kind::Memory => Touched::Memory(store.memory(changed.item).await?.ok_or(Error::Impossible)?),
                Kind::Skill => Touched::Skill(store.skill_with_id(changed.item).await?.ok_or(Error::Impossible)?),
                Kind::Version => {
                    let version = store.version(changed.item).await?.ok_or(Error::Impossible)?;
                    let skill = store.skill_with_id(version.skill_id).await?.ok_or(Error::Impossible)?;
                    Touched::Version(skill.name, version)
                }
            });
        }
        let behind = if change.undone_by.is_none() { store.merge_behind(change.id).await? } else { None };
        let merge = match behind {
            Some(MergedInto { change, memory }) => {
                let items = store.change(change).await?.map(|merge| merge.items).unwrap_or_default();
                let others = items.into_iter().map(|changed| changed.item).filter(|item| *item != memory);
                Some(MergeBehind { change, memory, instead_of: others.collect() })
            }
            None => None,
        };
        Ok(Logged { change, items, later, merge })
    }

    /// Undoes a change of a memory or a skill.
    pub async fn undo(&self, user: &User, change: i64) -> Result<Undone, Error> {
        self.change(user, change).await?;
        self.parts.store.undo(change, OffsetDateTime::now_utc()).await
    }

    /// Undoes the change and the merge that [`Logged::merge`] names, or neither.
    pub async fn undo_with_merge(&self, user: &User, change: i64) -> Result<Undone, Error> {
        self.change(user, change).await?;
        let undone = self.parts.store.undo_with_merge(change, OffsetDateTime::now_utc()).await?;
        undone.ok_or(Error::Kit(OcError::NotFound))
    }

    /// By name, the deleted ones too.
    pub async fn skills(&self, user: &User) -> Result<Vec<Skill>, Error> {
        self.check_owner(user)?;
        self.parts.store.skills(&SkillFilter::default()).await
    }

    /// Whatever its state is. Names are the same whatever their case.
    pub async fn skill(&self, user: &User, name: &str) -> Result<Skill, Error> {
        self.check_owner(user)?;
        self.parts.store.skill(name).await?.ok_or(Error::Kit(OcError::NotFound))
    }

    /// The newest first.
    pub async fn versions(&self, user: &User, skill: &Skill) -> Result<Vec<SkillVersion>, Error> {
        self.check_owner(user)?;
        self.parts.store.versions(skill.id).await
    }

    /// Those of an active skill that the owner is to decide about, the newest first.
    pub async fn waiting_versions(&self, user: &User, skill: &Skill) -> Result<Vec<WaitingVersion>, Error> {
        self.check_owner(user)?;
        let store = &self.parts.store;
        let mut waiting = Vec::new();
        if !skill.is_active() || skill.waiting == 0 {
            return Ok(waiting);
        }
        for version in store.versions(skill.id).await?.into_iter().filter(SkillVersion::waits) {
            let made_of = store.drafted_from(version.id).await?;
            let of = Versioned { skill: skill.clone(), version };
            waiting.push(WaitingVersion { why: store.why_it_waits(&of).await?, of, made_of });
        }
        Ok(waiting)
    }

    /// The last runs that have read the skill.
    pub async fn readers(&self, user: &User, skill: &Skill) -> Result<Vec<Reader>, Error> {
        self.check_owner(user)?;
        self.parts.store.readers(skill.id, MOST_READERS).await
    }

    /// Gives it with the change, or without one when it is there with this very text. Refused with a sentence when the
    /// texts are no skill, or when another one has this name.
    pub async fn add_skill(
        &self,
        user: &User,
        name: &str,
        summary: &str,
        documentation: &str,
    ) -> Result<(Skill, Option<i64>), Error> {
        self.check_owner(user)?;
        check_on(self.parts.settings.skills.enabled, SKILLS_OFF)?;
        let new = self.fit_for_skill(name, summary, documentation)?;
        if let Some(skill) = self.parts.store.skill(&new.name).await?.filter(Skill::is_active) {
            let is_same = |version: &SkillVersion| {
                version.documentation == new.documentation
                    && new.summary.as_ref().is_none_or(|summary| version.summary == *summary)
            };
            if skill.current.as_ref().is_some_and(is_same) {
                return Ok((skill, None));
            }
            let name = skill.name;
            return Err(unprocessable(format!(
                "There is a skill {name} already. Change that one, or choose another name."
            )));
        }
        self.save_skill(new).await
    }

    /// Adds a version, which is in use at once. Without a change when nothing is new in it.
    pub async fn edit_skill(
        &self,
        user: &User,
        name: &str,
        summary: &str,
        documentation: &str,
    ) -> Result<(Skill, Option<i64>), Error> {
        let skill = self.skill(user, name).await?;
        check_on(self.parts.settings.skills.enabled, SKILLS_OFF)?;
        if !skill.is_active() {
            return Err(nothing_done(&format!("The skill {} is deleted", skill.name)));
        }
        self.save_skill(self.fit_for_skill(&skill.name, summary, documentation)?).await
    }

    fn fit_for_skill(&self, name: &str, summary: &str, documentation: &str) -> Result<NewVersion, Error> {
        let [name, summary, documentation] =
            [name, summary, documentation].map(|text| self.parts.redactor.clean_hidden(text));
        let text =
            valid::skill(&name, &summary, &documentation).map_err(|sentence| unprocessable(sentence.to_owned()))?;
        Ok(NewVersion {
            name: text.name,
            summary: text.summary,
            documentation: text.documentation,
            source: Source::Owner,
            outside: false,
            asked: None,
        })
    }

    async fn save_skill(&self, new: NewVersion) -> Result<(Skill, Option<i64>), Error> {
        let store = &self.parts.store;
        let before = store.newest_change().await?;
        let (AddedVersion::New(added) | AddedVersion::Known(added)) =
            store.add_version(new, OffsetDateTime::now_utc()).await?;
        let change = store.changed_after(Kind::Version, added.version.id, before).await?;
        Ok((added.skill, change))
    }

    /// As [`Service::memory_action`].
    pub async fn skill_action(&self, user: &User, name: &str, action: SkillAction) -> Result<i64, Error> {
        let skill = self.skill(user, name).await?;
        let store = &self.parts.store;
        let before = store.newest_change().await?;
        let done = match action {
            SkillAction::Delete => store.delete_skill(skill.id).await?,
            SkillAction::Restore => store.restore_skill(skill.id).await?,
        };
        if !done {
            let skill = self.skill(user, name).await?;
            return Err(nothing_done(&match action {
                SkillAction::Delete => format!("The skill {} is deleted already", skill.name),
                SkillAction::Restore if skill.is_active() => format!("The skill {} is not deleted", skill.name),
                SkillAction::Restore => format!("All versions of {} are rejected", skill.name),
            }));
        }
        self.change_made(Kind::Skill, skill.id, before).await
    }

    /// As [`Service::memory_action`], for a version by its number within the skill.
    pub async fn version_action(
        &self,
        user: &User,
        name: &str,
        number: u32,
        action: VersionAction,
    ) -> Result<i64, Error> {
        let skill = self.skill(user, name).await?;
        let store = &self.parts.store;
        let versions = store.versions(skill.id).await?;
        let version = versions.iter().find(|version| version.version == number);
        let version = version.ok_or(Error::Kit(OcError::NotFound))?.id;
        let before = store.newest_change().await?;
        let (done, kind, item) = match action {
            VersionAction::Use => (store.choose_version(skill.id, number).await?, Kind::Skill, skill.id),
            VersionAction::Approve { in_use } => {
                (store.approve_version_over(version, in_use).await?, Kind::Version, version)
            }
            VersionAction::Reject => (store.reject_version(version).await?, Kind::Version, version),
        };
        if !done {
            let skill = self.skill(user, name).await?;
            let version = format!("Version {number} of {}", skill.name);
            let is_in_use = skill.current.as_ref().is_some_and(|current| current.version == number);
            return Err(nothing_done(&match action {
                VersionAction::Reject => decided(&version),
                _ if !skill.is_active() => format!("The skill {} is deleted", skill.name),
                VersionAction::Approve { .. } => decided(&version),
                VersionAction::Use if is_in_use => format!("{version} is in use already"),
                VersionAction::Use => format!("{version} is not approved"),
            }));
        }
        self.change_made(kind, item, before).await
    }

    /// What the prompt of the run was given of memories and skills.
    pub async fn given_to(&self, user: &User, run: i64) -> Result<Given, Error> {
        self.check_owner(user)?;
        self.parts.store.owned_run(user.id, run).await?;
        self.parts.store.given_to(run).await
    }
}

/// What nobody will read is not saved.
fn check_on(is_on: bool, sentence: &str) -> Result<(), Error> {
    if is_on { Ok(()) } else { Err(OcError::Conflict(sentence.to_owned()).into()) }
}

fn nothing_done(why: &str) -> Error {
    OcError::Conflict(format!("{why}, so nothing was done.")).into()
}

fn decided(name: &str) -> String {
    format!("{name} does not wait for approval any more")
}

fn state_of(Memory { id, state, .. }: &Memory) -> String {
    match state {
        MemoryState::Waiting => format!("Memory {id} still waits for approval"),
        MemoryState::Active => format!("Memory {id} is in use already"),
        MemoryState::Replaced => format!("Another memory has taken the place of memory {id}"),
        MemoryState::Rejected => format!("Memory {id} is rejected already"),
        MemoryState::Deleted => format!("Memory {id} is deleted already"),
    }
}
