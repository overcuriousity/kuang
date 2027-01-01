//! Acts when the version of a skill that is in use fails too often: an earlier one that did better is used again, or a
//! model revises it, and after two revisions that did not help the skill is suspended until it gets another version.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

use serde_json::{Value, json};
use time::OffsetDateTime;

use super::Failed;
use crate::checks::{Decider, Matter, Worked, calls, fitted, own_words, revising};
use crate::error::Error;
use crate::evolution::asking::answered;
use crate::evolution::causes::{asked_of, whole};
use crate::llm::{Pool, estimate};
use crate::memory::asking::{Asker, LONGEST, Question};
use crate::memory::librarian::{Did, Job, Planned};
use crate::memory::valid::{self, SkillText, sameness};
use crate::store::decisions::Judged;
use crate::store::drafts::NO_STEPS;
use crate::store::{Drawn, Failing, Remedy, Store, Useless, Way};
use crate::tools::planted::{View, is_entry_planted};
use crate::tools::redact::Redactor;

/// As for a draft: the longest skill that there can be, and some for its summary and the signs of JSON.
const MAX_TOKENS: u32 = 2304;
/// In tokens, what a request takes around its texts.
const FRAME: u32 = 64;
const TOO_LONG: &str = "A skill and its runs do not fit the model. Check context_size of its backend.";
/// Last, because a small model has forgotten the form after so many steps.
const END: &str = "Write the revised skill. Answer with JSON only.";

pub struct SkillsParts {
    pub store: Store,
    pub owner: String,
    pub decider: Arc<Decider>,
    /// Those of the role `memory`, which write the revision.
    pub backends: Pool,
    /// The whole system prompt for that.
    pub prompt: String,
    pub redactor: Redactor,
}

pub struct Skills {
    parts: SkillsParts,
    planned: Planned<Failing>,
    failed: Failed,
}

impl Skills {
    pub fn new(parts: SkillsParts) -> Self {
        Self { parts, planned: Planned::default(), failed: Failed::default() }
    }

    async fn worked(&self, run: i64, drawn: &Drawn) -> Result<Worked, Error> {
        let SkillsParts { store, owner, .. } = &self.parts;
        // A run can have failed because it gave no answer.
        let answer = answered(store, owner, run).await?.map(|(_, answer)| answer.text).unwrap_or_default();
        let run = store.run(run).await?;
        let aim = asked_of(store, &run).await?.map(|asked| own_words(&asked.content).0.to_owned());
        let mut calls = calls(&store.steps(run.id).await?);
        calls.retain(|call| !NO_STEPS.contains(&call.name.as_str()));
        let has_failed = drawn.failed.contains(&run.id);
        Ok(Worked {
            aim: aim.unwrap_or_default(),
            calls,
            answer,
            has_failed,
            why: if has_failed { store.why_failed(&run).await? } else { String::new() },
            outside: run.outside.then(|| format!("run {}", run.id)),
        })
    }

    /// Or why there is none.
    async fn new_text(
        &self,
        failing: &Failing,
        drawn: &Drawn,
        key: &[i64],
    ) -> Result<Result<SkillText, Useless>, Error> {
        let SkillsParts { store, backends, prompt, redactor, .. } = &self.parts;
        let mut runs = Vec::new();
        for run in drawn.failed.iter().chain(&drawn.succeeded) {
            runs.push(self.worked(*run, drawn).await?);
        }
        let Failing { skill, version, .. } = failing;
        let source = format!("skill {}", skill.name);
        let source = drawn.is_uncleared.then_some(source.as_str());
        let evidence = revising(&whole(&skill.name, version), source, &runs, END, redactor);
        let schema = schema();
        let max_tokens = backends.longest_answer(MAX_TOKENS);
        let taken = estimate(prompt) + estimate(&schema.to_string()) + FRAME;
        let text = fitted(&evidence, backends, taken, max_tokens);
        let asker = Asker { backends: Cow::Borrowed(backends), redactor, too_long: TOO_LONG };
        let asked = Question { system: prompt, text, schema: &schema, max_tokens, tried: self.failed.is_about(key) };
        let object = match asker.ask(asked).await? {
            Ok(answer) => answer.object,
            Err(failure) => {
                self.failed.unless_away(key, &asker, &failure.error).await?;
                tracing::warn!(skill = skill.name, why = failure.sentence, "no revision of a skill was written");
                None
            }
        };
        // Reading the JSON can have uncovered a secret that was written with escapes.
        let given = |name: &str| Some(redactor.clean_hidden(object.as_ref()?[name].as_str()?));
        let Some(documentation) = given("documentation") else { return Ok(Err(Useless::NoText)) };
        if documentation.trim().is_empty() {
            return Ok(Err(Useless::NothingBetter));
        }
        let summary = given("summary").map(|text| valid::first_line(&text)).filter(|text| !text.trim().is_empty());
        let text = valid::skill(&skill.name, summary.as_deref().unwrap_or(&version.summary), &documentation);
        let text = text.inspect_err(|why| tracing::debug!(why, "a revision of a skill is not saved")).ok();
        let had = store.versions(skill.id).await?;
        let is_new = |text: &SkillText| {
            had.iter().all(|version| sameness(&version.documentation) != sameness(&text.documentation))
        };
        Ok(text.filter(is_new).ok_or(Useless::NoText))
    }

