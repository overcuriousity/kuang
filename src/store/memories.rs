//! Memories. The text of one never changes: an edit adds another one. The owner alone has any.

use oc_kit::OcError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{OffsetDateTime, UtcOffset};
use utoipa::ToSchema;

pub use super::AskedBy as Asked;
pub use super::changes::Source;
use super::changes::{Changed, Kind, NewChange, What, before_last, record};
use super::decisions::{self, About, Judged};
use super::harvests::again_at;
use super::index::{Indexed, drop_words, set_words};
use super::pairs::set_asked;
use super::{Store, lineage, origins, purged, runs, shown};
use crate::error::Error;
use crate::memory::valid::{purged_sameness, sameness, telling};

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum MemoryState {
    /// For the owner's approval, from before an update: no memory is made like this any more. No prompt has it.
    Waiting,
    Active,
    /// By an edit, a merge, or the same text that did not have to wait.
    Replaced,
    Rejected,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Memory {
    pub id: i64,
    pub content: String,
    pub state: MemoryState,
    pub source: Source,
    /// The owner has said or written it.
    pub stated: bool,
    /// It was written with content from outside in view.
    pub outside: bool,
    pub replaced_by: Option<i64>,
    /// That has saved it, or in which the owner said what the harvest has made it of.
    pub run_id: Option<i64>,
    /// The owner's own words for it.
    pub quote: Option<String>,
    pub created_at: OffsetDateTime,
}

/// The content is redacted, and has passed [`crate::memory::valid::memory`].
#[derive(Debug, Clone)]
pub struct NewMemory {
    pub content: String,
    pub source: Source,
    /// Only with a quotation that was found, or when the owner has written it.
    pub stated: bool,
    pub outside: bool,
    pub quote: Option<String>,
    /// The call that saves it, if one does.
    pub asked: Option<Asked>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Added {
    /// Also when the same call comes again, and then as the memory is now.
    New(Memory),
    /// This one says it already. Something automatic is also given one that is no longer used,
    /// because it must not bring that back.
    Known(Memory),
}

impl Added {
    /// What an answer about it is saved with.
    pub(super) fn about(&self) -> About {
        match self {
            Self::New(memory) => About::Memory(Some(memory.id)),
            Self::Known(_) => About::Memory(None),
        }
    }
}

/// The conversation in which the harvest has found a memory, which has no quotation that would show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundIn {
    pub memory: i64,
    pub run: i64,
    pub thread: i64,
    pub thread_name: String,
}

#[derive(Debug, Clone)]
pub struct MemoryFilter {
    pub state: Option<MemoryState>,
    pub source: Option<Source>,
    /// Only those that are older than this one.
    pub before: Option<i64>,
    pub limit: u32,
}

/// Whether there is anything to be looked at.
#[derive(Debug, Clone, Copy)]
pub struct Learned {
    pub memories: bool,
    pub skills: bool,
}

/// What a change can change of a memory. Saved as JSON in the log, so a change of its form needs a migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Standing {
    state: MemoryState,
    stated: bool,
    replaced_by: Option<i64>,
}

/// How what one memory says relates to what another one says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Relation {
    Different,
    FirstSaysAll,
    SecondSaysAll,
    /// This text says all of both. It is redacted, and has passed [`crate::memory::valid::memory`].
    BothNeeded(String),
    /// Both cannot be true now.
    Contradict,
}

/// What a judge has said about two memories, and which it was told is the first and which the second.
pub(crate) type JudgedPair<'a> = (&'a Judged, (i64, i64));

/// A memory beside the one that is nearest to it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Beside {
    pub(crate) memory: i64,
    pub(crate) nearest: i64,
    /// It is the nearest one of that too, which then has nothing else to be compared with.
    pub(crate) is_mutual: bool,
}

impl Beside {
    /// Those that need not be compared again once there is an answer.
    pub(crate) fn compared(&self) -> Vec<i64> {
        if self.is_mutual { vec![self.memory, self.nearest] } else { vec![self.memory] }
    }
}

impl Store {
    /// Refused when it is said to be stated with content from outside in view, but quotes nobody.
    pub async fn add_memory(&self, memory: NewMemory, now: OffsetDateTime) -> Result<Added, Error> {
        self.add_judged_memory(memory, None, now).await
    }

    /// As [`Store::add_memory`], with what a judge has said about it before.
    pub async fn add_judged_memory(
        &self,
        memory: NewMemory,
        judged: Option<&Judged>,
        now: OffsetDateTime,
    ) -> Result<Added, Error> {
        self.add_memory_by(memory.source, memory, judged, now).await
    }

    /// As [`Store::add_memory`], for a call that the owner has approved. The change is the owner's then, which clears the
    /// memory.
    pub(crate) async fn add_approved_memory(&self, memory: NewMemory, now: OffsetDateTime) -> Result<Added, Error> {
        self.add_memory_by(Source::Owner, memory, None, now).await
    }

