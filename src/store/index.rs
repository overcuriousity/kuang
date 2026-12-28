//! What a search looks through: the words of memories, skills, messages and runs, and the vectors of all but messages.
//! Both can be made again from the rows they are of.

use sqlx::SqliteConnection;

use super::Store;
use crate::error::Error;
use crate::memory::words;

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
    let text = words::indexed(text);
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

    /// Messages in the conversations of this user, the best first. With `before`, only those older than that message.
    pub(crate) async fn messages_with_words(
        &self,
        username: &str,
        query: &str,
        before: Option<i64>,
        most: u32,
    ) -> Result<Vec<i64>, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT rowid AS "item!: i64" FROM words_messages w
               WHERE words_messages MATCH ?1 AND (?2 IS NULL OR rowid < ?2)
                 AND EXISTS (SELECT 1 FROM messages m JOIN threads t ON t.id = m.thread_id
                                                      JOIN oc_users u ON u.id = t.user_id
                             WHERE m.id = w.rowid AND t.origin <> 'worker' AND u.username = ?3 COLLATE NOCASE)
               ORDER BY bm25(words_messages), rowid DESC LIMIT ?4"#,
            query,
            before,
            username,
            most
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

    /// Those that this model has made. Of memories and skills only those in use: the others keep theirs, for the case
    /// that they come back. Of runs those of everybody.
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

    /// What is in use and has no vector by this model, the oldest first, with the text that the vector is to be of.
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
            // Messages never have any, and no run is indexed yet.
            Indexed::Message | Indexed::Run => Vec::new(),
        };
        Ok(rows)
    }
}

/// As `set_vector` has saved them.
fn numbers(vector: &[u8]) -> Vec<f32> {
    vector.as_chunks().0.iter().map(|bytes| f32::from_le_bytes(*bytes)).collect()
}
