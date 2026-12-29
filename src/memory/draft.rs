//! Writes a skill from several confirmed runs that were for the same kind of work: one request with their full steps, and
//! one transaction for what came of it.
//!
//! The steps can have anything in them, also from outside, and nobody has asked for it. So what is written waits for the
//! owner.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use oc_kit::OcError;
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use tokio::sync::Mutex;

use crate::checks::{Evidence, calls, experience};
use crate::error::Error;
use crate::llm::{Pool, estimate};
use crate::memory::alike::{Compared, FEWEST_RUNS};
use crate::memory::asking::{Answer, Asker, NO_ANSWER, Question};
use crate::memory::embed::Embedder;
use crate::memory::librarian::{Did, Doubts, Job, Planned};
use crate::memory::valid::{self, SkillText, sameness};
use crate::store::drafts::{Comparable, Confirmed, Drafted, Group, NO_STEPS, Tried};
use crate::store::index::Indexed;
use crate::store::skills::SkillFilter;
use crate::store::{Store, Usage};
use crate::tools::redact::Redactor;

/// How long a run can be one to learn from, and for how long nothing is made of what is like the runs of a draft. A daily
/// task would otherwise ask the owner every three days.
const LONGEST_AGO: Duration = Duration::days(90);
/// After that, words do for a vector that is missing while the endpoint does not answer. One that is gone for good must
/// not end all drafts.
const LONGEST_WAIT: Duration = Duration::DAY;
/// Of the skills that are there.
const MOST_SKILLS: u32 = 100;

/// Of what the model is given, if it has the room.
const MOST_CHARS: usize = 60_000;
/// With less room the steps could not be told apart.
const FEWEST_CHARS: usize = 4_000;
/// For the longest skill that there can be, of 2,000 characters: a token for each in the scripts that take the most, and
/// some for its name, its summary and the signs of JSON.
const MAX_TOKENS: u32 = 2304;
/// In tokens, what a request takes around its texts.
const FRAME: u32 = 64;
/// Last, because a small model has forgotten the form after so many steps.
const END: &str = "Is there a procedure in these runs that is worth writing down? Answer with JSON only.";
const TOO_LONG: &str = "The steps of several runs do not fit the model. Check context_size of its backend.";

pub struct DraftParts {
    pub store: Store,
    /// The username in `app.owner`.
    pub owner: String,
    /// Without one, words say what is alike.
    pub embedder: Option<Arc<Embedder>>,
    /// The same as those of the job that makes the vectors.
    pub doubts: Doubts,
    pub backends: Pool,
    /// The whole system prompt.
    pub prompt: String,
    pub redactor: Redactor,
}

pub struct Drafts {
    parts: DraftParts,
    compared: Arc<Mutex<Compared>>,
    planned: Planned<Step>,
}

enum Step {
    Ask(Group),
    /// The runs of this draft can no longer be tried together.
    Release(i64),
}

impl Drafts {
    pub fn new(parts: DraftParts) -> Self {
        Self { parts, compared: Arc::default(), planned: Planned::default() }
    }

    /// Runs that a model has failed with come last, so that they do not hold up others.
    async fn step(&self, now: OffsetDateTime) -> Result<Option<Step>, Error> {
        if let Some(runs) = self.group(now).await? {
            return Ok(Some(Step::Ask(Group { owner: self.parts.owner.clone(), runs, draft: None, tries: 0 })));
        }
        Ok(self.parts.store.tried_draft(&self.parts.owner, now).await?.map(|tried| match tried {
            Tried::Again(group) => Step::Ask(group),
            Tried::Broken(draft) => Step::Release(draft),
        }))
    }

