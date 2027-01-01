//! What the prompt of each run was given of memories and skills, so that it is the same after a restart.

use std::fmt::Display;

use jiff::civil::Date;
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{Duration, OffsetDateTime};

use super::Store;
use super::changes::{Kind, Source};
use super::forecasts::expected;
use super::memories::{Memory, MemoryState};
use super::skills::{Rate, Skill, find, find_version};
use crate::config::LeaveOut;
use crate::dream::Form;
use crate::error::Error;
use crate::tools::sha256;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Given {
    pub memories: Vec<Memory>,
    /// Their names and the versions that were in use then.
    pub skills: Vec<(String, u32)>,
    /// What was expected, each with the day on which its time begins.
    pub expected: Vec<(Form, Date)>,
}

/// How many prompts something was in before it is left out of one. Without these there would be nothing to compare with.
const FEWEST_USES: i64 = 10;
/// For how long something is new in the thread in which it was saved. Whoever has just said it expects it to be known, also
/// after `/new`.
const NEW: Duration = Duration::DAY;

/// The run that looks up.
struct Reader {
    run: i64,
    thread: i64,
    created_at: OffsetDateTime,
}

/// Where and when something was saved, and what it came from.
struct Saved {
    run: Option<i64>,
    at: OffsetDateTime,
    source: Source,
}

/// What chance has made of something that a prompt would get.
struct Chance {
    /// It could be left out at all.
    possible: bool,
    /// It is, with all from its source.
    of_source: bool,
    withheld: bool,
}

impl Reader {
    /// By chance, from 0 up to 1. Always the same for a run and an item, and with the time of the run it is another one in
    /// each database.
    #[expect(clippy::cast_precision_loss, reason = "only as many bits are left as fit")]
    fn draws(&self, kind: &str, item: impl Display) -> f64 {
        const BITS: u32 = 48;
        let hash = sha256(format!("{} {} {kind} {item}", self.run, self.created_at.unix_timestamp_nanos()).as_bytes());
        let drawn = u64::from_str_radix(&hash[..BITS as usize / 4], 16).unwrap_or(u64::MAX);
        drawn as f64 / (1_u64 << BITS) as f64
    }

    /// Draws for something and for its source.
    async fn leaves_out(
        &self,
        db: &mut SqliteConnection,
        kind: &str,
        item: i64,
        saved: Saved,
        leave_out: LeaveOut,
    ) -> Result<Chance, Error> {
        let source = format!("{:?}", saved.source);
        let possible = leave_out.is_on() && self.can_do_without(db, kind, item, saved).await?;
        let of_source = possible && self.draws("source", source) < leave_out.source;
        let withheld = of_source || possible && self.draws(kind, item) < leave_out.each;
        Ok(Chance { possible, of_source, withheld })
    }

    /// Whether it may be left out: it was in enough prompts, and nobody in this conversation has reason to expect it.
    async fn can_do_without(
        &self,
        db: &mut SqliteConnection,
        kind: &str,
        item: i64,
        saved: Saved,
    ) -> Result<bool, Error> {
        let uses = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM
                 (SELECT 1 FROM shown INDEXED BY shown_item WHERE kind = ? AND item = ? AND withheld = 0 LIMIT ?)"#,
            kind,
            item,
            FEWEST_USES
        );
        if uses.fetch_one(&mut *db).await? < FEWEST_USES {
            return Ok(false);
        }
        let Some(from) = saved.run else { return Ok(true) };
        let thread =
            sqlx::query_scalar!("SELECT thread_id FROM runs WHERE id = ?", from).fetch_optional(&mut *db).await?;
        if thread != Some(self.thread) {
            return Ok(true);
        }
        if self.created_at - saved.at < NEW {
            return Ok(false);
        }
        // A run that greets begins a new conversation. This one has not ended, and if it greets, nothing was said in it yet.
        let begun = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM runs INDEXED BY runs_ended
               WHERE thread_id = ? AND id > ? AND id < ? AND ended_at IS NOT NULL AND kind = 'chat' AND hops = 0
                 AND (SELECT hidden FROM messages m WHERE m.run_id = runs.id ORDER BY m.id LIMIT 1) LIMIT 1"#,
            self.thread,
            from,
            self.run
        );
        Ok(begun.fetch_optional(db).await?.is_some())
    }
}

