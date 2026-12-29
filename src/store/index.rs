//! What a search looks through: the words of memories, skills, messages and runs, and the vectors of all but messages.
//! Both can be made again from the rows they are of.

use futures_util::TryStreamExt;
use serde::Serialize;
use sqlx::SqliteConnection;
use time::OffsetDateTime;
use utoipa::ToSchema;

use super::{Role, Store};
use crate::error::Error;
use crate::memory::{valid, words};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, sqlx::Type)]
#[sqlx(rename_all = "snake_case")]
pub enum Indexed {
    Memory,
    Skill,
    /// Has words only.
    Message,
    Run,
}

/// Below this a word says little about how common it is.
const FEWEST_ROWS: i64 = 8;
/// A word that more than one of so many rows have is common.
const COMMON: i64 = 4;

/// So much text goes into one transaction, or a reply would have to wait for it. A single message can have more.
const MOST_BYTES: usize = 1_000_000;

/// What there is to find, and what is still to be done for that.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct IndexStatus {
    /// Active ones. Nothing when memory is off.
    pub memories: Option<u32>,
    /// Active ones with a version in use. Nothing when skills are off.
    pub skills: Option<u32>,
    /// Of the owner's messages, those that are not indexed yet.
    pub messages: u32,
    /// What cannot be found by meaning yet, or not at all because the endpoint refuses the text.
    pub missing_vectors: u32,
    /// Memories and versions of skills that the owner has not decided about.
    pub waiting: u32,
}

impl IndexStatus {
    pub fn in_words(&self) -> String {
        in_words(self.memories, self.skills, Some(self.waiting))
    }
}

/// `2 memories, 1 skill, 0 waiting for your approval`
pub(crate) fn in_words(memories: Option<u32>, skills: Option<u32>, waiting: Option<u32>) -> String {
    let count = |count: Option<u32>, one: &str, many: &str| {
        count.map(|count| format!("{count} {}", if count == 1 { one } else { many }))
    };
    let waiting = waiting.map(|waiting| format!("{waiting} waiting for your approval"));
    let there = [count(memories, "memory", "memories"), count(skills, "skill", "skills"), waiting];
    there.into_iter().flatten().collect::<Vec<_>>().join(", ")
}

/// Which messages are looked through.
#[derive(Debug, Clone, Copy, Default)]
pub struct MessageFilter {
    /// Only those that are older than this one.
    pub before: Option<i64>,
    pub since: Option<OffsetDateTime>,
    /// Of this thread only those that are archived. Its runs have the others in view. When the context is full, `fit`
    /// shortens some of these, and then what it has cut out of them is neither in view nor found.
    pub not_in_view_of: Option<i64>,
}

/// The vector of a text, which has length 1.
pub(crate) struct NewVector<'a> {
    pub(crate) kind: Indexed,
    pub(crate) item: i64,
    pub(crate) text: &'a str,
    pub(crate) vector: Vec<f32>,
}

/// The same statement for the table of the kind. A name cannot be bound, and only a literal is checked when it is built.
macro_rules! in_table_of {
    ($kind:expr, $statement:ident) => {
        match $kind {
            Indexed::Memory => $statement!("words_memories"),
            Indexed::Skill => $statement!("words_skills"),
            Indexed::Message => $statement!("words_messages"),
            Indexed::Run => $statement!("words_runs"),
        }
    };
}

/// For a transaction that makes the item one that can be found. The text takes the place of the one before.
pub(super) async fn set_words(db: &mut SqliteConnection, kind: Indexed, item: i64, text: &str) -> Result<(), Error> {
    insert_words(db, kind, item, &words::indexed(text)).await
}

/// `text` is made by [`words::indexed`].
async fn insert_words(db: &mut SqliteConnection, kind: Indexed, item: i64, text: &str) -> Result<(), Error> {
    macro_rules! insert {
        ($table:tt) => {
            sqlx::query!("INSERT OR REPLACE INTO " + $table + " (rowid, text) VALUES (?, ?)", item, text)
                .execute(db)
                .await?
        };
    }
    in_table_of!(kind, insert);
    Ok(())
}

