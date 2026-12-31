//! Asks what becomes of a task whose last runs have all missed their aim: it goes on, gets another text, or is paused.
//! Without an answer that can be used it is paused, because otherwise it would go on using up tokens with nobody there to
//! notice. A model that is away is waited for.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::checks::{Asked, Decider, Matter};
use crate::engine::Engine;
use crate::error::Error;
use crate::evolution::asking::answered;
use crate::evolution::rules::TASK_REWRITES;
use crate::llm::{LlmError, Pool};
use crate::memory::asking::{Asker, LONGEST, Question};
use crate::memory::librarian::{Did, Job, Planned};
use crate::memory::valid::sameness;
use crate::store::decisions::Judged;
use crate::store::{Cause, Earlier, Led, Missed, NewText, Next, Store, Task, Verdict};
use crate::tools::effect::told_to_judge;
use crate::tools::path::{marked, one_line, readable, without_marks};
use crate::tools::planted::{View, is_entry_planted};
use crate::tools::redact::Redactor;
use crate::tools::shorten;

/// Of each result.
const RESULT_CHARS: usize = 2_000;
/// How many of the texts that the task had before are shown, and how much of each.
const EARLIER_SHOWN: usize = 5;
const EARLIER_CHARS: usize = 1_000;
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
    /// The runs of the last request that failed while its model was away. Only in memory, because after a restart it may
    /// fail once more.
    failed: Mutex<Option<Vec<i64>>>,
}

/// What a judge and a model are shown.
struct Shown {
    text: String,
    /// The missed runs with something from outside, the newest first.
    outside: Vec<i64>,
}

/// An answer or a text, or that there was none of use.
type Given<T> = Result<Option<T>, Error>;

impl Tasks {
    pub fn new(parts: TasksParts) -> Self {
        Self { parts, planned: Planned::default(), failed: Mutex::default() }
    }

    async fn shown(&self, Missed { task, runs, earlier, .. }: &Missed) -> Result<Shown, Error> {
        let TasksParts { store, owner, timezone, .. } = &self.parts;
        let clean = |text: &str| without_marks(&readable(text));
        let source = format!("task {}", task.id);
        let part = |text: String, outside: bool| if outside { marked(&source, &text) } else { text };
        let mut text = format!("The task:\n{}", part(clean(&told_to_judge(task, timezone)), task.is_uncleared()));
        if !earlier.is_empty() {
            let line = |earlier: &Earlier| {
                format!("\n- {}", part(shorten(&clean(&one_line(&earlier.text)), EARLIER_CHARS), earlier.outside))
            };
            let lines: String = earlier.iter().take(EARLIER_SHOWN).map(line).collect();
            text.push_str(&format!("\n\nTexts that the task had before:{lines}"));
        }
        let mut outside = Vec::new();
        for (at, id) in runs.iter().enumerate() {
            let is_outside = store.run(*id).await?.outside;
            if is_outside {
                outside.push(*id);
            }
            let worker = store.worker(*id).await?;
            let result = answered(store, owner, *id).await?.map(|(_, answer)| answer.text).unwrap_or_default();
            let result = shorten(&clean(&result), RESULT_CHARS);
            let reason = worker.as_ref().and_then(|worker| worker.reason.as_deref()).map(clean).unwrap_or_default();
            let said = format!("{result}\nWhy: {reason}");
            let said = if is_outside { marked(&format!("run {id}"), &said) } else { said };
            let is_blocked = worker.is_some_and(|worker| worker.run.verdict == Verdict::Blocked);
            let verdict = if is_blocked { "blocked" } else { "not_met" };
            let which = if at == 0 { "The last run".to_owned() } else { format!("The run {at} before that") };
            text.push_str(&format!("\n\n{which}, {verdict}:\n{said}"));
        }
        Ok(Shown { text, outside })
    }

    /// Whether a request about these runs has failed before while its model was away.
    fn has_failed(&self, missed: &Missed) -> bool {
        self.failed.lock().unwrap_or_else(PoisonError::into_inner).as_ref() == Some(&missed.runs)
    }

    /// An error if the model is only away, which says nothing about the task, so that it is asked again after a pause.
    /// Not twice in a row if it was there before it was asked: then the text may be what ends it each time.
    async fn unless_away(&self, missed: &Missed, asker: &Asker<'_>, failure: &LlmError) -> Result<(), Error> {
        let is_refused = matches!(failure, LlmError::RateLimited { .. } | LlmError::Unauthorized);
        if !is_refused && (self.has_failed(missed) || asker.is_about_the_text(failure).await) {
            return Ok(());
        }
        *self.failed.lock().unwrap_or_else(PoisonError::into_inner) = Some(missed.runs.clone());
        Err(Error::Endpoint(asker.redactor.clean(&failure.to_string())))
    }

    async fn choice(&self, missed: &Missed, shown: &str) -> Given<Judged> {
        let decider = &self.parts.decider;
        let asked = [Asked { matter: Matter::MissedTask, about: "" }];
        let (mut decided, failure) = decider.ask_or_fail(shown, &asked, LONGEST).await;
        let decided = decided.pop().flatten();
        if let Some(failure) = failure.filter(|_| decided.is_none()) {
            self.unless_away(missed, &decider.asker(), &failure).await?;
        }
        Ok(decided.map(|decided| decider.judged(decided)))
    }

