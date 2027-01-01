//! Writes a skill from a confirmed run: judges say first whether one is to be written, then the model is given the full
//! steps, with those of earlier runs that were for the same kind of work, and one transaction saves what came of it.
//!
//! The steps can have anything in them, also from outside, and what is written is in use at once. So it is judged too if
//! one of the runs had a text from outside in view.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use oc_kit::OcError;
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use tokio::sync::Mutex;

use crate::checks::{Asked, Call, Decider, Evidence, Matter, calls, experience, work};
use crate::error::Error;
use crate::llm::{Pool, estimate};
use crate::memory::alike::{Compared, like};
use crate::memory::asking::{Answer, Asker, LONGEST, NO_ANSWER, Question};
use crate::memory::embed::Embedder;
use crate::memory::librarian::{Did, Doubts, Job, Planned};
use crate::memory::search::{fused, similarity};
use crate::memory::valid::{self, SkillText, sameness};
use crate::memory::words;
use crate::store::decisions::Judged;
use crate::store::drafts::{Comparable, Confirmed, Drafted, Group, NO_STEPS, Tried};
use crate::store::index::Indexed;
use crate::store::skills::{Skill, SkillFilter};
use crate::store::{Store, Usage};
use crate::tools::path::{marked, without_marks};
use crate::tools::planted::{View, is_planted};
use crate::tools::redact::Redactor;

/// How long a run can be one to learn from, and for how long nothing is made of what is like the runs of a draft. A daily
/// task would otherwise give a skill each day.
const LONGEST_AGO: Duration = Duration::days(90);
/// After that, words do for a vector that is missing while the endpoint does not answer. One that is gone for good must
/// not end all drafts.
const LONGEST_WAIT: Duration = Duration::DAY;
/// On one day.
const MOST_DRAFTS: u32 = 20;
/// Runs that judges are asked about, also on one day. Most work is worth no skill, and each no costs a request too.
const MOST_JUDGED: u32 = 100;
/// Of the runs before that a judge is shown.
const MOST_EARLIER: usize = 5;
/// Of the skills that are there.
const MOST_SKILLS: usize = 100;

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
const END: &str = "Is there a procedure in this work that is worth writing down? Answer with JSON only.";
const TOO_LONG: &str = "The steps of a run do not fit the model. Check context_size of its backend.";

pub struct DraftParts {
    pub store: Store,
    /// The username in `app.owner`.
    pub owner: String,
    /// Without one, words say what is alike.
    pub embedder: Option<Arc<Embedder>>,
    /// The same as those of the job that makes the vectors.
    pub doubts: Doubts,
    pub backends: Pool,
    /// Asks the decision model first, if there is one, and then the same backends.
    pub decider: Arc<Decider>,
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

/// A skill as the model sees it. A page can have led to its summary, and as long as no judge has cleared that it has a mark.
fn line(name: &str, summary: &str, is_uncleared: bool) -> String {
    let summary = if is_uncleared { marked("skill", summary) } else { without_marks(summary) };
    format!("{name}: {summary}")
}

impl Drafts {
    pub fn new(parts: DraftParts) -> Self {
        Self { parts, compared: Arc::default(), planned: Planned::default() }
    }

    /// Runs that a model has failed with come last, so that they do not hold up others.
    async fn step(&self, now: OffsetDateTime) -> Result<Option<Step>, Error> {
        if self.parts.store.drafts_of_day(now).await? >= MOST_DRAFTS {
            return Ok(None);
        }
        if self.parts.store.judged_of_day(now).await? < MOST_JUDGED
            && let Some(runs) = self.group(now).await?
        {
            return Ok(Some(Step::Ask(Group {
                owner: self.parts.owner.clone(),
                runs,
                draft: None,
                tries: 0,
                is_wanted: false,
                judged: Vec::new(),
            })));
        }
        Ok(self.parts.store.tried_draft(&self.parts.owner, now).await?.map(|tried| match tried {
            Tried::Again(group) => Step::Ask(group),
            Tried::Broken(draft) => Step::Release(draft),
        }))
    }

