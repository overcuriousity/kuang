//! Asks what becomes of a task whose last runs have all missed their aim: it goes on, gets another text, or is paused.
//! Without an answer that can be used it is paused, because it would go on using up tokens with nobody there to notice.

use std::sync::Arc;
use std::time::Instant;

use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::checks::{Asked, Decider, Matter};
use crate::engine::Engine;
use crate::error::Error;
use crate::evolution::asking::answered;
use crate::llm::Pool;
use crate::memory::asking::{Asker, LONGEST, Question};
use crate::memory::librarian::{Did, Job, Planned};
use crate::store::decisions::Judged;
use crate::store::{Missed, NewText, Next, Store, Task, Verdict};
use crate::tools::effect::told_to_judge;
use crate::tools::path::{marked, readable, without_marks};
use crate::tools::planted::{View, is_entry_planted};
use crate::tools::redact::Redactor;
use crate::tools::shorten;

/// Of each result.
const RESULT_CHARS: usize = 2_000;
/// Of a new text, unless the one before was longer.
const MOST_CHARS: usize = 4_000;
const MAX_TOKENS: u32 = 4096;
const TOO_LONG: &str = "A task and its results do not fit the model. Check context_size of its backend.";
const END: &str = "Write the new text of the task. Answer with JSON only.";

pub struct TasksParts {
    pub store: Store,
    pub owner: String,
    pub decider: Arc<Decider>,
    /// Those of the role `memory`, which write the new text.
    pub backends: Pool,
    /// The whole system prompt for that.
    pub prompt: String,
    pub redactor: Redactor,
    /// Tells the chat of a task what was done.
    pub engine: Arc<Engine>,
    pub timezone: String,
}

pub struct Tasks {
    parts: TasksParts,
    planned: Planned<Missed>,
}

/// What a judge and a model are shown.
struct Shown {
    text: String,
    /// The runs with text from outside, the newest first.
    outside: Vec<View>,
    newest_outside: Option<i64>,
}

impl Tasks {
    pub fn new(parts: TasksParts) -> Self {
        Self { parts, planned: Planned::default() }
    }

    async fn shown(&self, Missed { task, runs }: &Missed) -> Result<Shown, Error> {
        let TasksParts { store, owner, timezone, .. } = &self.parts;
        let clean = |text: &str| without_marks(&readable(text));
        let work = clean(&told_to_judge(task, timezone));
        let source = format!("task {}", task.id);
        let mut text = format!("The task:\n{}", if task.is_uncleared() { marked(&source, &work) } else { work });
        let (mut outside, mut newest_outside) = (Vec::new(), None);
        for (at, id) in runs.iter().enumerate() {
            let Some((run, answer)) = answered(store, owner, *id).await? else { continue };
            let worker = store.worker(*id).await?;
            let result = shorten(&clean(&answer.text), RESULT_CHARS);
            let reason = worker.and_then(|worker| worker.reason).map(|reason| clean(&reason)).unwrap_or_default();
            let said = format!("{result}\nWhy: {reason}");
            let said = if run.outside { marked(&format!("run {id}"), &said) } else { said };
            let verdict = if run.verdict == Verdict::Blocked { "blocked" } else { "not_met" };
            let which = if at == 0 { "The last run".to_owned() } else { format!("The run {at} before that") };
            text.push_str(&format!("\n\n{which}, {verdict}:\n{said}"));
            if run.outside {
                newest_outside = newest_outside.or(Some(*id));
                outside.push(View::of(store, &run).await?);
            }
        }
        Ok(Shown { text, outside, newest_outside })
    }

