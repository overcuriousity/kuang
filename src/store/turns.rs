use sqlx::types::Json;
use time::OffsetDateTime;

use super::messages::{MessageRow, final_answer, first_answer_stands};
use super::runs::StepRow;
use super::{
    Beginning, Flag, Message, Role, Run, RunKind, RunStatus, Step, StepKind, StepStatus, Store, ToolCall, Turn,
    Verdict, VerdictSource,
};
use crate::error::Error;

impl Store {
    /// The newest turns of the thread before the run `before`, at most `limit`, the oldest first.
    pub async fn turns_before(&self, thread: i64, before: i64, limit: u32) -> Result<Vec<Turn>, Error> {
        let mut runs = sqlx::query_as!(
            Run,
            r#"SELECT id AS "id!", thread_id, kind AS "kind: RunKind", status AS "status: RunStatus",
                      verdict AS "verdict: Verdict", verdict_source AS "verdict_source: VerdictSource", error,
                      outside AS "outside: bool", hops AS "hops: u32",
                      rounds AS "rounds: u32", tokens AS "tokens: u64", active_ms AS "active_ms: u64",
                      created_at AS "created_at: OffsetDateTime", ended_at AS "ended_at: OffsetDateTime"
               FROM runs WHERE thread_id = ? AND id < ? ORDER BY id DESC LIMIT ?"#,
            thread,
            before,
            limit
        )
        .fetch_all(&self.pool)
        .await?;
        runs.reverse();
        self.turns(thread, runs).await
    }

    pub async fn turn(&self, run: i64) -> Result<Turn, Error> {
        let run = self.run(run).await?;
        self.turns(run.thread_id, vec![run]).await?.pop().ok_or(Error::Impossible)
    }

    /// The runs have to come from this thread, in order and without a gap.
    async fn turns(&self, thread: i64, runs: Vec<Run>) -> Result<Vec<Turn>, Error> {
        let (Some(first), Some(last)) = (runs.first().map(|run| run.id), runs.last().map(|run| run.id)) else {
            return Ok(Vec::new());
        };
        let messages = sqlx::query_as!(
            MessageRow,
            r#"SELECT id AS "id!", thread_id, run_id, role AS "role: Role", content,
                      tool_calls AS "tool_calls: Json<Vec<ToolCall>>", call_id, hidden AS "hidden: bool",
                      outside AS "outside: bool", correction AS "correction: bool", created_at AS "created_at: OffsetDateTime"
               FROM messages WHERE run_id BETWEEN ? AND ? AND thread_id = ? AND role <> 'tool' ORDER BY run_id, id"#,
            first,
            last,
            thread
        )
        .fetch_all(&self.pool)
        .await?;
        let steps = sqlx::query_as!(
            StepRow,
            r#"SELECT id AS "id!", run_id, seq, kind AS "kind: StepKind", status AS "status: StepStatus", name,
                      call_id, input AS "input: Json<serde_json::Value>", why, NULL AS "output: String", backend,
                      tokens_in AS "tokens_in: u32", tokens_out AS "tokens_out: u32", outside AS "outside: bool",
                      corrected AS "corrected: bool",
                      started_at AS "started_at: OffsetDateTime", ended_at AS "ended_at: OffsetDateTime"
               FROM steps WHERE run_id BETWEEN ? AND ? AND run_id IN (SELECT id FROM runs WHERE thread_id = ?)
               ORDER BY run_id, seq"#,
            first,
            last,
            thread
        )
        .fetch_all(&self.pool)
        .await?;
        let files = self.files_between(thread, first, last).await?;
        let beginning = self.beginning(thread).await?;
        let flags = self.flagged(&runs.iter().map(|run| run.id).collect::<Vec<_>>()).await?;

        let mut messages = messages.into_iter().map(Message::from).peekable();
        let mut steps = steps.into_iter().map(Step::from).peekable();
        let mut files = files.into_iter().peekable();
        Ok(runs
            .into_iter()
            .map(|run| {
                let messages: Vec<Message> =
                    std::iter::from_fn(|| messages.next_if(|message| message.run_id <= run.id)).collect();
                let steps: Vec<Step> = std::iter::from_fn(|| steps.next_if(|step| step.run_id <= run.id)).collect();
                Turn {
                    flags: standing(&flags, &messages, &steps),
                    messages,
                    steps,
                    files: std::iter::from_fn(|| files.next_if(|file| file.run <= run.id)).collect(),
                    begins: beginning.filter(|(first, _)| *first == run.id).map(|(_, why)| why),
                    run,
                }
            })
            .collect())
    }

    /// The first run that the model still sees something of, if there are others before it.
    async fn beginning(&self, thread: i64) -> Result<Option<(i64, Beginning)>, Error> {
        let row = sqlx::query!(
            r#"SELECT id AS "id!",
                      EXISTS (SELECT 1 FROM summaries WHERE thread_id = ?1 AND active) AS "summarised!: bool"
               FROM runs WHERE id = (SELECT MIN(run_id) FROM messages WHERE thread_id = ?1 AND archived_at IS NULL)
               AND EXISTS (SELECT 1 FROM runs earlier WHERE earlier.thread_id = ?1 AND earlier.id < runs.id)"#,
            thread
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| (row.id, if row.summarised { Beginning::Summarised } else { Beginning::StartedOver })))
    }
}

/// Those of the last answer in these messages of a run. While a correction is being written, the one before it stands,
/// until a call has ended well.
fn standing(flags: &[Flag], messages: &[Message], steps: &[Step]) -> Vec<Flag> {
    let of_run = |flag: &&Flag| messages.iter().any(|message| message.id == flag.message);
    if !flags.iter().any(|flag| of_run(&flag)) {
        return Vec::new();
    }
    let answer = final_answer(messages.to_vec(), first_answer_stands(steps)).map(|answer| answer.message);
    flags.iter().filter(|flag| Some(flag.message) == answer).copied().collect()
}
