//! What a search looks through: the words of memories, skills, messages and runs, and the vectors of all but messages.
//! Both can be made again from the rows they are of.

use sqlx::SqliteConnection;

use super::Store;
use crate::error::Error;
use crate::memory::words;

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(rename_all = "snake_case")]
pub enum Indexed {
    Memory,
    Skill,
    /// Has words only.
    Message,
    /// Only runs of the owner.
    Run,
}

const KINDS: i64 = 4;

/// Where the words of an item are. Divided by `KINDS`, it gives the item, and what remains is the kind.
const fn rowid(kind: Indexed, item: i64) -> i64 {
    let kind = match kind {
        Indexed::Memory => 0,
        Indexed::Skill => 1,
        Indexed::Message => 2,
        Indexed::Run => 3,
    };
    item * KINDS + kind
}

/// For a transaction that makes the item one that can be found. The text takes the place of the one before.
pub(super) async fn set_words(db: &mut SqliteConnection, kind: Indexed, item: i64, text: &str) -> Result<(), Error> {
    let (row, text) = (rowid(kind, item), words::indexed(text));
    sqlx::query!("INSERT OR REPLACE INTO words (rowid, text) VALUES (?, ?)", row, text).execute(db).await?;
    Ok(())
}

/// For a transaction that ends that.
pub(super) async fn drop_words(db: &mut SqliteConnection, kind: Indexed, item: i64) -> Result<(), Error> {
    let row = rowid(kind, item);
    sqlx::query!("DELETE FROM words WHERE rowid = ?", row).execute(db).await?;
    Ok(())
}

impl Store {
    pub async fn set_words(&self, kind: Indexed, item: i64, text: &str) -> Result<(), Error> {
        set_words(&mut *self.pool.acquire().await?, kind, item, text).await
    }

    pub async fn drop_words(&self, kind: Indexed, item: i64) -> Result<(), Error> {
        drop_words(&mut *self.pool.acquire().await?, kind, item).await
    }

    /// The best first. `query` is made by [`words::query`]. Of memories and skills only those in use.
    pub(crate) async fn with_words(&self, kind: Indexed, query: &str, most: u32) -> Result<Vec<i64>, Error> {
        let kind_of_row = rowid(kind, 0);
        Ok(sqlx::query_scalar!(
            r#"SELECT rowid / ?2 AS "item!: i64" FROM words
               WHERE words MATCH ?1 AND rowid % ?2 = ?3
                 AND CASE ?4
                     WHEN 'memory' THEN
                       EXISTS (SELECT 1 FROM memories WHERE id = words.rowid / ?2 AND state = 'active')
                     WHEN 'skill' THEN
                       EXISTS (SELECT 1 FROM skills
                               WHERE id = words.rowid / ?2 AND state = 'active' AND version_id IS NOT NULL)
                     ELSE TRUE END
               ORDER BY bm25(words), rowid DESC LIMIT ?5"#,
            query,
            KINDS,
            kind_of_row,
            kind,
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
        let kind_of_row = rowid(Indexed::Message, 0);
        Ok(sqlx::query_scalar!(
            r#"SELECT rowid / ?2 AS "item!: i64" FROM words
               WHERE words MATCH ?1 AND rowid % ?2 = ?3 AND (?4 IS NULL OR rowid / ?2 < ?4)
                 AND EXISTS (SELECT 1 FROM messages m JOIN threads t ON t.id = m.thread_id
                                                      JOIN oc_users u ON u.id = t.user_id
                             WHERE m.id = words.rowid / ?2 AND t.origin <> 'worker'
                               AND u.username = ?5 COLLATE NOCASE)
               ORDER BY bm25(words), rowid DESC LIMIT ?6"#,
            query,
            KINDS,
            kind_of_row,
            before,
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
        let number = |bytes: &[u8; 4]| f32::from_le_bytes(*bytes);
        Ok(rows.into_iter().map(|row| (row.item, row.vector.as_chunks().0.iter().map(number).collect())).collect())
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