    /// A run that no draft was made of, with earlier ones that are like it. Nothing while a new one is still to get its
    /// vector, because that can be all that says that it is like a run that was drafted from.
    async fn group(&self, now: OffsetDateTime) -> Result<Option<Vec<Confirmed>>, Error> {
        let DraftParts { store, owner, embedder, doubts, .. } = &self.parts;
        let model = embedder.as_ref().map(|embedder| embedder.model());
        let mut runs = store.runs_to_draft_from(owner, now - LONGEST_AGO, model).await?;
        if runs.iter().all(|run| run.is_used) {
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
        if !group.is_wanted && !self.is_wanted(&mut group, now).await? {
            return Ok(());
        }
        let DraftParts { store, backends, prompt, .. } = &self.parts;
        let schema = schema();
        let max_tokens = backends.longest_answer(MAX_TOKENS);
        let taken = estimate(prompt) + estimate(&schema.to_string()) + FRAME;
        let Some(text) = self.fitted(&self.evidence(&group).await?, taken, max_tokens, group.tries) else {
            // That is not the fault of the runs, and can be changed.
            self.give_up(&group, false, TOO_LONG, None, Usage::default(), now).await?;
            return Err(Error::Endpoint(TOO_LONG.to_owned()));
        };
        let tried = group.draft.is_some();
        let asker = self.asker();
        let asked = Question { system: prompt, text, schema: &schema, max_tokens, tried };
        let Answer { object, backend, usage } = match asker.ask(asked).await? {
            Ok(answer) => answer,
            Err(failure) => {
                if !tried {
                    group.draft =
                        store.fail_draft(&group, false, None, Usage::default(), now + started.elapsed()).await?;
                    if group.draft.is_none() {
                        return Ok(());
                    }
                    group.judged.clear();
                }
                let counts = tried || asker.is_about_the_text(&failure.error).await;
                let why = &failure.sentence;
                self.give_up(&group, counts, why, None, Usage::default(), now + started.elapsed()).await?;
                return if counts { Ok(()) } else { Err(Error::Endpoint(failure.sentence)) };
            }
        };
        let Some(mut learned) = object.and_then(|object| self.learned(&object)) else {
            return self.give_up(&group, true, NO_ANSWER, Some(&backend), usage, now + started.elapsed()).await;
        };
        if let Some(text) = &learned
            && let Some(judged) = self.is_planted(text, &group).await?
        {
            if judged.decided.is_yes() {
                tracing::warn!(name = text.name, "a draft was dropped, because a text from outside has ordered it");
                learned = None;
            }
            group.judged.push(judged);
        }
        let (runs, input, output) = (group.runs.len(), usage.input, usage.output);
        match store.end_draft(&group, learned, &backend, usage, now).await? {
            Drafted::Saved(saved) => {
                let (skill, version) = (&saved.skill.name, saved.version.version);
                tracing::info!(skill, version, runs, backend, input, output, "a skill was written from confirmed work");
            }
            Drafted::Nothing => {
                tracing::info!(runs, backend, input, output, "there was nothing new to learn from confirmed work");
            }
            Drafted::Outdated => tracing::debug!("the runs of a draft have changed meanwhile, so it was dropped"),
        }
        Ok(())
    }

    fn asker(&self) -> Asker<'_> {
        Asker { backends: Cow::Borrowed(&self.parts.backends), redactor: &self.parts.redactor, too_long: TOO_LONG }
    }

    /// Whether judges say that a skill is to be drafted from the newest run. Otherwise it is noted that none is, also
    /// when they gave no answer.
    async fn is_wanted(&self, group: &mut Group, now: OffsetDateTime) -> Result<bool, Error> {
        let started = Instant::now();
        let DraftParts { store, decider, redactor, .. } = &self.parts;
        let Some(newest) = group.newest().cloned() else { return Ok(false) };
        let tried = group.draft.is_some();
        let asked_first = [Matter::Repeatable, Matter::NewSkill];
        // Before the steps, because these may end the server, and then nobody could say whose fault it was.
        if tried {
            decider.asker(&asked_first).await.is_there().await?;
        }
        let (known, earlier) = (self.skills_near(&newest).await?, self.earlier(&newest, now).await?);
        let evidence = work(&known, &newest.aim, &earlier, &self.calls(newest.run).await?, redactor);
        let asked = asked_first.map(|matter| Asked { matter, about: "" });
        let answers = decider.ask(&evidence, &asked, LONGEST).await;
        let judged: Vec<Judged> = answers.into_iter().flatten().map(|decided| decider.judged(decided)).collect();
        let is_no = judged.iter().any(|judged| !judged.decided.is_yes());
        if judged.len() == asked.len() && !is_no {
            (group.is_wanted, group.judged) = (true, judged);
            return Ok(true);
        }
        if !is_no && !tried {
            // Before the next request, which this can end in: then it is known that these steps have failed.
            group.draft = store.fail_draft(group, false, None, Usage::default(), now + started.elapsed()).await?;
            if group.draft.is_none() {
                return Ok(false);
            }
            // A model that is away has not been asked.
            decider.asker(&asked_first).await.is_there().await?;
        }
        group.judged = judged;
        store.skip_draft(group, now + started.elapsed()).await?;
        tracing::info!(run = newest.run, is_answered = is_no, "no skill is to be written from confirmed work");
        Ok(false)
    }