    /// Nothing if the model gives none that can be used, or one that the task has or had.
    async fn new_text(&self, missed: &Missed, shown: &str) -> Given<String> {
        let TasksParts { backends, prompt, redactor, .. } = &self.parts;
        let schema = schema();
        let asker = Asker { backends, redactor, too_long: TOO_LONG };
        let asked = Question {
            system: prompt,
            text: format!("{}\n\n{END}", redactor.clean_hidden(shown)),
            schema: &schema,
            max_tokens: backends.longest_answer(MAX_TOKENS),
            tried: self.has_failed(missed),
        };
        let object = match asker.ask(asked).await? {
            Ok(answer) => answer.object,
            Err(failure) => {
                self.unless_away(missed, &asker, &failure.error).await?;
                tracing::warn!(task = missed.task.id, why = failure.sentence, "no new text for a task was written");
                None
            }
        };
        // Reading the JSON can have uncovered a secret that was written with escapes.
        let text = object.and_then(|object| Some(redactor.clean_hidden(&readable(object["text"].as_str()?))));
        let text = text.map(|text| text.trim().to_owned()).unwrap_or_default();
        let before = work(&missed.task);
        let mut had = missed.earlier.iter().map(|earlier| earlier.text.as_str()).chain([before]);
        let is_fit = !text.is_empty()
            && had.all(|had| sameness(had) != sameness(&text))
            && text.chars().count() <= before.chars().count().max(MOST_CHARS);
        Ok(is_fit.then_some(text))
    }

    /// With what judges have said on the way.
    async fn decide(&self, missed: &Missed) -> Result<(Next, Vec<Judged>), Error> {
        let Missed { task, runs, rewrites, .. } = missed;
        if *rewrites >= TASK_REWRITES {
            return Ok((Next::Pause(Cause::Tried), Vec::new()));
        }
        // Before the text, because that may end the judge, and then nobody could say whose fault it was.
        if self.has_failed(missed) {
            self.parts.decider.asker().is_there().await?;
        }
        let Shown { text: shown, outside } = self.shown(missed).await?;
        let Some(choice) = self.choice(missed, &shown).await? else {
            return Ok((Next::Pause(Cause::NoAnswer), Vec::new()));
        };
        let answer = choice.decided.answer.clone();
        let mut judged = vec![choice];
        if answer == Matter::CONTINUE {
            return Ok((Next::Continue, judged));
        }
        if answer != Matter::REWRITE {
            return Ok((Next::Pause(Cause::Judged), judged));
        }
        let Some(text) = self.new_text(missed, &shown).await? else {
            return Ok((Next::Pause(Cause::NoText), judged));
        };
        let is_earlier_outside = missed.earlier.iter().any(|earlier| earlier.outside);
        if outside.is_empty() && !task.is_uncleared() && !is_earlier_outside {
            let run = runs.first().copied();
            let new = NewText { text, outside: task.outside, cleared: task.cleared, run, from: Vec::new() };
            return Ok((Next::Rewrite(new), judged));
        }
        let (planted, run, from) = self.planted(missed, &text, outside).await?;
        let next = match &planted {
            None => Next::Pause(Cause::Unsure),
            Some(planted) if planted.decided.is_yes() => Next::Pause(Cause::Steered),
            Some(planted) => Next::Rewrite(NewText { text, outside: true, cleared: planted.clears(), run, from }),
        };
        judged.extend(planted);
        Ok((next, judged))
    }

    /// Whether the new text does what a text from outside wants, that is, one that these runs had or that has led to a text
    /// of the task. With the run that it was made of and all of those.
    async fn planted(
        &self,
        missed: &Missed,
        text: &str,
        outside: Vec<i64>,
    ) -> Result<(Option<Judged>, Option<i64>, Vec<i64>), Error> {
        let TasksParts { store, decider, redactor, timezone, .. } = &self.parts;
        let Missed { task, runs, earlier, .. } = missed;
        let newest = outside.first().or(runs.first()).copied();
        let mut from = BTreeSet::from_iter(outside);
        let mut texts = vec![work(task)];
        let mut is_known = true;
        let mut add = |led: &Led| {
            from.extend(&led.runs);
            is_known &= led.is_known;
        };
        if task.is_uncleared() {
            add(&store.led_to(task.id).await?);
        }
        for earlier in earlier.iter().take(EARLIER_SHOWN).filter(|earlier| earlier.outside) {
            add(&earlier.led);
            texts.push(&earlier.text);
        }
        let mut views = Vec::with_capacity(from.len());
        for run in &from {
            views.push(View::of(store, &store.run(*run).await?).await?);
        }
        let mut new = task.clone();
        if new.prompt.is_some() {
            new.prompt = Some(text.to_owned());
        } else {
            text.clone_into(&mut new.content);
        }
        let entry = (format!("task {}", task.id), texts.join("\n"));
        let asked = told_to_judge(&new, timezone);
        let (planted, failure) = is_entry_planted(decider, redactor, &asked, entry, views, is_known, LONGEST).await;
        if let Some(failure) = failure.filter(|_| planted.is_none()) {
            self.unless_away(missed, &decider.asker(), &failure).await?;
        }
        Ok((planted, newest.filter(|_| is_known), from.into_iter().collect()))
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
        *self.failed.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let Some(changes) = changes else { return Ok(Did::Something) };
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