    async fn add_memory_by(
        &self,
        by: Source,
        memory: NewMemory,
        judged: Option<&Judged>,
        now: OffsetDateTime,
    ) -> Result<Added, Error> {
        if memory.stated && memory.outside && memory.quote.is_none() {
            return Err(Error::Impossible);
        }
        let mut tx = self.write().await?;
        if let Some(asked) = &memory.asked
            && let Some(before) = saved_by(&mut tx, asked.run, asked.message, &asked.call).await?
        {
            return Ok(Added::New(before));
        }
        let run = memory.asked.as_ref().map(|asked| asked.run);
        if let Some(run) = run.filter(|_| by != Source::Owner) {
            origins::check_learnable(&mut tx, run, memory.outside && !memory.stated).await?;
        }
        let is_cleared = memory.outside && judged.is_some_and(Judged::clears);
        let added = add(&mut tx, by, memory, None, run, now).await?;
        let known = match &added {
            Added::Known(known) if known.state == MemoryState::Active => Some(known),
            Added::New(_) | Added::Known(_) => None,
        };
        // The owner has read or written this text, so that the one that is there needs no judge either.
        if by == Source::Owner
            && let Some(known) = known
            && is_marked(&mut tx, known.id).await?
        {
            let item = changed(known, known.standing())?;
            record(&mut tx, NewChange { run, ..NewChange::by_owner(What::Approved, now) }, &[item]).await?;
        }
        if let Some(judged) = judged {
            if is_cleared && let Some(known) = known {
                let said = said_in(&mut tx, run, now).await?;
                say_again(&mut tx, known.id, said).await?;
            }
            let about = known.map_or(added.about(), |known| About::Memory(Some(known.id)));
            decisions::save(&mut tx, judged, about, run, now).await?;
        }
        tx.commit().await?;
        self.nudge_librarian();
        Ok(added)
    }

    /// Puts a memory with the new text, which the owner has written, in the place of this one. Nothing if this one is
    /// neither active nor waiting. If another active one says the new text already, that one takes its place.
    pub async fn edit_memory(&self, id: i64, content: &str, now: OffsetDateTime) -> Result<Option<Added>, Error> {
        let mut tx = self.write().await?;
        let there = |memory: &Memory| matches!(memory.state, MemoryState::Active | MemoryState::Waiting);
        let Some(old) = find(&mut tx, id).await?.filter(there) else { return Ok(None) };
        let new = NewMemory {
            content: content.to_owned(),
            source: Source::Owner,
            stated: true,
            outside: false,
            quote: None,
            asked: None,
        };
        let added = add(&mut tx, new.source, new, Some(old), None, now).await?;
        tx.commit().await?;
        self.nudge_librarian();
        Ok(Some(added))
    }