/// For a transaction that ends that.
pub(super) async fn drop_words(db: &mut SqliteConnection, kind: Indexed, item: i64) -> Result<(), Error> {
    macro_rules! delete {
        ($table:tt) => {
            sqlx::query!("DELETE FROM " + $table + " WHERE rowid = ?", item).execute(db).await?
        };
    }
    in_table_of!(kind, delete);
    Ok(())
}

impl Store {
    pub async fn set_words(&self, kind: Indexed, item: i64, text: &str) -> Result<(), Error> {
        set_words(&mut *self.pool.acquire().await?, kind, item, text).await
    }

    pub async fn drop_words(&self, kind: Indexed, item: i64) -> Result<(), Error> {
        drop_words(&mut *self.pool.acquire().await?, kind, item).await
    }

    /// Makes the next visible messages in conversations of this user ones that can be found, at most `most` of them.
    /// False when none is left. A message never changes, and what is saved later has a higher id, so each is read once.
    pub async fn index_messages(&self, username: &str, most: u32) -> Result<bool, Error> {
        let state = sqlx::query!(
            r#"SELECT last_message, (SELECT COALESCE(MAX(id), 0) FROM messages) AS "newest!: i64" FROM index_state"#
        )
        .fetch_one(&self.pool)
        .await?;
        if state.newest <= state.last_message {
            return Ok(false);
        }
        // Read and prepared before the transaction, which keeps every other writer waiting.
        let mut prepared = Vec::new();
        let (mut last, mut bytes) = (state.last_message, 0);
        {
            let mut rows = sqlx::query!(
                r#"SELECT id AS "id!", role AS "role: Role", content FROM messages m
                   WHERE id > ?1 AND id <= ?2 AND role IN ('user','assistant') AND NOT hidden
                     AND EXISTS (SELECT 1 FROM threads t JOIN oc_users u ON u.id = t.user_id
                                 WHERE t.id = m.thread_id AND t.origin <> 'worker' AND u.username = ?3 COLLATE NOCASE)
                   ORDER BY id LIMIT ?4"#,
                state.last_message,
                state.newest,
                username,
                most
            )
            .fetch(&self.pool);
            let mut read = 0;
            loop {
                if read == most || bytes >= MOST_BYTES {
                    break;
                }
                let Some(row) = rows.try_next().await? else {
                    // Not the last of these: those of others behind it need not be looked at again.
                    last = state.newest;
                    break;
                };
                (last, read) = (row.id, read + 1);
                bytes += row.content.len();
                let text = if row.role == Role::User { valid::unmarked(&row.content) } else { row.content.into() };
                if !text.trim().is_empty() {
                    prepared.push((row.id, words::indexed(&text)));
                }
            }
        }
        let mut tx = self.write().await?;
        let moved =
            sqlx::query!("UPDATE index_state SET last_message = ? WHERE last_message = ?", last, state.last_message)
                .execute(&mut *tx)
                .await?;
        // Otherwise the index was emptied meanwhile.
        if moved.rows_affected() == 1 {
            for (message, text) in &prepared {
                insert_words(&mut tx, Indexed::Message, *message, text).await?;
            }
            tx.commit().await?;
        }
        Ok(true)
    }

