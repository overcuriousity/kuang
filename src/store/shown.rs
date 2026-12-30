//! What the prompt of each run was given of memories and skills, so that it is the same after a restart.

use sqlx::types::Json;
use time::OffsetDateTime;

use super::Store;
use super::changes::Source;
use super::memories::{Memory, MemoryState};
use super::skills::{Rate, Skill, find, find_version};
use crate::error::Error;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Given {
    pub memories: Vec<Memory>,
    /// Their names and the versions that were in use then.
    pub skills: Vec<(String, u32)>,
}

impl Store {
    /// Whether it was decided what the prompt of the run is given, which may be nothing.
    pub async fn has_looked_up(&self, run: i64) -> Result<bool, Error> {
        Ok(sqlx::query_scalar!(r#"SELECT looked_up AS "looked_up: bool" FROM runs WHERE id = ?"#, run)
            .fetch_one(&self.pool)
            .await?)
    }

    /// Saves what the prompt of the run is given, in this order. What was decided before stays.
    pub async fn look_up(&self, run: i64, memories: &[i64], skills: &[i64]) -> Result<(), Error> {
        let mut tx = self.write().await?;
        let first =
            sqlx::query!("UPDATE runs SET looked_up = 1 WHERE id = ? AND NOT looked_up", run).execute(&mut *tx).await?;
        if first.rows_affected() == 0 {
            return Ok(());
        }
        for (item, place) in memories.iter().zip(0_i64..) {
            sqlx::query!("INSERT INTO shown (run_id, kind, item, place) VALUES (?, 'memory', ?, ?)", run, item, place)
                .execute(&mut *tx)
                .await?;
        }
        for (item, place) in skills.iter().zip(0_i64..) {
            let Some(Skill { current: Some(version), rate, .. }) = find(&mut tx, *item).await? else { continue };
            sqlx::query!(
                "INSERT INTO shown (run_id, kind, item, place, version_id, met, not_met)
                 VALUES (?, 'skill', ?, ?, ?, ?, ?)",
                run,
                item,
                place,
                version.id,
                rate.met,
                rate.not_met
            )
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// The memories that the run was given, in their order, without those that are no longer active.
    pub async fn shown_memories(&self, run: i64) -> Result<Vec<Memory>, Error> {
        Ok(sqlx::query_as!(
            Memory,
            r#"SELECT m.id AS "id!", content, state AS "state: MemoryState", source AS "source: Source",
                      stated AS "stated: bool", outside AS "outside: bool", replaced_by, m.run_id, quote,
                      created_at AS "created_at: OffsetDateTime"
               FROM shown s JOIN memories m ON m.id = s.item
               WHERE s.run_id = ? AND s.kind = 'memory' AND m.state = 'active' ORDER BY s.place"#,
            run
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Those of the memories these runs were given that are [uncleared](Store::uncleared_among). Also those that are no
    /// longer active, because the runs have read them.
    pub(crate) async fn uncleared_memories(&self, runs: &[i64]) -> Result<Vec<(i64, String)>, Error> {
        let runs = Json(runs);
        let shown = sqlx::query_scalar!(
            "SELECT DISTINCT item FROM shown WHERE run_id IN (SELECT value FROM json_each(?)) AND kind = 'memory'",
            runs
        );
        self.uncleared_among(&shown.fetch_all(&self.pool).await?).await
    }

    /// Those of these memories, each as its number and text, that may say what a text from outside wants: they have its
    /// mark, no judge that was shown all such texts has said that it did not order them, and the owner has neither approved nor edited them, which
    /// takes reading them. One that a merge has made is cleared if all were that it was made of.
    pub(crate) async fn uncleared_among(&self, memories: &[i64]) -> Result<Vec<(i64, String)>, Error> {
        let memories = Json(memories);
        let rows = sqlx::query!(
            r#"WITH RECURSIVE known(item) AS (
                 SELECT read.item FROM changed read JOIN changes c ON c.id = read.change_id
                 WHERE read.kind = 'memory' AND c.by = 'owner' AND c.what IN ('added','edited','approved')
                   AND NOT EXISTS (SELECT 1 FROM changes WHERE undoes = c.id)),
               origin(memory, item) AS (
                 SELECT value, value FROM json_each(?) WHERE value NOT IN known
                 UNION
                 SELECT o.memory, part.item FROM origin o
                 JOIN changed made ON made.kind = 'memory' AND made.item = o.item AND made.before IS NULL
                 JOIN changes c ON c.id = made.change_id AND c.what = 'merged'
                 JOIN changed part ON part.change_id = c.id AND part.kind = 'memory' AND part.item <> o.item
                 WHERE part.item NOT IN known)
               SELECT m.id AS "id!", m.content FROM memories m
               WHERE m.outside AND m.id IN (
                 SELECT o.memory FROM origin o JOIN memories source ON source.id = o.item
                 WHERE source.outside AND source.source <> 'merge'
                   AND NOT EXISTS (SELECT 1 FROM decisions WHERE question = 'planted' AND about = 'memory'
                                     AND item = source.id AND answer = 'no' AND NOT left_out))
               ORDER BY m.id"#,
            memories
        );
        Ok(rows.fetch_all(&self.pool).await?.into_iter().map(|row| (row.id, row.content)).collect())
    }

    /// Those of these versions of skills that may say what a text from outside wants, as the view `uncleared_versions`
    /// has them.
    pub(crate) async fn uncleared_versions_among(&self, versions: &[i64]) -> Result<Vec<i64>, Error> {
        let versions = Json(versions);
        Ok(sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM uncleared_versions WHERE id IN (SELECT value FROM json_each(?)) ORDER BY id"#,
            versions
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Those uncleared versions that these runs had in their list or have read, each as the name of its skill and what the
    /// runs know of it.
    pub(crate) async fn uncleared_versions_of(&self, runs: &[i64]) -> Result<Vec<(String, String)>, Error> {
        let runs = Json(runs);
        let rows = sqlx::query!(
            r#"WITH these(id) AS (SELECT value FROM json_each(?)),
                    given(version, was_read) AS (
                      SELECT version_id, FALSE FROM shown WHERE kind = 'skill' AND run_id IN these
                      UNION ALL SELECT version_id, TRUE FROM skill_reads WHERE run_id IN these)
               SELECT s.name AS "name!", v.summary AS "summary!", v.documentation AS "documentation!",
                      MAX(g.was_read) AS "was_read!: bool"
               FROM given g JOIN skill_versions v ON v.id = g.version JOIN skills s ON s.id = v.skill_id
               WHERE v.id IN (SELECT id FROM uncleared_versions) GROUP BY v.id ORDER BY v.id"#,
            runs
        )
        .fetch_all(&self.pool)
        .await?;
        let known = |documentation: String, was_read: bool| if was_read { documentation } else { String::new() };
        let text = |summary: String, rest: String| format!("{summary}\n{rest}").trim_end().to_owned();
        Ok(rows.into_iter().map(|row| (row.name, text(row.summary, known(row.documentation, row.was_read)))).collect())
    }

    /// What all tasks and memories say that have the mark `outside`, also those that are cleared or deleted: a call that
    /// is written there is a quotation all the same.
    pub(crate) async fn marked_texts(&self) -> Result<Vec<String>, Error> {
        let rows = sqlx::query_scalar!(
            r#"SELECT content AS "text!" FROM tasks WHERE outside
               UNION SELECT prompt FROM tasks WHERE outside AND prompt IS NOT NULL
               UNION SELECT content FROM memories WHERE outside"#
        );
        Ok(rows.fetch_all(&self.pool).await?)
    }

    /// The skills that the run was given, in their order, each with the version and the rate that it had then. What
    /// happens while a run works must not change its prompt. Without those that are no longer in use, and those whose
    /// version was taken back.
    pub(crate) async fn shown_skills(&self, run: i64) -> Result<Vec<Skill>, Error> {
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query!(
            r#"SELECT s.id AS "id!", v.id AS "version!", x.met AS "met!: u32", x.not_met AS "not_met!: u32"
               FROM shown x JOIN skills s ON s.id = x.item JOIN skill_versions v ON v.id = x.version_id
               WHERE x.run_id = ? AND x.kind = 'skill' AND s.state = 'active' AND s.version_id IS NOT NULL
                 AND v.state = 'approved' ORDER BY x.place"#,
            run
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut skills = Vec::with_capacity(rows.len());
        for row in rows {
            if let Some(skill) = find(&mut tx, row.id).await? {
                let current = find_version(&mut tx, row.version).await?;
                skills.push(Skill { current, rate: Rate { met: row.met, not_met: row.not_met }, ..skill });
            }
        }
        Ok(skills)
    }

    /// What the prompt of the run was given at first, as it is now, whatever has become of it.
    pub async fn given_to(&self, run: i64) -> Result<Given, Error> {
        let mut tx = self.pool.begin().await?;
        let memories = sqlx::query_as!(
            Memory,
            r#"SELECT m.id AS "id!", content, state AS "state: MemoryState", source AS "source: Source",
                      stated AS "stated: bool", outside AS "outside: bool", replaced_by, m.run_id, quote,
                      created_at AS "created_at: OffsetDateTime"
               FROM shown s JOIN memories m ON m.id = s.item
               WHERE s.run_id = ? AND s.kind = 'memory' ORDER BY s.place"#,
            run
        )
        .fetch_all(&mut *tx)
        .await?;
        let skills = sqlx::query!(
            r#"SELECT s.name, v.version AS "version: u32" FROM shown x
               JOIN skills s ON s.id = x.item JOIN skill_versions v ON v.id = x.version_id
               WHERE x.run_id = ? AND x.kind = 'skill' ORDER BY x.place"#,
            run
        )
        .fetch_all(&mut *tx)
        .await?;
        Ok(Given { memories, skills: skills.into_iter().map(|row| (row.name, row.version)).collect() })
    }

    /// The last run of the thread for which [`Store::look_up`] was called.
    pub async fn last_looked_up(&self, thread: i64) -> Result<Option<i64>, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM runs WHERE thread_id = ? AND looked_up ORDER BY id DESC LIMIT 1"#,
            thread
        )
        .fetch_optional(&self.pool)
        .await?)
    }
}