    /// Puts the oldest one that waits from before an update in use. Rejects it if an active one says the same, or if
    /// the owner had taken its text out of use, after which it waited again. False when none waits.
    pub(crate) async fn use_waiting_memory(&self, now: OffsetDateTime) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let next = sqlx::query!(
            r#"SELECT id AS "id!", EXISTS (
                 SELECT 1 FROM changed c JOIN memories m ON m.id = c.item
                 WHERE c.kind = 'memory' AND m.sameness = w.sameness
                   AND c.change_id = (SELECT MAX(change_id) FROM changed WHERE kind = 'memory' AND item = w.id)
                   AND c.before ->> 'state' = 'active' AND c.after ->> 'state' <> 'active'
               ) AS "taken_back!: bool"
               FROM memories w WHERE state = 'waiting' ORDER BY id LIMIT 1"#
        );
        let Some(next) = next.fetch_optional(&mut *tx).await? else { return Ok(false) };
        let memory = find(&mut tx, next.id).await?.ok_or(Error::Impossible)?;
        let same = same_as(&mut tx, &memory.content).await?;
        let (what, state) = if next.taken_back || same.iter().any(|memory| memory.state == MemoryState::Active) {
            (What::Rejected, MemoryState::Rejected)
        } else {
            (What::Approved, MemoryState::Active)
        };
        let item = changed(&memory, Standing { state, ..memory.standing() })?;
        record(&mut tx, NewChange::by_update(what, now), &[item]).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// False when it is not active.
    pub async fn delete_memory(&self, id: i64) -> Result<bool, Error> {
        self.decide(id, What::Deleted, MemoryState::Active, MemoryState::Deleted).await
    }

    async fn decide(&self, id: i64, what: What, from: MemoryState, to: MemoryState) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let Some(memory) = find(&mut tx, id).await?.filter(|memory| memory.state == from) else { return Ok(false) };
        let item = changed(&memory, Standing { state: to, ..memory.standing() })?;
        record(&mut tx, NewChange::by_owner(what, OffsetDateTime::now_utc()), &[item]).await?;
        tx.commit().await?;
        self.nudge_librarian();
        Ok(true)
    }

    /// Brings a rejected or deleted memory back into use. False when it is neither, and refused when an active one says
    /// the same.
    pub async fn restore_memory(&self, id: i64) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        if purged::is_purged(&mut tx, Kind::Memory, id).await? {
            return Ok(false);
        }
        let gone = |memory: &Memory| matches!(memory.state, MemoryState::Rejected | MemoryState::Deleted);
        let Some(memory) = find(&mut tx, id).await?.filter(gone) else { return Ok(false) };
        let Some(before) = before_last(&mut tx, Kind::Memory, id).await? else { return Ok(false) };
        let item = changed(&memory, decided(read(&before)?, MemoryState::Active))?;
        record(&mut tx, NewChange::by_owner(What::Restored, OffsetDateTime::now_utc()), &[item]).await?;
        tx.commit().await?;
        self.nudge_librarian();
        Ok(true)
    }

    /// Puts one memory in the place of two, or one of them in the place of the other. All stay, and undoing the change
    /// brings them back. A new text is stated only if both were, and from outside if one was; one that stays keeps its own
    /// marks, because its text is still the same. False, with nothing saved, when one is no longer active, or when some
    /// memory, whatever its state is, says the new text already. Those in `compared` then count as that, also once the
    /// change is undone. `judged` is what a judge has said about the two.
    ///
    /// Of two that contradict each other, the one stays that the owner has stated, and otherwise the one that was said
    /// later, whenever Kuang has read it. False if that one is from outside, nothing has cleared it, and the other one is
    /// not like that: then a page could take from the owner what they have said.
    ///
    /// A dream is a guess, so one that is beside what no dream has written goes, whatever is said of the two. But what a
    /// model has saved since without the words of the owner can be the dream once more. Then the dream stays if it says all
    /// of that, and both do if both are needed. What is made of two dreams is one too.
    pub async fn merge(
        &self,
        first: i64,
        second: i64,
        relation: &Relation,
        judged: Option<&Judged>,
        compared: &[i64],
        now: OffsetDateTime,
    ) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let active = |memory: &Memory| memory.state == MemoryState::Active;
        let one = find(&mut tx, first).await?.filter(active);
        let other = find(&mut tx, second).await?.filter(active);
        let (Some(one), Some(other)) = (one, other) else { return Ok(false) };
        // The one that stays is in the change too, so that this cannot be undone once that is gone.
        let into = |stays: &Memory, goes: &Memory| {
            Ok::<_, Error>(vec![changed(stays, stays.standing())?, replaced(goes, stays.id)?])
        };
        let items = match relation {
            _ if first == second => return Ok(false),
            Relation::Different => return Ok(false),
            _ if one.is_dream() != other.is_dream() => {
                let (dream, fact) = if one.is_dream() { (&one, &other) } else { (&other, &one) };
                let says_all = if one.is_dream() { Relation::FirstSaysAll } else { Relation::SecondSaysAll };
                let is_open = *relation == says_all || matches!(relation, Relation::BothNeeded(_));
                if !is_open || !can_repeat(&mut tx, fact, dream).await? {
                    into(fact, dream)?
                } else if *relation == says_all {
                    into(dream, fact)?
                } else {
                    return Ok(false);
                }
            }
            Relation::FirstSaysAll => into(&one, &other)?,
            Relation::SecondSaysAll => into(&other, &one)?,
            Relation::Contradict => {
                let is_one = if one.stated == other.stated {
                    (said_at(&mut tx, one.id).await?, one.id) > (said_at(&mut tx, other.id).await?, other.id)
                } else {
                    one.stated
                };
                let (stays, goes) = if is_one { (&one, &other) } else { (&other, &one) };
                if is_marked(&mut tx, stays.id).await? && !is_marked(&mut tx, goes.id).await? {
                    return Ok(false);
                }
                into(stays, goes)?
            }
            Relation::BothNeeded(text) if same_as(&mut tx, text).await?.is_empty() => {
                let stated = one.stated && other.stated;
                let new = NewMemory {
                    content: text.clone(),
                    source: if one.is_dream() { Source::Dream } else { Source::Merge },
                    stated,
                    outside: one.outside || other.outside,
                    quote: None,
                    asked: None,
                };
                let state = MemoryState::Active;
                let said = said_at(&mut tx, one.id).await?.max(said_at(&mut tx, other.id).await?);
                let id = insert(&mut tx, &new, state, said, now).await?;
                if one.is_dream() {
                    lineage::merge_dreams(&mut tx, [one.id, other.id], id).await?;
                }
                let standing = Standing { state, stated, replaced_by: None };
                let added = Changed { kind: Kind::Memory, item: id, before: None, after: written(standing)? };
                vec![replaced(&one, id)?, replaced(&other, id)?, added]
            }
            Relation::BothNeeded(_) => return Ok(false),
        };
        let change = NewChange { what: What::Merged, by: Source::Merge, run: None, undoes: None, now };
        let change = record(&mut tx, change, &items).await?;
        if *relation == Relation::Contradict {
            sqlx::query!("UPDATE changes SET contradiction = 1 WHERE id = ?", change).execute(&mut *tx).await?;
        }
        for memory in compared {
            sqlx::query!("UPDATE memories SET compared = 1 WHERE id = ?", memory).execute(&mut *tx).await?;
        }
        if let Some(judged) = judged {
            save_relation(&mut tx, judged, (first, second), now).await?;
        }
        tx.commit().await?;
        self.nudge_librarian();
        Ok(true)
    }

    /// Whether a change has merged these two before. If both are active, that was undone.
    pub(crate) async fn were_merged(&self, one: i64, other: i64) -> Result<bool, Error> {
        let merged = sqlx::query_scalar!(
            r#"SELECT c.id AS "id!" FROM changes c
               JOIN changed a ON a.change_id = c.id AND a.kind = 'memory' AND a.item = ?
               JOIN changed b ON b.change_id = c.id AND b.kind = 'memory' AND b.item = ?
               WHERE c.what = 'merged' LIMIT 1"#,
            one,
            other
        );
        Ok(merged.fetch_optional(&self.pool).await?.is_some())
    }

    /// The oldest active memory that was not compared yet and has a vector by this model, and whether a model has failed
    /// with it before. Those come last, and only after their pause.
    pub(crate) async fn next_to_compare(&self, model: &str, now: OffsetDateTime) -> Result<Option<(i64, bool)>, Error> {
        let next = sqlx::query!(
            r#"SELECT id AS "id!", again_at IS NOT NULL AS "tried!: bool" FROM memories m
               WHERE state = 'active' AND NOT compared
                 AND (again_at IS NULL OR julianday(again_at) <= julianday(?))
                 AND EXISTS (SELECT 1 FROM vectors WHERE kind = 'memory' AND item = m.id AND model = ?)
               ORDER BY again_at IS NOT NULL, id LIMIT 1"#,
            now,
            model
        );
        Ok(next.fetch_optional(&self.pool).await?.map(|row| (row.id, row.tried)))
    }

    /// Notes that nothing is near enough to it.
    pub(crate) async fn set_alone(&self, memory: i64) -> Result<(), Error> {
        sqlx::query!("UPDATE memories SET compared = 1 WHERE id = ?", memory).execute(&self.pool).await?;
        Ok(())
    }

    /// Notes that both stay as they are. Not when one of them is no longer active: then the other one has to be compared
    /// with what is nearest to it now. What a judge has said about them is saved in any case.
    pub(crate) async fn set_compared(
        &self,
        beside: Beside,
        judged: Option<JudgedPair<'_>>,
        now: OffsetDateTime,
    ) -> Result<(), Error> {
        let mut tx = self.write().await?;
        set_compared(&mut tx, beside).await?;
        if let Some((judged, pair)) = judged {
            save_relation(&mut tx, judged, pair, now).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Notes that a model gave nothing that can be used about the two. They are compared again after a pause, or both
    /// stay as they are once that has counted the third time. The tries are those of the memory, whichever is the nearest
    /// one by then, so that no memory can lead to more of them. `judged` is only saved the third time, because until then
    /// it decides nothing and is asked for again.
    pub(crate) async fn fail_comparison(
        &self,
        beside: Beside,
        counts: bool,
        judged: Option<JudgedPair<'_>>,
        now: OffsetDateTime,
    ) -> Result<(), Error> {
        let Beside { memory, nearest, is_mutual } = beside;
        let mut tx = self.write().await?;
        let tries = sqlx::query_scalar!("SELECT tries FROM memories WHERE id = ?", memory).fetch_one(&mut *tx).await?
            + i64::from(counts);
        match again_at(tries, now) {
            Some(again_at) => {
                sqlx::query!(
                    "UPDATE memories SET tries = ?1, again_at = ?2 WHERE id = ?3 OR (?4 AND id = ?5)",
                    tries,
                    again_at,
                    memory,
                    is_mutual,
                    nearest
                )
                .execute(&mut *tx)
                .await?;
            }
            None => {
                set_compared(&mut tx, beside).await?;
                set_asked(&mut tx, memory, nearest).await?;
                if let Some((judged, pair)) = judged {
                    save_relation(&mut tx, judged, pair, now).await?;
                }
            }
        }
        tx.commit().await?;
        Ok(())
    }

    /// Whatever its state is. Nothing for one that was deleted for good.
    pub async fn memory(&self, id: i64) -> Result<Option<Memory>, Error> {
        if purged::is_purged(&mut *self.pool.acquire().await?, Kind::Memory, id).await? {
            return Ok(None);
        }
        find(&mut *self.pool.acquire().await?, id).await
    }

    /// The newest first.
    pub async fn memories(&self, filter: &MemoryFilter) -> Result<Vec<Memory>, Error> {
        Ok(sqlx::query_as!(
            Memory,
            r#"SELECT id AS "id!", content, state AS "state: MemoryState", source AS "source: Source",
                      stated AS "stated: bool", outside AS "outside: bool", replaced_by, run_id, quote,
                      created_at AS "created_at: OffsetDateTime"
               FROM memories
               WHERE purged_at IS NULL AND (?1 IS NULL OR state = ?1) AND (?2 IS NULL OR source = ?2) AND (?3 IS NULL OR id < ?3)
               ORDER BY id DESC LIMIT ?4"#,
            filter.state,
            filter.source,
            filter.before,
            filter.limit
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// As [`Store::memories`], of those that have all of these words in them, wherever in a word. Unlike a search, that
    /// finds those that are not in use too.
    pub async fn memories_with(&self, words: &[&str], filter: &MemoryFilter) -> Result<Vec<Memory>, Error> {
        let escaped = |word: &&str| word.replace('\\', r"\\").replace('%', r"\%").replace('_', r"\_");
        let words = Json(words.iter().map(escaped).collect::<Vec<_>>());
        Ok(sqlx::query_as!(
            Memory,
            r#"SELECT id AS "id!", content, state AS "state: MemoryState", source AS "source: Source",
                      stated AS "stated: bool", outside AS "outside: bool", replaced_by, run_id, quote,
                      created_at AS "created_at: OffsetDateTime"
               FROM memories
               WHERE purged_at IS NULL AND (?1 IS NULL OR state = ?1) AND (?2 IS NULL OR source = ?2) AND (?3 IS NULL OR id < ?3)
                 AND NOT EXISTS (SELECT 1 FROM json_each(?5) WHERE content NOT LIKE '%' || value || '%' ESCAPE '\')
               ORDER BY id DESC LIMIT ?4"#,
            filter.state,
            filter.source,
            filter.before,
            filter.limit,
            words
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Those that one of these has taken the place of, the oldest first.
    pub async fn replaced_by(&self, memories: &[i64]) -> Result<Vec<Memory>, Error> {
        let memories = Json(memories);
        Ok(sqlx::query_as!(
            Memory,
            r#"SELECT id AS "id!", content, state AS "state: MemoryState", source AS "source: Source",
                      stated AS "stated: bool", outside AS "outside: bool", replaced_by, run_id, quote,
                      created_at AS "created_at: OffsetDateTime"
               FROM memories
               WHERE state = 'replaced' AND purged_at IS NULL AND replaced_by IN (SELECT value FROM json_each(?)) ORDER BY id"#,
            memories
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Those of these that a loop has retired and nobody has brought back.
    pub async fn retired_among(&self, memories: &[i64]) -> Result<Vec<i64>, Error> {
        let memories = Json(memories);
        Ok(sqlx::query_scalar!(
            r#"SELECT c.item AS "item!" FROM json_each(?) w CROSS JOIN changed c ON c.kind = 'memory' AND c.item = w.value
               JOIN changes h ON h.id = c.change_id
               WHERE h.by = 'regulator' AND h.what = 'deleted'
                 AND c.change_id = (SELECT MAX(change_id) FROM changed WHERE kind = 'memory' AND item = c.item)"#,
            memories
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Of those of these that the harvest has found without a quotation.
    pub async fn found_in(&self, memories: &[i64]) -> Result<Vec<FoundIn>, Error> {
        let memories = Json(memories);
        Ok(sqlx::query_as!(
            FoundIn,
            r#"SELECT m.id AS "memory!", r.id AS "run!", t.id AS "thread!", t.name AS thread_name
               FROM memories m JOIN runs r ON r.id = m.run_id JOIN threads t ON t.id = r.thread_id
               WHERE m.id IN (SELECT value FROM json_each(?)) AND m.source = 'harvest' AND m.quote IS NULL"#,
            memories
        )
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn has_learned(&self) -> Result<Learned, Error> {
        Ok(sqlx::query_as!(
            Learned,
            r#"SELECT EXISTS (SELECT 1 FROM memories WHERE state = 'active') AS "memories!: bool",
                      EXISTS (SELECT 1 FROM skills WHERE state = 'active') AS "skills!: bool""#
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// The active ones that the owner has stated, the newest first, by their numbers.
    pub async fn newest_stated(&self, most: u32) -> Result<Vec<i64>, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM memories WHERE state = 'active' AND stated ORDER BY id DESC LIMIT ?"#,
            most
        )
        .fetch_all(&self.pool)
        .await?)
    }
}

impl Memory {
    /// Nobody has said it: Kuang has made it of other memories.
    pub fn is_dream(&self) -> bool {
        self.source == Source::Dream
    }

    fn standing(&self) -> Standing {
        Standing { state: self.state, stated: self.stated, replaced_by: self.replaced_by }
    }
}

pub(super) async fn save_relation(
    db: &mut SqliteConnection,
    judged: &Judged,
    (first, second): (i64, i64),
    now: OffsetDateTime,
) -> Result<(), Error> {
    set_asked(db, first, second).await?;
    decisions::save(db, judged, About::Pair(first, second), None, now).await
}

async fn set_compared(db: &mut SqliteConnection, beside: Beside) -> Result<(), Error> {
    let Beside { memory, nearest, is_mutual } = beside;
    sqlx::query!(
        "UPDATE memories SET compared = 1
         WHERE (id = ?1 OR (?2 AND id = ?3))
           AND 2 = (SELECT COUNT(*) FROM memories WHERE id IN (?1, ?3) AND state = 'active')",
        memory,
        is_mutual,
        nearest
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Within a transaction. With `old`, the new memory takes its place. `heard_in` is the run in which it was said, which can
/// be long ago.
pub(super) async fn add(
    db: &mut SqliteConnection,
    by: Source,
    new: NewMemory,
    old: Option<Memory>,
    heard_in: Option<i64>,
    now: OffsetDateTime,
) -> Result<Added, Error> {
    let run = new.asked.as_ref().map(|asked| asked.run);
    let what = if old.is_some() { What::Edited } else { What::Added };
    let change = NewChange { what, by, run, undoes: None, now };
    let state = MemoryState::Active;
    let said = said_in(db, heard_in, now).await?;
    // A page that repeats an old fact of the owner must not decide that it stays instead of a newer one.
    let is_of_owner = (heard_in.is_some() || !new.source.is_automatic()) && (!new.outside || by == Source::Owner);

    let mut same = same_as(db, &new.content).await?;
    // Or nobody could correct the case of a word.
    same.retain(|memory| old.as_ref().is_none_or(|old| old.id != memory.id || memory.content == new.content));
    // The words of the owner, as far as no page can have come with them.
    let is_said = new.stated || by == Source::Owner || new.quote.is_some() && !new.outside;
    // A model has the dreams in its prompt, so it can take one of them for something that the owner has said.
    if new.source.is_of_a_model() && !is_said {
        same.extend(dream_repeated(db, &new.content, said).await?);
    }
    // It gives way to what the owner says, which would otherwise still be shown as a guess. That a model repeats it says
    // nothing.
    let gives_way = |memory: &Memory| {
        memory.state == MemoryState::Waiting || memory.is_dream() && memory.state == MemoryState::Active && is_said
    };
    if let Some(known) = same.iter().find(|memory| memory.state == MemoryState::Active && !gives_way(memory)) {
        let mut items = Vec::new();
        if let Some(old) = old.filter(|old| old.id != known.id) {
            items.push(replaced(&old, known.id)?);
        }
        if new.stated && !known.stated {
            items.push(changed(known, Standing { stated: true, ..known.standing() })?);
        }
        if is_said {
            fill_quote(db, known.id, new.quote.as_deref()).await?;
        }
        if !items.is_empty() {
            record(db, change, &items).await?;
        }
        if is_of_owner {
            say_again(db, known.id, said).await?;
        }
        return find(db, known.id).await?.map(Added::Known).ok_or(Error::Impossible);
    }
    // What was replaced too: it was edited or merged away.
    if new.source.is_automatic()
        && let Some(gone) = same.iter().find(|memory| !gives_way(memory) && !(memory.is_dream() && is_said))
        && !(is_of_owner && hear_again(db, gone, said).await?)
    {
        return Ok(Added::Known(gone.clone()));
    }

    let id = insert(db, &new, state, said, now).await?;
    let mut give_way: Vec<&Memory> = same.iter().filter(|memory| gives_way(memory)).collect();
    if let Some(old) = &old
        && give_way.iter().all(|memory| memory.id != old.id)
    {
        give_way.push(old);
    }
    let mut items = give_way.into_iter().map(|memory| replaced(memory, id)).collect::<Result<Vec<_>, _>>()?;
    let standing = Standing { state, stated: new.stated, replaced_by: None };
    items.push(Changed { kind: Kind::Memory, item: id, before: None, after: written(standing)? });
    record(db, change, &items).await?;
    find(db, id).await?.map(Added::New).ok_or(Error::Impossible)
}

/// The active dream from before this time that says the same, with no other word that tells something. A judge finds the
/// others that do.
async fn dream_repeated(db: &mut SqliteConnection, text: &str, said: OffsetDateTime) -> Result<Option<Memory>, Error> {
    let said = said.to_offset(UtcOffset::UTC);
    let dreams = sqlx::query!(
        r#"SELECT id AS "id!", content FROM memories
           WHERE state = 'active' AND source = 'dream' AND julianday(created_at) < julianday(?) ORDER BY id"#,
        said
    );
    let words = telling(text);
    let dreams = dreams.fetch_all(&mut *db).await?;
    match dreams.iter().find(|dream| telling(&dream.content) == words) {
        Some(dream) => find(db, dream.id).await,
        None => Ok(None),
    }
}

/// Whether a model has saved this after the dream, and nothing shows that the owner has said it, nor anything that it stands
/// for since a merge. Then it can be the dream in other words. What counts is when each was first said, because one that is
/// older cannot come from the dream, however often it was said since.
async fn can_repeat(db: &mut SqliteConnection, fact: &Memory, dream: &Memory) -> Result<bool, Error> {
    let can = sqlx::query_scalar!(
        r#"WITH RECURSIVE says(id) AS (
             SELECT ?1
             UNION SELECT m.id FROM says s JOIN memories m ON m.replaced_by = s.id
             WHERE m.source <> 'dream' AND EXISTS (SELECT 1 FROM changes WHERE what = 'merged' AND NOT contradiction
                 AND id = (SELECT MAX(change_id) FROM changed WHERE kind = 'memory' AND item = m.id)))
           SELECT NOT EXISTS (
             SELECT 1 FROM says s JOIN memories f ON f.id = s.id LEFT JOIN runs r ON r.id = f.run_id
             WHERE f.source NOT IN ('chat','worker','harvest') OR f.stated OR f.quote IS NOT NULL AND NOT f.outside
               OR MIN(julianday(f.created_at), julianday(COALESCE(f.said_at, f.created_at)),
                      julianday(COALESCE(r.created_at, f.created_at)))
                  <= (SELECT julianday(created_at) FROM memories WHERE id = ?2)
               OR EXISTS (SELECT 1 FROM changed x JOIN changes c ON c.id = x.change_id
                          WHERE x.kind = 'memory' AND x.item = f.id AND c.by = 'owner' AND c.what IN ('added','approved')))
             AS "can!: bool""#,
        fact.id,
        dream.id
    );
    Ok(can.fetch_one(db).await?)
}

async fn is_marked(db: &mut SqliteConnection, id: i64) -> Result<bool, Error> {
    Ok(!shown::uncleared_among(db, &[id]).await?.is_empty())
}

async fn said_in(db: &mut SqliteConnection, run: Option<i64>, now: OffsetDateTime) -> Result<OffsetDateTime, Error> {
    let Some(run) = run else { return Ok(now) };
    Ok(runs::find(db, run).await?.map_or(now, |run| run.created_at))
}

/// When the owner has last said it, or one that it stands for since a merge. Those are only looked at here, so that
/// undoing the merge needs to take nothing back. What may come from a page says nothing for another one, nor does a dream,
/// which the owner has never said.
async fn said_at(db: &mut SqliteConnection, id: i64) -> Result<OffsetDateTime, Error> {
    let said = sqlx::query!(
        r#"WITH RECURSIVE says(id) AS (
             SELECT ?1
             UNION SELECT m.id FROM says s JOIN memories m ON m.replaced_by = s.id
             WHERE (m.source <> 'dream' OR (SELECT source FROM memories WHERE id = ?1) = 'dream')
               AND EXISTS (SELECT 1 FROM changes WHERE what = 'merged' AND NOT contradiction
                 AND id = (SELECT MAX(change_id) FROM changed WHERE kind = 'memory' AND item = m.id)))
           SELECT m.id AS "id!: i64", COALESCE(m.said_at, m.created_at) AS "said!: OffsetDateTime"
           FROM says s JOIN memories m ON m.id = s.id"#,
        id
    )
    .fetch_all(&mut *db)
    .await?;
    let others: Vec<i64> = said.iter().map(|row| row.id).filter(|other| *other != id).collect();
    let marked = shown::uncleared_among(db, &others).await?;
    let counts = |of: i64| marked.iter().all(|(marked, _)| *marked != of);
    said.iter().filter(|row| counts(row.id)).map(|row| row.said).max().ok_or(Error::Impossible)
}

/// Like a quotation no part of the state: that it was said stays true when a change is undone.
async fn say_again(db: &mut SqliteConnection, id: i64, said: OffsetDateTime) -> Result<(), Error> {
    if said_at(db, id).await? < said {
        let said = said.to_offset(UtcOffset::UTC);
        sqlx::query!("UPDATE memories SET said_at = ? WHERE id = ?", said, id).execute(db).await?;
    }
    Ok(())
}

/// Notes that the owner has said these words again, and gives whether that is a new fact. It is one if this memory, or
/// the one that stands for it since a merge, has lost a contradiction and the words are later than what it has lost to.
/// The same words of back then are no news, or the two would take each other's place for ever.
async fn hear_again(db: &mut SqliteConnection, gone: &Memory, said: OffsetDateTime) -> Result<bool, Error> {
    let mut stands = gone.clone();
    while let Some(by) = stands.replaced_by.filter(|_| stands.state == MemoryState::Replaced) {
        let change = sqlx::query!(
            r#"SELECT what AS "what: What", contradiction AS "is_contradiction!: bool" FROM changes
               WHERE id = (SELECT MAX(change_id) FROM changed WHERE kind = 'memory' AND item = ?)"#,
            stands.id
        );
        match change.fetch_optional(&mut *db).await? {
            Some(change) if change.is_contradiction => {
                return Ok(said > said_at(db, by).await? && said > said_at(db, stands.id).await?);
            }
            Some(change) if change.what == What::Merged => {}
            _ => return Ok(false),
        }
        stands = find(db, by).await?.ok_or(Error::Impossible)?;
    }
    if stands.state == MemoryState::Active {
        // With the words themselves, so that undoing the merge gives each its own time. Those of a page would not count.
        let id = if is_marked(db, gone.id).await? { stands.id } else { gone.id };
        say_again(db, id, said).await?;
    }
    Ok(false)
}

/// No part of the state, so it stays when the change is undone: the owner has said it all the same.
async fn fill_quote(db: &mut SqliteConnection, id: i64, quote: Option<&str>) -> Result<(), Error> {
    sqlx::query!("UPDATE memories SET quote = COALESCE(quote, ?) WHERE id = ?", quote, id).execute(db).await?;
    Ok(())
}

/// Its state counts only once `record` has it.
async fn insert(
    db: &mut SqliteConnection,
    new: &NewMemory,
    state: MemoryState,
    said: OffsetDateTime,
    now: OffsetDateTime,
) -> Result<i64, Error> {
    let [said, now] = [said, now].map(|at| at.to_offset(UtcOffset::UTC));
    let (run, message, call) = match &new.asked {
        Some(Asked { run, message, call }) => (Some(run), Some(message), Some(call)),
        None => (None, None, None),
    };
    let sameness = sameness(&new.content);
    Ok(sqlx::query!(
        "INSERT INTO memories (content, sameness, state, source, stated, outside, run_id, asked_message, asked_call,
                               quote, said_at, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        new.content,
        sameness,
        state,
        new.source,
        new.stated,
        new.outside,
        run,
        message,
        call,
        new.quote,
        said,
        now
    )
    .execute(db)
    .await?
    .last_insert_rowid())
}

/// Every memory that says the same but for case, whitespace and the full stop, the newest first. Also those that were
/// deleted for good, which do not have their text any more.
async fn same_as(db: &mut SqliteConnection, content: &str) -> Result<Vec<Memory>, Error> {
    let wanted = sameness(content);
    let purged = purged_sameness(&wanted);
    Ok(sqlx::query_as!(
        Memory,
        r#"SELECT id AS "id!", content, state AS "state: MemoryState", source AS "source: Source",
                  stated AS "stated: bool", outside AS "outside: bool", replaced_by, run_id, quote,
                  created_at AS "created_at: OffsetDateTime"
           FROM memories WHERE sameness IN (?, ?) ORDER BY id DESC"#,
        wanted,
        purged
    )
    .fetch_all(db)
    .await?)
}

/// What this call has saved before.
pub(super) async fn saved_by(
    db: &mut SqliteConnection,
    run: i64,
    message: i64,
    call: &str,
) -> Result<Option<Memory>, Error> {
    let id = sqlx::query_scalar!(
        r#"SELECT id AS "id!" FROM memories WHERE run_id = ? AND asked_message = ? AND asked_call = ?"#,
        run,
        message,
        call
    )
    .fetch_optional(&mut *db)
    .await?;
    match id {
        Some(id) => find(db, id).await,
        None => Ok(None),
    }
}

async fn find(db: &mut SqliteConnection, id: i64) -> Result<Option<Memory>, Error> {
    Ok(sqlx::query_as!(
        Memory,
        r#"SELECT id AS "id!", content, state AS "state: MemoryState", source AS "source: Source",
                  stated AS "stated: bool", outside AS "outside: bool", replaced_by, run_id, quote,
                  created_at AS "created_at: OffsetDateTime"
           FROM memories WHERE id = ?"#,
        id
    )
    .fetch_optional(db)
    .await?)
}

fn changed(memory: &Memory, after: Standing) -> Result<Changed, Error> {
    let before = Some(written(memory.standing())?);
    Ok(Changed { kind: Kind::Memory, item: memory.id, before, after: written(after)? })
}

/// What rejecting this memory changes. Nothing if it is not active.
pub(super) async fn rejected(db: &mut SqliteConnection, id: i64) -> Result<Option<Changed>, Error> {
    taken_out(db, id, MemoryState::Rejected).await
}

/// The same of retiring it. Its state is that of a deleted one, and the log says who did it.
pub(super) async fn retired(db: &mut SqliteConnection, id: i64) -> Result<Option<Changed>, Error> {
    taken_out(db, id, MemoryState::Deleted).await
}

async fn taken_out(db: &mut SqliteConnection, id: i64, state: MemoryState) -> Result<Option<Changed>, Error> {
    let active = |memory: &Memory| memory.state == MemoryState::Active;
    let Some(memory) = find(db, id).await?.filter(active) else { return Ok(None) };
    changed(&memory, Standing { state, ..memory.standing() }).map(Some)
}

fn replaced(memory: &Memory, by: i64) -> Result<Changed, Error> {
    changed(memory, Standing { state: MemoryState::Replaced, replaced_by: Some(by), ..memory.standing() })
}

fn written(standing: Standing) -> Result<Value, Error> {
    serde_json::to_value(standing).map_err(|error| OcError::internal(error).into())
}

fn read(standing: &Value) -> Result<Standing, Error> {
    Standing::deserialize(standing).map_err(|error| OcError::internal(error).into())
}

pub(super) async fn standing(db: &mut SqliteConnection, id: i64) -> Result<Option<Value>, Error> {
    find(db, id).await?.map(|memory| written(memory.standing())).transpose()
}

/// Only for `record`. The words of a memory are in the index exactly while it is active.
pub(super) async fn set_standing(db: &mut SqliteConnection, id: i64, standing: &Value) -> Result<(), Error> {
    let Standing { state, stated, replaced_by } = read(standing)?;
    let content = sqlx::query_scalar!(
        "UPDATE memories SET state = ?, stated = ?, replaced_by = ? WHERE id = ? RETURNING content",
        state,
        stated,
        replaced_by,
        id
    )
    .fetch_one(&mut *db)
    .await?;
    if state == MemoryState::Active {
        set_words(db, Indexed::Memory, id, &content).await
    } else {
        drop_words(db, Indexed::Memory, id).await
    }
}

/// Whether a memory that a change has left as it was is still where it was. That the owner has stated it since is no
/// reason to keep the change.
pub(super) fn is_in_place(now: &Value, then: &Value) -> Result<bool, Error> {
    let (now, then) = (read(now)?, read(then)?);
    Ok((now.state, now.replaced_by) == (then.state, then.replaced_by))
}

/// What becomes of a memory that was so before a change which is undone.
pub(super) fn brought_back(before: &Value, after: &Value) -> Result<Value, Error> {
    let was_rejected = read(after)?.state == MemoryState::Rejected;
    let instead = if was_rejected { MemoryState::Active } else { MemoryState::Rejected };
    written(decided(read(before)?, instead))
}

pub(super) fn is_active(standing: &Value) -> Result<bool, Error> {
    Ok(read(standing)?.state == MemoryState::Active)
}

/// With this state in the place of `waiting`, which nothing is given any more.
fn decided(standing: Standing, instead: MemoryState) -> Standing {
    let state = if standing.state == MemoryState::Waiting { instead } else { standing.state };
    Standing { state, ..standing }
}

/// Whether a memory that a change has left waiting is as it was, but for having been rejected.
pub(super) fn rejected_since(after: &Value, present: &Value) -> Result<bool, Error> {
    let after = read(after)?;
    let rejected = Standing { state: MemoryState::Rejected, ..after };
    Ok(after.state == MemoryState::Waiting && read(present)? == rejected)
}

/// What becomes of a memory when the change that added it is undone.
pub(super) fn taken_back(after: &Value) -> Result<Value, Error> {
    written(Standing { state: MemoryState::Deleted, ..read(after)? })
}

/// Refuses a change that makes a memory active while another active one says the same.
pub(super) async fn check_alone(db: &mut SqliteConnection, changed: &Changed) -> Result<(), Error> {
    let was_active = changed.before.as_ref().map(is_active).transpose()?.unwrap_or(false);
    if was_active || !is_active(&changed.after)? {
        return Ok(());
    }
    let Some(memory) = find(db, changed.item).await? else { return Err(Error::Impossible) };
    let other = |other: &&Memory| other.id != memory.id && other.state == MemoryState::Active;
    match same_as(db, &memory.content).await?.iter().find(other) {
        Some(other) => Err(OcError::Unprocessable(format!("Memory {} says that already.", other.id)).into()),
        None => Ok(()),
    }
}