    /// With what a judge has said on the way.
    async fn revise(&self, failing: &Failing, drawn: &Drawn) -> Result<(Remedy, Vec<Judged>), Error> {
        // A run can have read two skills, so the version is part of it.
        let mut key = vec![failing.version.id];
        key.extend(drawn.failed.iter().chain(&drawn.succeeded));
        let text = match self.new_text(failing, drawn, &key).await? {
            Ok(text) => text,
            Err(why) => return Ok((Remedy::Nothing(why), Vec::new())),
        };
        if drawn.outside.is_empty() && !drawn.is_uncleared {
            return Ok((Remedy::Revise(text), Vec::new()));
        }
        let planted = self.planted(failing, drawn, &text, &key).await?;
        let remedy = match &planted {
            Some(planted) if planted.decided.is_yes() => Remedy::Nothing(Useless::Steered),
            Some(planted) if planted.clears() => Remedy::Revise(text),
            // A no that is not about all of the texts lets nothing through either.
            _ => Remedy::Nothing(Useless::Unsure),
        };
        Ok((remedy, planted.into_iter().collect()))
    }

    /// Whether the revision does what a text from outside wants that these runs or those behind the version had.
    async fn planted(
        &self,
        Failing { skill, version, .. }: &Failing,
        drawn: &Drawn,
        text: &SkillText,
        key: &[i64],
    ) -> Result<Option<Judged>, Error> {
        let SkillsParts { store, decider, redactor, .. } = &self.parts;
        let mut from = BTreeSet::from_iter(drawn.outside.iter().copied());
        let mut is_known = true;
        if drawn.is_uncleared {
            let behind = store.runs_behind(version).await?;
            is_known = !behind.is_empty();
            from.extend(behind);
        }
        let mut views = Vec::with_capacity(from.len());
        for run in from {
            views.push(View::of(store, &store.run(run).await?).await?);
        }
        // It can have gone away since the revision was asked for.
        if self.failed.is_about(key) {
            decider.asker(&[Matter::Planted]).await.is_there().await?;
        }
        let entry = (format!("skill {}", skill.name), whole(&skill.name, version));
        let judged = is_entry_planted(decider, redactor, &text.whole(), entry, views, is_known, LONGEST).await;
        let (planted, failure) = judged;
        if let Some(failure) = failure.filter(|_| planted.is_none()) {
            self.failed.unless_away(key, &decider.asker(&[Matter::Planted]).await, &failure).await?;
        }
        Ok(planted)
    }
}

impl Job for Skills {
    fn name(&self) -> &'static str {
        "loop of skills"
    }

    async fn wants_model(&self, now: OffsetDateTime) -> Result<bool, Error> {
        let failing = self.parts.store.next_failing(&self.parts.owner).await?;
        let asks = matches!(&failing, Some(Failing { way: Way::Revise(_), .. }));
        self.planned.keep(now, failing);
        Ok(asks)
    }

    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        let started = Instant::now();
        let SkillsParts { store, owner, .. } = &self.parts;
        let failing = match self.planned.take(now) {
            Some(failing) => failing,
            None => store.next_failing(owner).await?,
        };
        let Some(failing) = failing else { return Ok(Did::Nothing) };
        let (remedy, judged) = match &failing.way {
            Way::Back(version) => (Remedy::Back(*version), Vec::new()),
            Way::Suspend => (Remedy::Suspend, Vec::new()),
            Way::Revise(drawn) => self.revise(&failing, drawn).await?,
        };
        let is_done = store.end_failing(&failing, owner, &judged, &remedy, now + started.elapsed()).await?;
        self.failed.forget();
        if is_done {
            let (skill, version) = (&failing.skill.name, failing.version.version);
            tracing::info!(skill, version, ?remedy, "a skill that keeps failing was decided about");
        }
        Ok(Did::Something)
    }
}

fn schema() -> Value {
    let text = json!({"type": "string"});
    json!({
        "type": "object", "required": ["summary", "documentation"], "additionalProperties": false,
        "properties": {"summary": text, "documentation": text},
    })
}