    /// Nothing if the model gives none that can be used.
    async fn new_text(&self, task: &Task, shown: &str) -> Result<Option<String>, Error> {
        let TasksParts { store, backends, prompt, redactor, .. } = &self.parts;
        let schema = schema();
        let asker = Asker { backends, redactor, too_long: TOO_LONG };
        let asked = Question {
            system: prompt,
            text: format!("{}\n\n{END}", redactor.clean_hidden(shown)),
            schema: &schema,
            max_tokens: backends.longest_answer(MAX_TOKENS),
            tried: false,
        };
        let object = match asker.ask(asked).await? {
            Ok(answer) => answer.object,
            Err(failure) => {
                tracing::warn!(task = task.id, why = failure.sentence, "no new text for a task was written");
                None
            }
        };
        // Reading the JSON can have uncovered a secret that was written with escapes.
        let text = object.and_then(|object| Some(redactor.clean_hidden(&readable(object["text"].as_str()?))));
        let text = text.map(|text| text.trim().to_owned()).unwrap_or_default();
        let before = work(task);
        let is_fit = !text.is_empty()
            && text != before.trim()
            && text.chars().count() <= before.chars().count().max(MOST_CHARS)
            && !store.was_undone(task.id, &text).await?;
        Ok(is_fit.then_some(text))
    }

    /// With what judges have said on the way.
    async fn decide(&self, missed: &Missed) -> Result<(Next, Vec<Judged>), Error> {
        let TasksParts { decider, redactor, timezone, .. } = &self.parts;
        let Missed { task, runs } = missed;
        let Shown { text: shown, outside, newest_outside } = self.shown(missed).await?;
        let asked = [Asked { matter: Matter::MissedTask, about: "" }];
        let Some(decided) = decider.ask(&shown, &asked, LONGEST).await.pop().flatten() else {
            return Ok((Next::Pause, Vec::new()));
        };
        let answer = decided.answer.clone();
        let mut judged = vec![decider.judged(decided)];
        if answer == Matter::CONTINUE {
            return Ok((Next::Continue, judged));
        }
        if answer != Matter::REWRITE {
            return Ok((Next::Pause, judged));
        }
        let Some(text) = self.new_text(task, &shown).await? else { return Ok((Next::Pause, judged)) };
        let run = newest_outside.unwrap_or(runs[0]);
        if outside.is_empty() && !task.is_uncleared() {
            let new = NewText { text, outside: task.outside, cleared: task.cleared, run };
            return Ok((Next::Rewrite(new), judged));
        }
        let mut new = task.clone();
        if new.prompt.is_some() {
            new.prompt = Some(text.clone())
        } else {
            new.content.clone_from(&text)
        }
        let entry = (format!("task {}", task.id), work(task).to_owned());
        let asked = told_to_judge(&new, timezone);
        let is_known = !task.is_uncleared();
        let planted = is_entry_planted(decider, redactor, &asked, entry, outside, is_known, LONGEST).await;
        let cleared = planted.as_ref().is_some_and(Judged::clears);
        let is_planted = planted.as_ref().is_some_and(|planted| planted.decided.is_yes());
        judged.extend(planted);
        let next = if is_planted { Next::Pause } else { Next::Rewrite(NewText { text, outside: true, cleared, run }) };
        Ok((next, judged))
    }
}

impl Job for Tasks {
    fn name(&self) -> &'static str {
        "loop of tasks"
    }

    async fn wants_model(&self, now: OffsetDateTime) -> Result<bool, Error> {
        let missed = self.parts.store.next_missed(&self.parts.owner).await?;
        let is_there = missed.is_some();
        self.planned.keep(now, missed);
        Ok(is_there)
    }

    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        let started = Instant::now();
        let TasksParts { store, owner, engine, .. } = &self.parts;
        let missed = match self.planned.take(now) {
            Some(missed) => missed,
            None => store.next_missed(owner).await?,
        };
        let Some(missed) = missed else { return Ok(Did::Nothing) };
        let (next, judged) = self.decide(&missed).await?;
        let changes = store.end_missed(&missed, owner, &judged, &next, now + started.elapsed()).await?;
        for notice in &changes.notices {
            engine.send_notice(notice);
        }
        for thread in changes.touched {
            engine.send_background(thread);
        }
        tracing::info!(task = missed.task.id, ?next, "a task that keeps missing its aim was decided about");
        Ok(Did::Something)
    }
}

/// What a worker is to do.
fn work(task: &Task) -> &str {
    task.prompt.as_deref().filter(|prompt| !prompt.trim().is_empty()).unwrap_or(&task.content)
}

fn schema() -> Value {
    json!({
        "type": "object", "required": ["text"], "additionalProperties": false,
        "properties": {"text": {"type": "string"}},
    })
}
