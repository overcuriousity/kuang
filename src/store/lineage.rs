//! What dreams were made from. A memory that two dreams were merged into comes from all that they were made from.

use std::collections::HashSet;

use sqlx::SqliteConnection;
use sqlx::types::Json;

use super::Store;
use crate::error::Error;

impl Store {
    /// Each active dream with each active memory that it was made from, the lower number first. What has taken the place of
    /// such a memory counts as that. A rule says all that its members say, so nobody is to be asked about these.
    pub(crate) async fn dreams_with_sources(&self) -> Result<HashSet<(i64, i64)>, Error> {
        let rows = sqlx::query!(
            r#"WITH RECURSIVE
                 written(memory, dream) AS (
                   SELECT item, dream_id FROM dreamt WHERE kind = 'memory'
                   UNION SELECT n.id, w.dream FROM written w JOIN memories m ON m.id = w.memory
                   JOIN memories n ON n.id = m.replaced_by AND n.source = 'dream'),
                 source(memory, dream) AS (
                   SELECT memory_id, dream_id FROM dreamt_from WHERE is_source
                   UNION SELECT m.replaced_by, s.dream FROM source s CROSS JOIN memories m ON m.id = s.memory
                   WHERE m.replaced_by IS NOT NULL
                   -- These are there again once the merge was undone.
                   UNION SELECT f.part, s.dream FROM source s CROSS JOIN merged_from f ON f.memory = s.memory)
               SELECT DISTINCT MIN(w.memory, s.memory) AS "one!: i64", MAX(w.memory, s.memory) AS "other!: i64"
               FROM written w JOIN source s ON s.dream = w.dream
               JOIN memories a ON a.id = w.memory JOIN memories b ON b.id = s.memory
               WHERE a.state = 'active' AND b.state = 'active' AND a.id <> b.id"#
        );
        Ok(rows.fetch_all(&self.pool).await?.into_iter().map(|row| (row.one, row.other)).collect())
    }

    /// For each of these memories that a dream has written, those that it was made from and that are still there, whatever
    /// their state is.
    pub(crate) async fn sources_of(&self, memories: &[i64]) -> Result<Vec<(i64, i64)>, Error> {
        let memories = Json(memories);
        let rows = sqlx::query!(
            r#"WITH RECURSIVE written(memory, part) AS (
                 SELECT m.id, m.id FROM json_each(?) j JOIN memories m ON m.id = j.value WHERE m.source = 'dream'
                 UNION SELECT w.memory, m.id FROM written w JOIN memories m ON m.replaced_by = w.part
                 WHERE m.source = 'dream')
               SELECT DISTINCT w.memory AS "memory!: i64", s.id AS "source!: i64"
               FROM written w JOIN dreamt d ON d.kind = 'memory' AND d.item = w.part
               JOIN dreamt_from f ON f.dream_id = d.dream_id AND f.is_source JOIN memories s ON s.id = f.memory_id
               WHERE s.purged_at IS NULL ORDER BY w.memory, s.id"#,
            memories
        );
        Ok(rows.fetch_all(&self.pool).await?.into_iter().map(|row| (row.memory, row.source)).collect())
    }

    /// The runs from which a dream has its text from outside, by way of what it was made from, and whether these are all.
    pub(crate) async fn runs_behind_dream(&self, memory: i64) -> Result<(Vec<i64>, bool), Error> {
        let rows = sqlx::query_scalar!(
            r#"WITH RECURSIVE behind(id) AS (
                 SELECT ?
                 UNION SELECT m.id FROM behind b CROSS JOIN memories n ON n.id = b.id AND n.source IN ('dream','merge')
                 CROSS JOIN memories m ON m.replaced_by = n.id
                 UNION SELECT f.part FROM behind b CROSS JOIN merged_from f ON f.memory = b.id
                 UNION SELECT f.memory_id FROM behind b CROSS JOIN dreamt d ON d.kind = 'memory' AND d.item = b.id
                 CROSS JOIN dreamt_from f ON f.dream_id = d.dream_id AND f.is_source)
               SELECT DISTINCT m.run_id FROM behind b JOIN memories m ON m.id = b.id
               WHERE m.outside AND m.source NOT IN ('dream','merge')"#,
            memory
        );
        let runs = rows.fetch_all(&self.pool).await?;
        let is_known = !runs.is_empty() && runs.iter().all(Option::is_some);
        Ok((runs.into_iter().flatten().collect(), is_known))
    }
}

/// A memory that a dream has written.
pub(super) struct Dreamt {
    pub(super) id: i64,
    pub(super) content: String,
    pub(super) outside: bool,
}