    /// Runs that are alike and that no draft was made of. Nothing while a new one is still to get its vector,
    /// because that can be all that says that it is like a run that was drafted from.
    async fn group(&self, now: OffsetDateTime) -> Result<Option<Vec<Confirmed>>, Error> {
        let DraftParts { store, owner, embedder, doubts, .. } = &self.parts;
        let model = embedder.as_ref().map(|embedder| embedder.model());
        let mut runs = store.runs_to_draft_from(owner, now - LONGEST_AGO, model).await?;
        if runs.len() < FEWEST_RUNS {
            return Ok(None);
        }
        let left_out = doubts.left_out(Indexed::Run);
        let is_gone = doubts.is_endpoint_gone();
        let waits = |run: &Comparable, has_vector: bool| {
            model.is_some()
                && !has_vector
                && (!is_gone || now - run.ended_at <= LONGEST_WAIT)
                && !left_out.contains(&run.confirmed.run)
        };
        if runs.iter().any(|run| waits(run, run.has_vector)) {
            return Ok(None);
        }
        let mut compared = self.compared.clone().lock_owned().await;
        if !compared.is_up_to_date(&runs) {
            let vectors: HashMap<i64, Vec<f32>> = match model {
                Some(model) => {
                    store.vectors_among(&runs.iter().map(|run| run.confirmed.run).collect::<Vec<_>>(), model).await?
                }
                None => HashMap::new(),
            };
            if runs.iter().any(|run| waits(run, vectors.contains_key(&run.confirmed.run))) {
                return Ok(None);
            }
            // A chat must not wait for it.
            let work = tokio::task::spawn_blocking(move || {
                compared.compare(&runs, &vectors);
                (compared, runs)
            });
            (compared, runs) =
                work.await.map_err(|error| OcError::internal(format!("comparing runs has failed: {error}")))?;
        }
        Ok(compared.group(&runs))
    }

    async fn ask(&self, mut group: Group, now: OffsetDateTime) -> Result<(), Error> {
        let started = Instant::now();
        let DraftParts { store, backends, prompt, redactor, .. } = &self.parts;
        let schema = schema();
        let max_tokens = backends.longest_answer(MAX_TOKENS);
        let taken = estimate(prompt) + estimate(&schema.to_string()) + FRAME;
        let Some(text) = self.fitted(&self.evidence(&group).await?, taken, max_tokens, group.tries) else {
            // That is not the fault of the runs, and can be changed.
            self.give_up(&group, false, TOO_LONG, None, Usage::default(), now).await?;
            return Err(Error::Endpoint(TOO_LONG.to_owned()));
        };
        let tried = group.draft.is_some();
        let asker = Asker { backends, redactor, too_long: TOO_LONG };
        let asked = Question { system: prompt, text, schema: &schema, max_tokens, tried };
        let Answer { object, backend, usage } = match asker.ask(asked).await? {
            Ok(answer) => answer,
            Err(failure) => {
                let backend = failure.backend.as_deref();
                if !tried {
                    group.draft =
                        store.fail_draft(&group, false, backend, Usage::default(), now + started.elapsed()).await?;
                    if group.draft.is_none() {
                        return Ok(());
                    }
                }
                let counts = tried || asker.is_about_the_text(&failure).await;
                let why = &failure.sentence;
                self.give_up(&group, counts, why, backend, Usage::default(), now + started.elapsed()).await?;
                return if counts { Ok(()) } else { Err(Error::Endpoint(failure.sentence)) };
            }
        };
        let Some(learned) = object.and_then(|object| self.learned(&object)) else {
            return self.give_up(&group, true, NO_ANSWER, Some(&backend), usage, now + started.elapsed()).await;
        };
        let (runs, input, output) = (group.runs.len(), usage.input, usage.output);
        match store.end_draft(&group, learned, &backend, usage, now).await? {
            Drafted::Saved(saved) => {
                let (skill, version) = (&saved.skill.name, saved.version.version);
                tracing::info!(skill, version, runs, backend, input, output, "a skill was written from confirmed runs");
            }
            Drafted::Nothing => {
                tracing::info!(runs, backend, input, output, "there was nothing new to learn from runs that are alike");
            }
            Drafted::Outdated => tracing::debug!("the runs of a draft have changed meanwhile, so it was dropped"),
        }
        Ok(())
    }

    async fn give_up(
        &self,
        group: &Group,
        counts: bool,
        why: &str,
        backend: Option<&str>,
        usage: Usage,
        now: OffsetDateTime,
    ) -> Result<(), Error> {
        let newest = group.runs.first().map(|one| one.run);
        tracing::warn!(newest, runs = group.runs.len(), why, "no skill could be written from runs that are alike");
        self.parts.store.fail_draft(group, counts, backend, usage, now).await?;
        Ok(())
    }

