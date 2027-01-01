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
                   SELECT memory_id, dream_id FROM dreamt_from
                   UNION SELECT m.replaced_by, s.dream FROM source s JOIN memories m ON m.id = s.memory
                   WHERE m.replaced_by IS NOT NULL)
               SELECT DISTINCT MIN(w.memory, s.memory) AS "one!: i64", MAX(w.memory, s.memory) AS "other!: i64"
               FROM written w JOIN source s ON s.dream = w.dream
               JOIN memories a ON a.id = w.memory JOIN memories b ON b.id = s.memory
               WHERE a.state = 'active' AND b.state = 'active' AND a.id <> b.id"#
        );
        Ok(rows.fetch_all(&self.pool).await?.into_iter().map(|row| (row.one, row.other)).collect())
    }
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
