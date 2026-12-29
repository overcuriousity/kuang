//! Writes a skill from several confirmed runs that were for the same kind of work: one request with their full steps, and
//! one transaction for what came of it.
//!
//! The steps can have anything in them, also from outside. Then what is written waits for the owner.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};

use crate::checks::{Evidence, calls, experience};
use crate::error::Error;
use crate::llm::{Pool, estimate};
use crate::memory::alike::Aim;
use crate::memory::asking::{Answer, Asker, NO_ANSWER, Question, is_an_example};
use crate::memory::embed::Embedder;
use crate::memory::librarian::{Did, Job};
use crate::memory::search::similarity;
use crate::memory::valid::{self, SkillText};
use crate::store::drafts::{Confirmed, Drafted, Group, NO_STEPS, Tried};
use crate::store::skills::SkillFilter;
use crate::store::{Store, Usage};
use crate::tools::redact::Redactor;

const FEWEST_RUNS: usize = 3;
const MOST_RUNS: usize = 5;
/// How long a run can be one to learn from.
const LONGEST_AGO: Duration = Duration::days(90);
/// From here on two aims are alike by their vectors.
const SIMILAR: f32 = 0.75;
/// Of the skills that are there.
const MOST_SKILLS: u32 = 100;

/// Of what the model is given, if it has the room.
const MOST_CHARS: usize = 60_000;
/// With less room the steps could not be told apart.
const FEWEST_CHARS: usize = 4_000;
/// For the longest skill that there can be.
const MAX_TOKENS: u32 = 4096;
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
    pub backends: Pool,
    /// The whole system prompt.
    pub prompt: String,
    pub redactor: Redactor,
}

pub struct Drafts {
    parts: DraftParts,
    /// The runs among which no group was found, and whether each had a vector. All of them would otherwise be compared
    /// again each time that something wakes the librarian.
    unlike: Mutex<Vec<(i64, bool)>>,
}

enum Step {
    Ask(Group),
    /// The runs of this draft can no longer be tried together.
    Release(i64),
}

impl Drafts {
    pub fn new(parts: DraftParts) -> Self {
        Self { parts, unlike: Mutex::default() }
    }

    /// Runs that a model has failed with come last, so that they do not hold up others.
    async fn step(&self, now: OffsetDateTime) -> Result<Option<Step>, Error> {
        if let Some(runs) = self.group(now).await? {
            return Ok(Some(Step::Ask(Group { runs, draft: None, tries: 0 })));
        }
        Ok(self.parts.store.tried_draft(now).await?.map(|tried| match tried {
            Tried::Again(group) => Step::Ask(group),
            Tried::Broken(draft) => Step::Release(draft),
        }))
    }

    /// The newest run that enough earlier ones are like, and the newest of these.
    async fn group(&self, now: OffsetDateTime) -> Result<Option<Vec<Confirmed>>, Error> {
        let DraftParts { store, owner, embedder, .. } = &self.parts;
        let runs = store.runs_to_draft_from(owner, now - LONGEST_AGO).await?;
        if runs.len() < FEWEST_RUNS {
            return Ok(None);
        }
        let vectors: HashMap<i64, Vec<f32>> = match embedder {
            Some(embedder) => store.vectors_of_runs(owner, embedder.model()).await?.into_iter().collect(),
            None => HashMap::new(),
        };
        let looked_at: Vec<_> = runs.iter().map(|one| (one.run, vectors.contains_key(&one.run))).collect();
        if *self.unlike.lock().unwrap_or_else(PoisonError::into_inner) == looked_at {
            return Ok(None);
        }
        let aims: Vec<Aim> = runs.iter().map(|one| Aim::of(&one.aim)).collect();
        let are_alike = |one: usize, other: usize| {
            let vector = |at: usize| vectors.get(&runs[at].run);
            match vector(one).zip(vector(other)).filter(|(one, other)| one.len() == other.len()) {
                Some((one, other)) => similarity(one, other) >= SIMILAR,
                None => aims[one].is_like(&aims[other]),
            }
        };
        for newest in 0..runs.len() {
            let earlier = (newest + 1..runs.len()).filter(|other| are_alike(newest, *other));
            let group: Vec<usize> = std::iter::once(newest).chain(earlier).take(MOST_RUNS).collect();
            if group.len() >= FEWEST_RUNS {
                return Ok(Some(group.into_iter().map(|at| runs[at].clone()).collect()));
            }
        }
        *self.unlike.lock().unwrap_or_else(PoisonError::into_inner) = looked_at;
        Ok(None)
    }

    async fn ask(&self, mut group: Group, now: OffsetDateTime) -> Result<(), Error> {
        let started = Instant::now();
        let DraftParts { store, backends, prompt, redactor, .. } = &self.parts;
        let schema = schema();
        let max_tokens = backends.longest_answer(MAX_TOKENS);
        let taken = estimate(prompt) + estimate(&schema.to_string()) + FRAME;
        let text = self.fitted(&self.evidence(&group).await?, taken, max_tokens, group.tries);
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
    /// time that it was too much or could not be coped with.
    fn fitted(&self, evidence: &Evidence, taken: u32, max_tokens: u32, tries: u32) -> String {
        let tokens = self.parts.backends.configs().map(|config| {
            let left = config.context_size.saturating_sub(max_tokens.min(config.max_tokens)).saturating_sub(taken);
            left.min(config.context_size / 2)
        });
        // The reverse of `estimate`.
        let bytes = tokens.min().unwrap_or_default() as usize * 3;
        let mut chars = (MOST_CHARS.min(bytes) >> tries).max(FEWEST_CHARS);
        loop {
            let text = evidence.text(chars);
            if text.len() <= bytes || chars == FEWEST_CHARS {
                return text;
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
        if is_an_example(&self.parts.prompt, &summary) {
            return Some(None);
        }
        let text = valid::skill(&name, &summary, &given("documentation")?);
        text.inspect_err(|why| tracing::debug!(why, "a draft of a skill is not saved")).ok().map(Some)
    }
}

impl Job for Drafts {
    fn name(&self) -> &'static str {
        "drafts"
    }

    async fn wants_model(&self, now: OffsetDateTime) -> Result<bool, Error> {
        Ok(matches!(self.step(now).await?, Some(Step::Ask(_))))
    }

    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        match self.step(now).await? {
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