    /// Makes the confirmed runs of this user ones that can be found by what they were for, and takes out those whose
    /// verdict has changed, at most `most` of each. False when nothing is left to do.
    pub async fn index_runs(&self, username: &str, most: u32) -> Result<bool, Error> {
        let gone = sqlx::query_scalar!(
            r#"SELECT rowid AS "run!: i64" FROM words_runs w
               WHERE NOT EXISTS (SELECT 1 FROM confirmed_runs WHERE id = w.rowid AND username = ?1 COLLATE NOCASE)
               ORDER BY rowid LIMIT ?2"#,
            username,
            most
        )
        .fetch_all(&self.pool)
        .await?;
        let new = sqlx::query!(
            r#"SELECT id AS "id!: i64", aim AS "aim!: String" FROM confirmed_runs r
               WHERE username = ?1 COLLATE NOCASE AND NOT EXISTS (SELECT 1 FROM words_runs WHERE rowid = r.id)
               ORDER BY id LIMIT ?2"#,
            username,
            most
        )
        .fetch_all(&self.pool)
        .await?;
        if gone.is_empty() && new.is_empty() {
            return Ok(false);
        }
        // Whatever has changed since they were read is put right the next time.
        let mut tx = self.write().await?;
        for run in gone {
            drop_words(&mut tx, Indexed::Run, run).await?;
            sqlx::query!("DELETE FROM vectors WHERE kind = 'run' AND item = ?", run).execute(&mut *tx).await?;
        }
        for run in new {
            set_words(&mut tx, Indexed::Run, run.id, valid::typed(&run.aim)).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Empties the index. The words of memories and skills are written again at once, because otherwise only a change of
    /// their state would do that. The librarian does the rest once it is told to start over, so that what there is to do
    /// can be counted before.
    pub async fn reset_index(&self) -> Result<(), Error> {
        let mut tx = self.write().await?;
        for kind in [Indexed::Memory, Indexed::Skill, Indexed::Message, Indexed::Run] {
            macro_rules! empty {
                ($table:tt) => {
                    sqlx::query!("INSERT INTO " + $table + " (" + $table + ") VALUES ('delete-all')")
                        .execute(&mut *tx)
                        .await?
                };
            }
            in_table_of!(kind, empty);
        }
        sqlx::query!("DELETE FROM vectors").execute(&mut *tx).await?;
        sqlx::query!("UPDATE index_state SET last_message = 0").execute(&mut *tx).await?;
        let memories = sqlx::query!(r#"SELECT id AS "id!", content FROM memories WHERE state = 'active'"#)
            .fetch_all(&mut *tx)
            .await?;
        for memory in memories {
            set_words(&mut tx, Indexed::Memory, memory.id, &memory.content).await?;
        }
        let skills = sqlx::query!(
            r#"SELECT s.id AS "id!", s.name || char(10) || v.summary || char(10) || v.documentation AS "text!: String"
               FROM skills s JOIN skill_versions v ON v.id = s.version_id WHERE s.state = 'active'"#
        )
        .fetch_all(&mut *tx)
        .await?;
        for skill in skills {
            set_words(&mut tx, Indexed::Skill, skill.id, &skill.text).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Only what is among `kinds` counts, and vectors only with a `model`.
    pub async fn index_status(
        &self,
        username: &str,
        kinds: &[Indexed],
        model: Option<&str>,
    ) -> Result<IndexStatus, Error> {
        let of_messages = kinds.contains(&Indexed::Message);
        let of_memories = kinds.contains(&Indexed::Memory);
        let of_skills = kinds.contains(&Indexed::Skill);
        let of_runs = kinds.contains(&Indexed::Run);
        Ok(sqlx::query_as!(
            IndexStatus,
            r#"SELECT
                 CASE WHEN ?3 THEN (SELECT COUNT(*) FROM memories WHERE state = 'active') END AS "memories?: u32",
                 CASE WHEN ?4 THEN (SELECT COUNT(*) FROM skills WHERE state = 'active' AND version_id IS NOT NULL)
                 END AS "skills?: u32",
                 (SELECT COUNT(*) FROM messages m
                  WHERE ?1 AND id > (SELECT last_message FROM index_state) AND role IN ('user','assistant')
                    AND NOT hidden
                    AND EXISTS (SELECT 1 FROM threads t JOIN oc_users u ON u.id = t.user_id
                                WHERE t.id = m.thread_id AND t.origin <> 'worker' AND u.username = ?2 COLLATE NOCASE)
                 ) AS "messages!: u32",
                 (SELECT COUNT(*) FROM memories m
                  WHERE ?3 AND ?5 IS NOT NULL AND state = 'active'
                    AND NOT EXISTS (SELECT 1 FROM vectors WHERE kind = 'memory' AND item = m.id AND model = ?5))
                 + (SELECT COUNT(*) FROM skills s
                    WHERE ?4 AND ?5 IS NOT NULL AND state = 'active' AND version_id IS NOT NULL
                      AND NOT EXISTS (SELECT 1 FROM vectors WHERE kind = 'skill' AND item = s.id AND model = ?5)
                 )
                 + (SELECT COUNT(*) FROM words_runs w
                    WHERE ?6 AND ?5 IS NOT NULL
                      AND NOT EXISTS (SELECT 1 FROM vectors WHERE kind = 'run' AND item = w.rowid AND model = ?5)
                 ) AS "missing_vectors!: u32",
                 (SELECT COUNT(*) FROM memories WHERE ?3 AND state = 'waiting')
                 + (SELECT COUNT(*) FROM skill_versions v JOIN skills s ON s.id = v.skill_id
                    WHERE ?4 AND v.state = 'waiting' AND s.state = 'active') AS "waiting!: u32""#,
            of_messages,
            username,
            of_memories,
            of_skills,
            model,
            of_runs
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// How many messages in conversations of this user a search cannot find yet that has this filter.
    pub(crate) async fn unindexed(&self, username: &str, filter: MessageFilter) -> Result<u32, Error> {
        let MessageFilter { before, since, not_in_view_of } = filter;
        Ok(sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!: u32" FROM messages m
               WHERE id > (SELECT last_message FROM index_state) AND role IN ('user','assistant') AND NOT hidden
                 AND (?2 IS NULL OR id < ?2) AND (?3 IS NULL OR julianday(created_at) >= julianday(?3))
                 AND (?4 IS NULL OR thread_id <> ?4 OR archived_at IS NOT NULL)
                 AND EXISTS (SELECT 1 FROM threads t JOIN oc_users u ON u.id = t.user_id
                             WHERE t.id = m.thread_id AND t.origin <> 'worker' AND u.username = ?1 COLLATE NOCASE)"#,
            username,
            before,
            since,
            not_in_view_of
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// Those of the [`words::terms`] that some but not many rows of this kind have. In a small index nothing is common.
    pub(crate) async fn uncommon(&self, kind: Indexed, terms: &[String]) -> Result<Vec<String>, Error> {
        let mut db = self.pool.acquire().await?;
        macro_rules! count_rows {
            ($table:tt) => {
                sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!: i64" FROM "# + $table).fetch_one(&mut *db).await?
            };
        }
        let rows = in_table_of!(kind, count_rows);
        if rows < FEWEST_ROWS {
            return Ok(terms.to_vec());
        }
        let mut uncommon = Vec::new();
        for term in terms {
            macro_rules! count_term {
                ($table:tt) => {
                    sqlx::query_scalar!(
                        r#"SELECT COUNT(*) AS "count!: i64" FROM "# + $table + " WHERE " + $table + " MATCH ?",
                        term
                    )
                    .fetch_one(&mut *db)
                    .await?
                };
            }
            let count = in_table_of!(kind, count_term);
            // One that no row has finds nothing, so it must not count as one that is left.
            if count > 0 && count * COMMON <= rows {
                uncommon.push(term.clone());
            }
        }
        Ok(uncommon)
    }

    /// Active ones, the best first. `query` is made by [`words::any_of`].
    pub(crate) async fn memories_with_words(&self, query: &str, most: u32) -> Result<Vec<i64>, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT rowid AS "item!: i64" FROM words_memories w
               WHERE words_memories MATCH ?
                 AND EXISTS (SELECT 1 FROM memories WHERE id = w.rowid AND state = 'active')
               ORDER BY bm25(words_memories), rowid DESC LIMIT ?"#,
            query,
            most
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Active ones with a version in use, the best first.
    pub(crate) async fn skills_with_words(&self, query: &str, most: u32) -> Result<Vec<i64>, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT rowid AS "item!: i64" FROM words_skills w
               WHERE words_skills MATCH ?
                 AND EXISTS (SELECT 1 FROM skills WHERE id = w.rowid AND state = 'active' AND version_id IS NOT NULL)
               ORDER BY bm25(words_skills), rowid DESC LIMIT ?"#,
            query,
            most
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Messages in the conversations of this user, the best first.
    pub(crate) async fn messages_with_words(
        &self,
        username: &str,
        query: &str,
        filter: MessageFilter,
        most: u32,
    ) -> Result<Vec<i64>, Error> {
        let MessageFilter { before, since, not_in_view_of } = filter;
        Ok(sqlx::query_scalar!(
            r#"SELECT rowid AS "item!: i64" FROM words_messages w
               WHERE words_messages MATCH ?1 AND (?2 IS NULL OR rowid < ?2)
                 AND EXISTS (SELECT 1 FROM messages m JOIN threads t ON t.id = m.thread_id
                                                      JOIN oc_users u ON u.id = t.user_id
                             WHERE m.id = w.rowid AND t.origin <> 'worker' AND u.username = ?3 COLLATE NOCASE
                               AND (?5 IS NULL OR julianday(m.created_at) >= julianday(?5))
                               AND (?6 IS NULL OR m.thread_id <> ?6 OR m.archived_at IS NOT NULL))
               ORDER BY bm25(words_messages), rowid DESC LIMIT ?4"#,
            query,
            before,
            username,
            most,
            since,
            not_in_view_of
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Runs of this user, the best first.
    pub(crate) async fn runs_with_words(&self, username: &str, query: &str, most: u32) -> Result<Vec<i64>, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT rowid AS "item!: i64" FROM words_runs w
               WHERE words_runs MATCH ?
                 AND EXISTS (SELECT 1 FROM runs r JOIN threads t ON t.id = r.thread_id
                                                  JOIN oc_users u ON u.id = t.user_id
                             WHERE r.id = w.rowid AND u.username = ? COLLATE NOCASE)
               ORDER BY bm25(words_runs), rowid DESC LIMIT ?"#,
            query,
            username,
            most
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// `vector` has length 1. It takes the place of one by another model. Messages have none.
    pub async fn set_vector(&self, kind: Indexed, item: i64, model: &str, vector: &[f32]) -> Result<(), Error> {
        let vector: Vec<u8> = vector.iter().flat_map(|number| number.to_le_bytes()).collect();
        sqlx::query!(
            "INSERT INTO vectors (kind, item, model, vector) VALUES (?, ?, ?, ?)
             ON CONFLICT (kind, item) DO UPDATE SET model = excluded.model, vector = excluded.vector",
            kind,
            item,
            model,
            vector
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Saves those whose item is in use and still has the text that the vector is of. The others may have changed while
    /// the model was asked, and are missing again if they are still in use.
    pub(crate) async fn set_vectors(&self, model: &str, vectors: &[NewVector<'_>]) -> Result<(), Error> {
        let mut tx = self.write().await?;
        for NewVector { kind, item, text, vector } in vectors {
            let vector: Vec<u8> = vector.iter().flat_map(|number| number.to_le_bytes()).collect();
            sqlx::query!(
                "INSERT INTO vectors (kind, item, model, vector)
                 SELECT ?1, ?2, ?3, ?4
                 WHERE CASE ?1
                       WHEN 'memory' THEN
                         EXISTS (SELECT 1 FROM memories WHERE id = ?2 AND state = 'active' AND content = ?5)
                       WHEN 'skill' THEN
                         EXISTS (SELECT 1 FROM skills s JOIN skill_versions v ON v.id = s.version_id
                                 WHERE s.id = ?2 AND s.state = 'active'
                                   AND s.name || char(10) || v.summary || char(10) || v.documentation = ?5)
                       -- What it was for never changes.
                       WHEN 'run' THEN EXISTS (SELECT 1 FROM confirmed_runs WHERE id = ?2)
                       ELSE FALSE END
                 ON CONFLICT (kind, item) DO UPDATE SET model = excluded.model, vector = excluded.vector",
                kind,
                item,
                model,
                vector,
                text
            )
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Those that this model has made. Of memories and skills only those in use: the others keep theirs, for the case
    /// that they come back.
    pub async fn vectors(&self, kind: Indexed, model: &str) -> Result<Vec<(i64, Vec<f32>)>, Error> {
        let rows = sqlx::query!(
            r#"SELECT item, vector FROM vectors v
               WHERE kind = ?1 AND model = ?2
                 AND CASE ?1
                     WHEN 'memory' THEN EXISTS (SELECT 1 FROM memories WHERE id = v.item AND state = 'active')
                     WHEN 'skill' THEN
                       EXISTS (SELECT 1 FROM skills WHERE id = v.item AND state = 'active' AND version_id IS NOT NULL)
                     ELSE TRUE END
               ORDER BY item"#,
            kind,
            model
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|row| (row.item, numbers(&row.vector))).collect())
    }

    /// Those of the runs of this user.
    pub(crate) async fn vectors_of_runs(&self, username: &str, model: &str) -> Result<Vec<(i64, Vec<f32>)>, Error> {
        let rows = sqlx::query!(
            "SELECT item, vector FROM vectors v
             WHERE kind = 'run' AND model = ?
               AND EXISTS (SELECT 1 FROM runs r JOIN threads t ON t.id = r.thread_id JOIN oc_users u ON u.id = t.user_id
                           WHERE r.id = v.item AND u.username = ? COLLATE NOCASE)
             ORDER BY item",
            model,
            username
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|row| (row.item, numbers(&row.vector))).collect())
    }

    /// What is in use, or was confirmed and is indexed, and has no vector by this model, the oldest first, with the text
    /// that the vector is to be of.
    pub async fn missing_vectors(&self, kind: Indexed, model: &str, most: u32) -> Result<Vec<(i64, String)>, Error> {
        let rows = match kind {
            Indexed::Memory => {
                sqlx::query!(
                    r#"SELECT id AS "id!", content AS "text!: String" FROM memories m
                       WHERE state = 'active'
                         AND NOT EXISTS (SELECT 1 FROM vectors WHERE kind = 'memory' AND item = m.id AND model = ?)
                       ORDER BY id LIMIT ?"#,
                    model,
                    most
                )
                .map(|row| (row.id, row.text))
                .fetch_all(&self.pool)
                .await?
            }
            Indexed::Skill => {
                sqlx::query!(
                    r#"SELECT s.id AS "id!",
                              s.name || char(10) || v.summary || char(10) || v.documentation AS "text!: String"
                       FROM skills s JOIN skill_versions v ON v.id = s.version_id
                       WHERE s.state = 'active'
                         AND NOT EXISTS (SELECT 1 FROM vectors WHERE kind = 'skill' AND item = s.id AND model = ?)
                       ORDER BY s.id LIMIT ?"#,
                    model,
                    most
                )
                .map(|row| (row.id, row.text))
                .fetch_all(&self.pool)
                .await?
            }
            Indexed::Run => {
                sqlx::query!(
                    r#"SELECT id AS "id!: i64", aim AS "aim!: String" FROM confirmed_runs r
                       WHERE EXISTS (SELECT 1 FROM words_runs WHERE rowid = r.id)
                         AND NOT EXISTS (SELECT 1 FROM vectors WHERE kind = 'run' AND item = r.id AND model = ?)
                       ORDER BY id LIMIT ?"#,
                    model,
                    most
                )
                .map(|row| (row.id, valid::typed(&row.aim).to_owned()))
                .fetch_all(&self.pool)
                .await?
            }
            // Those never have any.
            Indexed::Message => Vec::new(),
        };
        Ok(rows)
    }
}

/// As `set_vector` has saved them.
fn numbers(vector: &[u8]) -> Vec<f32> {
    vector.as_chunks().0.iter().map(|bytes| f32::from_le_bytes(*bytes)).collect()
}