    async fn evidence(&self, group: &Group) -> Result<Evidence, Error> {
        let DraftParts { store, redactor, .. } = &self.parts;
        let filter = SkillFilter { state: None, usable: true, limit: Some(MOST_SKILLS) };
        let skills = store.skills(&filter).await?.into_iter();
        let known = skills.filter_map(|skill| Some(format!("{}: {}", skill.name, skill.current?.summary))).collect();
        let mut runs = Vec::with_capacity(group.runs.len());
        for Confirmed { run, aim } in &group.runs {
            let mut calls = calls(&store.steps(*run).await?);
            calls.retain(|call| !NO_STEPS.contains(&call.name.as_str()));
            runs.push((aim.clone(), calls));
        }
        Ok(experience(known, &runs, END, redactor))
    }

    /// As much as each of the backends has room for beside the `taken` tokens and its answer, and half of it after each
    /// time that it was too much or could not be coped with. Nothing if that is too little to learn from.
    fn fitted(&self, evidence: &Evidence, taken: u32, max_tokens: u32, tries: u32) -> Option<String> {
        let bytes = self.parts.backends.room(taken, max_tokens);
        let mut chars = (MOST_CHARS.min(bytes) >> tries).max(FEWEST_CHARS);
        loop {
            let text = evidence.text(chars);
            if text.len() <= bytes {
                return Some(text);
            }
            if chars == FEWEST_CHARS {
                return None;
            }
            chars = (chars * bytes / text.len()).max(FEWEST_CHARS);
        }
    }

    /// The skill in the answer, or nothing in it if there is none to write. Nothing at all if the answer has not the
    /// form that was asked for.
    fn learned(&self, object: &Value) -> Option<Option<SkillText>> {
        if !object["skill"].as_bool()? {
            return Some(None);
        }
        // Reading the JSON can have uncovered a secret that was written with escapes.
        let given = |key: &str| Some(self.parts.redactor.clean_hidden(object[key].as_str()?));
        let name = given("name")?.split_whitespace().collect::<Vec<_>>().join("-");
        // A summary that is too long is cut, because nothing depends on its end.
        let summary = given("summary").filter(|text| !text.trim().is_empty());
        let summary = summary.map(|text| valid::first_line(&text)).unwrap_or_default();
        let documentation = given("documentation")?;
        if self.is_the_example(&name, &documentation) {
            return Some(None);
        }
        let text = valid::skill(&name, &summary, &documentation);
        text.inspect_err(|why| tracing::debug!(why, "a draft of a skill is not saved")).ok().map(Some)
    }

    /// A small model repeats the example of its prompt when it finds nothing else to say. A skill for the same work has
    /// other steps.
    fn is_the_example(&self, name: &str, documentation: &str) -> bool {
        let examples = self.parts.prompt.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok());
        let is_same = |given: &str, example: &Value| example.as_str().is_some_and(|it| sameness(it) == sameness(given));
        examples.into_iter().any(|it| is_same(name, &it["name"]) && is_same(documentation, &it["documentation"]))
    }
}

impl Job for Drafts {
    fn name(&self) -> &'static str {
        "drafts"
    }

    async fn wants_model(&self, now: OffsetDateTime) -> Result<bool, Error> {
        let step = self.step(now).await?;
        let asks = matches!(step, Some(Step::Ask(_)));
        self.planned.keep(now, step);
        Ok(asks)
    }

    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        let step = match self.planned.take(now) {
            Some(step) => step,
            None => self.step(now).await?,
        };
        match step {
            None => return Ok(Did::Nothing),
            Some(Step::Ask(group)) => self.ask(group, now).await?,
            Some(Step::Release(draft)) => self.parts.store.release_draft(draft).await?,
        }
        Ok(Did::Something)
    }
}

fn schema() -> Value {
    let text = json!({"type": "string"});
    json!({
        "type": "object", "required": ["skill", "name", "summary", "documentation"], "additionalProperties": false,
        "properties": {"skill": {"type": "boolean"}, "name": text, "summary": text, "documentation": text},
    })
}