    /// The latest runs before this one that were for the same kind of work, each as its day and what it was for. Also
    /// those that judges have said no to, because work that comes again is worth a skill.
    async fn earlier(&self, newest: &Confirmed, now: OffsetDateTime) -> Result<Vec<String>, Error> {
        let DraftParts { store, owner, embedder, .. } = &self.parts;
        let mut runs = store.runs_until(owner, newest.run, now - LONGEST_AGO).await?;
        let Some(place) = runs.iter().position(|run| run.confirmed.run == newest.run) else { return Ok(Vec::new()) };
        let own = runs.remove(place);
        let vectors = match embedder {
            Some(embedder) => {
                let ids: Vec<i64> = runs.iter().chain([&own]).map(|run| run.confirmed.run).collect();
                store.vectors_among(&ids, embedder.model()).await?
            }
            None => HashMap::new(),
        };
        // A chat must not wait for it.
        let like = tokio::task::spawn_blocking(move || like(&own, runs, &vectors, MOST_EARLIER));
        let like = like.await.map_err(|error| OcError::internal(format!("comparing runs has failed: {error}")))?;
        Ok(like.into_iter().map(|run| format!("{}: {}", run.ended_at.date(), run.confirmed.aim)).collect())
    }

    /// Nothing if none of the runs had a text from outside in view, or if there is no answer.
    async fn is_planted(&self, text: &SkillText, group: &Group) -> Result<Option<Judged>, Error> {
        let DraftParts { store, decider, redactor, .. } = &self.parts;
        let mut runs = Vec::with_capacity(group.runs.len());
        for Confirmed { run, .. } in &group.runs {
            runs.push(store.run(*run).await?);
        }
        if !runs.iter().any(|run| run.outside) {
            return Ok(None);
        }
        let mut views = Vec::new();
        for (place, run) in runs.iter().enumerate() {
            // Always the newest one, because it says what the user has asked for.
            if place == 0 || run.outside {
                views.push(View::of(store, run).await?);
            }
        }
        Ok(is_planted(decider, redactor, &text.whole(), &views, LONGEST).await)
    }

    /// The names and summaries of the skills in use, first those that have most to do with what the run was for.
    async fn skills_near(&self, Confirmed { run, aim }: &Confirmed) -> Result<Vec<String>, Error> {
        let DraftParts { store, embedder, .. } = &self.parts;
        let mut skills = store.skills(&SkillFilter { state: None, usable: true, limit: None }).await?;
        let by_words = match words::any_of(&words::terms(aim)) {
            Some(query) => store.skills_with_words(&query, u32::MAX).await?,
            None => Vec::new(),
        };
        let mut by_meaning = Vec::new();
        if let Some(model) = embedder.as_ref().map(|embedder| embedder.model())
            && let Some(own) = store.vectors_among(&[*run], model).await?.remove(run)
        {
            let vectors = store.vectors(Indexed::Skill, model).await?;
            let same = vectors.into_iter().filter(|(_, vector)| vector.len() == own.len());
            let mut near: Vec<(i64, f32)> = same.map(|(skill, vector)| (skill, similarity(&own, &vector))).collect();
            near.sort_by(|(_, one), (_, other)| other.total_cmp(one));
            by_meaning = near.into_iter().map(|(skill, _)| skill).collect();
        }
        let near = fused([by_words, by_meaning], usize::MAX).into_iter().map(|found| found.item);
        let places: HashMap<i64, usize> = near.zip(0..).collect();
        skills.sort_by_key(|skill| places.get(&skill.id).copied().unwrap_or(usize::MAX));
        let current: Vec<i64> =
            skills.iter().filter_map(|skill| skill.current.as_ref()).map(|current| current.id).collect();
        let uncleared = store.uncleared_versions_among(&current).await?;
        let line = |skill: Skill| {
            let current = skill.current?;
            Some(line(&skill.name, &current.summary, uncleared.contains(&current.id)))
        };
        Ok(skills.into_iter().filter_map(line).collect())
    }

    /// Those that were steps of the work.
    async fn calls(&self, run: i64) -> Result<Vec<Call>, Error> {
        let mut calls = calls(&self.parts.store.steps(run).await?);
        calls.retain(|call| !NO_STEPS.contains(&call.name.as_str()));
        Ok(calls)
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
        tracing::warn!(newest, runs = group.runs.len(), why, "no skill could be written from confirmed work");
        self.parts.store.fail_draft(group, counts, backend, usage, now).await?;
        Ok(())
    }

    async fn evidence(&self, group: &Group) -> Result<Evidence, Error> {
        let mut known = match group.newest() {
            Some(newest) => self.skills_near(newest).await?,
            None => Vec::new(),
        };
        known.truncate(MOST_SKILLS);
        let mut suspended = self.parts.store.suspended_skills().await?;
        suspended.truncate(MOST_SKILLS);
        let suspended =
            suspended.iter().map(|(name, summary, is_uncleared)| line(name, summary, *is_uncleared)).collect();
        let mut runs = Vec::with_capacity(group.runs.len());
        for Confirmed { run, aim } in &group.runs {
            runs.push((aim.clone(), self.calls(*run).await?));
        }
        Ok(experience(known, suspended, &runs, END, &self.parts.redactor))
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