impl Store {
    /// Whether it was decided what the prompt of the run is given, which may be nothing.
    pub async fn has_looked_up(&self, run: i64) -> Result<bool, Error> {
        Ok(sqlx::query_scalar!(r#"SELECT looked_up AS "looked_up: bool" FROM runs WHERE id = ?"#, run)
            .fetch_one(&self.pool)
            .await?)
    }

    /// Saves what the prompt of the run is given, in this order. What was decided before stays.
    ///
    /// Each is left out by chance, to see whether runs with it go better than those without. All that comes from one source
    /// is also left out together, by one more draw for the source, so that a run with much from it is not always a run with
    /// some of it. Both are saved, and also what could have been left out: a run in which nothing could says nothing.
    pub async fn look_up(&self, run: i64, memories: &[i64], skills: &[i64], leave_out: LeaveOut) -> Result<(), Error> {
        let mut tx = self.write().await?;
        let is_on = leave_out.is_on();
        let first = sqlx::query_as!(
            Reader,
            r#"UPDATE runs SET looked_up = 1, leaves_out = ? WHERE id = ? AND NOT looked_up
               RETURNING id AS "run!", thread_id AS "thread!", created_at AS "created_at!: OffsetDateTime""#,
            is_on,
            run
        );
        let Some(reader) = first.fetch_optional(&mut *tx).await? else { return Ok(()) };
        for (item, place) in memories.iter().zip(0_i64..) {
            let saved = sqlx::query_as!(
                Saved,
                r#"SELECT run_id AS run, created_at AS "at: OffsetDateTime", source AS "source: Source"
                   FROM memories WHERE id = ?"#,
                item
            );
            let saved = saved.fetch_one(&mut *tx).await?;
            let Chance { possible, of_source, withheld } =
                reader.leaves_out(&mut tx, "memory", *item, saved, leave_out).await?;
            sqlx::query!(
                "INSERT INTO shown (run_id, kind, item, place, could_be_withheld, source_withheld, withheld)
                 VALUES (?, 'memory', ?, ?, ?, ?, ?)",
                run,
                item,
                place,
                possible,
                of_source,
                withheld
            )
            .execute(&mut *tx)
            .await?;
        }
        for (item, place) in skills.iter().zip(0_i64..) {
            let Some(Skill { current: Some(version), rate, .. }) = find(&mut tx, *item).await? else { continue };
            let saved = Saved { run: version.run_id, at: version.created_at, source: version.source };
            let Chance { possible, of_source, withheld } =
                reader.leaves_out(&mut tx, "skill", *item, saved, leave_out).await?;
            sqlx::query!(
                "INSERT INTO shown
                   (run_id, kind, item, place, version_id, met, not_met, could_be_withheld, source_withheld, withheld)
                 VALUES (?, 'skill', ?, ?, ?, ?, ?, ?, ?, ?)",
                run,
                item,
                place,
                version.id,
                rate.met,
                rate.not_met,
                possible,
                of_source,
                withheld
            )
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Whether things are left out of prompts by chance while this run works.
    pub(crate) async fn leaves_out(&self, run: i64) -> Result<bool, Error> {
        Ok(sqlx::query_scalar!(r#"SELECT leaves_out AS "leaves_out: bool" FROM runs WHERE id = ?"#, run)
            .fetch_one(&self.pool)
            .await?)
    }

    /// Whether something of this kind was left out of the prompt of the run by chance.
    pub(crate) async fn has_withheld(&self, run: i64, kind: Kind) -> Result<bool, Error> {
        let withheld = sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM shown WHERE run_id = ? AND kind = ? AND withheld) AS "withheld!: bool""#,
            run,
            kind
        );
        Ok(withheld.fetch_one(&self.pool).await?)
    }

    /// The memories that the run was given, in their order, without those that are no longer active.
    pub async fn shown_memories(&self, run: i64) -> Result<Vec<Memory>, Error> {
        Ok(sqlx::query_as!(
            Memory,
            r#"SELECT m.id AS "id!", content, state AS "state: MemoryState", source AS "source: Source",
                      stated AS "stated: bool", outside AS "outside: bool", replaced_by, m.run_id, quote,
                      created_at AS "created_at: OffsetDateTime"
               FROM shown s JOIN memories m ON m.id = s.item
               WHERE s.run_id = ? AND s.kind = 'memory' AND NOT s.withheld AND m.state = 'active' ORDER BY s.place"#,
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
            "SELECT DISTINCT item FROM shown
             WHERE run_id IN (SELECT value FROM json_each(?)) AND kind = 'memory' AND NOT withheld",
            runs
        );
        self.uncleared_among(&shown.fetch_all(&self.pool).await?).await
    }

    /// Those of these memories, each as its number and text, that may say what a text from outside wants: they have its
    /// mark, no judge that was shown all such texts has said that it did not order them, and the owner has neither approved
    /// nor edited them nor brought them back after a judge had rejected them, which takes reading them. One that a merge
    /// has made is cleared too if all were that it was made of.
    pub(crate) async fn uncleared_among(&self, memories: &[i64]) -> Result<Vec<(i64, String)>, Error> {
        uncleared_among(&mut *self.pool.acquire().await?, memories).await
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
                      SELECT version_id, FALSE FROM shown WHERE kind = 'skill' AND NOT withheld AND run_id IN these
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
            r#"SELECT content AS "text!" FROM tasks WHERE outside AND content <> ''
               UNION SELECT prompt FROM tasks WHERE outside AND prompt IS NOT NULL
               UNION SELECT content FROM memories WHERE outside AND content <> ''"#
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
               WHERE x.run_id = ? AND x.kind = 'skill' AND NOT x.withheld AND s.state = 'active' AND s.version_id IS NOT NULL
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
               WHERE s.run_id = ? AND s.kind = 'memory' AND NOT s.withheld AND m.purged_at IS NULL ORDER BY s.place"#,
            run
        )
        .fetch_all(&mut *tx)
        .await?;
        let skills = sqlx::query!(
            r#"SELECT s.name, v.version AS "version: u32" FROM shown x
               JOIN skills s ON s.id = x.item JOIN skill_versions v ON v.id = x.version_id
               WHERE x.run_id = ? AND x.kind = 'skill' AND NOT x.withheld AND s.purged_at IS NULL ORDER BY x.place"#,
            run
        )
        .fetch_all(&mut *tx)
        .await?;
        let expected = expected(&mut tx, run, true).await?;
        Ok(Given { memories, skills: skills.into_iter().map(|row| (row.name, row.version)).collect(), expected })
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

/// As [`Store::uncleared_among`], also within a transaction.
pub(super) async fn uncleared_among(db: &mut SqliteConnection, memories: &[i64]) -> Result<Vec<(i64, String)>, Error> {
    let memories = Json(memories);
    let rows = sqlx::query!(
        r#"WITH RECURSIVE origin(memory, item) AS (
             SELECT value, value FROM json_each(?)
             WHERE NOT EXISTS (SELECT 1 FROM cleared_memories WHERE id = value)
             UNION
             SELECT o.memory, part.item FROM origin o
             JOIN changed made ON made.kind = 'memory' AND made.item = o.item AND made.before IS NULL
             JOIN changes c ON c.id = made.change_id AND c.what = 'merged'
             JOIN changed part ON part.change_id = c.id AND part.kind = 'memory' AND part.item <> o.item
             WHERE NOT EXISTS (SELECT 1 FROM cleared_memories WHERE id = part.item))
           SELECT m.id AS "id!", m.content FROM memories m
           WHERE m.outside AND m.id IN (
             SELECT o.memory FROM origin o JOIN memories source ON source.id = o.item
             WHERE source.outside AND source.source <> 'merge' AND NOT (source.source = 'dream' AND EXISTS (
               SELECT 1 FROM changed made JOIN changes c ON c.id = made.change_id
               WHERE made.kind = 'memory' AND made.item = source.id AND made.before IS NULL AND c.what = 'merged')))
           ORDER BY m.id"#,
        memories
    );
    Ok(rows.fetch_all(db).await?.into_iter().map(|row| (row.id, row.content)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_in_ten_is_left_out() {
        let created_at = OffsetDateTime::UNIX_EPOCH;
        let draws = (1..=1_000).flat_map(|run| {
            let reader = Reader { run, thread: 1, created_at };
            (1..=5).flat_map(move |item| [reader.draws("memory", item), reader.draws("skill", item)])
        });
        let draws: Vec<f64> = draws.collect();
        assert_eq!(draws.len(), 10_000);
        assert!(draws.iter().all(|draw| (0.0..1.0).contains(draw)));
        let left_out = crate::config::Evolution::default().leave_out.each;
        let share = draws.iter().filter(|draw| **draw < left_out).count() as f64 / 10_000.0;
        assert!((share - 0.1).abs() <= 0.01, "{share}");
    }
}