/// The active ones that were made from one of these, also by way of another dream or of what was merged from one. What the
/// owner has edited since is theirs.
pub(super) async fn dreamt_of(db: &mut SqliteConnection, memories: &[i64]) -> Result<Vec<Dreamt>, Error> {
    let memories = Json(memories);
    // The joins in this order, or SQLite begins each step with all dreams.
    Ok(sqlx::query_as!(
        Dreamt,
        r#"WITH RECURSIVE made(id) AS (
             SELECT value FROM json_each(?1)
             UNION SELECT n.id FROM made CROSS JOIN memories m ON m.id = made.id
             CROSS JOIN memories n ON n.id = m.replaced_by AND n.source IN ('dream','merge')
             -- Also if the merge was undone since.
             UNION SELECT w.item FROM made CROSS JOIN changed p ON p.kind = 'memory' AND p.item = made.id
             CROSS JOIN changes c ON c.id = p.change_id AND c.what = 'merged'
             CROSS JOIN changed w ON w.change_id = c.id AND w.kind = 'memory' AND w.before IS NULL
             UNION SELECT d.item FROM made CROSS JOIN dreamt_from f ON f.memory_id = made.id AND f.is_source
             CROSS JOIN dreamt d ON d.dream_id = f.dream_id AND d.kind = 'memory')
           SELECT m.id AS "id!", m.content, m.outside AS "outside: bool" FROM made CROSS JOIN memories m ON m.id = made.id
           WHERE m.source = 'dream' AND m.state = 'active' AND m.id NOT IN (SELECT value FROM json_each(?1))
           ORDER BY m.id"#,
        memories
    )
    .fetch_all(db)
    .await?)
}

/// Those of these dreams that were made from something that was taken back, or that a loop has retired because it did harm.
/// What is in `back` counts as being there.
pub(super) async fn lost_their_source(
    db: &mut SqliteConnection,
    dreams: &[i64],
    back: &[i64],
) -> Result<Vec<i64>, Error> {
    let (dreams, back) = (Json(dreams), Json(back));
    Ok(sqlx::query_scalar!(
        r#"WITH RECURSIVE behind(dream, id) AS (
             SELECT m.id, m.id FROM json_each(?1) j CROSS JOIN memories m ON m.id = j.value WHERE m.source = 'dream'
             UNION SELECT b.dream, m.id FROM behind b CROSS JOIN memories m ON m.replaced_by = b.id
             UNION SELECT b.dream, f.part FROM behind b CROSS JOIN merged_from f ON f.memory = b.id
             UNION SELECT b.dream, f.memory_id FROM behind b CROSS JOIN dreamt d ON d.kind = 'memory' AND d.item = b.id
             CROSS JOIN dreamt_from f ON f.dream_id = d.dream_id AND f.is_source)
           SELECT DISTINCT b.dream AS "dream!: i64" FROM behind b
           CROSS JOIN memories m ON m.id = b.id AND m.state = 'deleted' AND m.id <> b.dream
           CROSS JOIN changes c ON c.id = (SELECT MAX(change_id) FROM changed WHERE kind = 'memory' AND item = m.id)
           WHERE m.id NOT IN (SELECT value FROM json_each(?2)) AND (c.what = 'undone'
             OR EXISTS (SELECT 1 FROM acts WHERE change_id = c.id AND loop = 'memories' AND measured ->> 'bad' IS NOT NULL))"#,
        dreams,
        back
    )
    .fetch_all(db)
    .await?)
}

/// Notes that this memory says once more what this dream says, and comes from what that was made from.
pub(super) async fn dream_again(db: &mut SqliteConnection, dream: i64, memory: i64) -> Result<(), Error> {
    sqlx::query!(
        "INSERT INTO dreamt (dream_id, kind, item) SELECT dream_id, kind, ? FROM dreamt WHERE kind = 'memory' AND item = ?",
        memory,
        dream
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Notes that this memory is what two dreams say together.
pub(super) async fn merge_dreams(db: &mut SqliteConnection, [one, other]: [i64; 2], into: i64) -> Result<(), Error> {
    let both = Json([one, other]);
    sqlx::query!(
        "INSERT INTO dreamt (dream_id, kind, item)
         SELECT dream_id, kind, ? FROM dreamt WHERE kind = 'memory' AND item IN (SELECT value FROM json_each(?))
         ORDER BY dream_id LIMIT 1",
        into,
        both
    )
    .execute(db)
    .await?;
    Ok(())
}
