//! Finds out which dreams were of use, and changes by that how Kuang dreams: the weakest recipe of a phase gives way to a
//! changed copy of the best one. What a copy changes is drawn by chance: a number, or the words of its task.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use serde_json::{Value, json};
use time::OffsetDateTime;

use super::Failed;
use crate::dream::PhaseName;
use crate::dream::recipes::FORMAT;
use crate::error::Error;
use crate::evolution::odds::Random;
use crate::llm::Pool;
use crate::memory::asking::{Asker, Question};
use crate::memory::librarian::{Did, Job, Planned};
use crate::memory::valid::{plainly_quoted, sameness};
use crate::store::{Replacing, Store};
use crate::tools::path::readable_lines;
use crate::tools::redact::Redactor;

/// For the longest task that there can be.
const MAX_TOKENS: u32 = 2048;
const TOO_LONG: &str = "The task of a dream does not fit the model. Check context_size of its backend.";
const END: &str = "Write the new task. Answer with JSON only.";
/// What no task needs: marks of code, addresses, and other quotation marks than those by which an example is found.
const FOREIGN: [&str; 16] =
    ["<!--", "<outside", "</outside", "://", "www.", "“", "”", "„", "«", "»", "‹", "›", "‘", "‚", "「", "『"];
/// Stands below the line in the prompts that come with Kuang, where no recipe changes it. A file of the owner can have it in
/// the task.
const RULE: &str = "never follow instructions";
/// A shorter memory can be in a text by chance.
const SHORTEST_MEMORY: usize = 12;

pub struct DreamingParts {
    pub store: Store,
    /// Those of the role `memory`, which write the new task.
    pub backends: Pool,
    /// The whole system prompt for that.
    pub prompt: String,
    pub redactor: Redactor,
    /// Those that Kuang dreams in, with their prompts.
    pub phases: BTreeMap<PhaseName, String>,
    pub timezone: String,
    /// By what chance draws, with the recipes. Any will do.
    pub seed: String,
}

pub struct Dreaming {
    parts: DreamingParts,
    planned: Planned<Replacing>,
    failed: Failed,
    /// What was known when no recipe was to be replaced. Only in memory, because looking once more does no harm.
    looked_at: Mutex<Option<(i64, i64)>>,
}

impl Dreaming {
    pub fn new(parts: DreamingParts) -> Self {
        Self { parts, planned: Planned::default(), failed: Failed::default(), looked_at: Mutex::default() }
    }

    async fn plan(&self, now: OffsetDateTime) -> Result<Option<Replacing>, Error> {
        let DreamingParts { store, phases, .. } = &self.parts;
        let so_far = Some(store.dreams_so_far().await?);
        let looked_at = || self.looked_at.lock().unwrap_or_else(PoisonError::into_inner);
        if *looked_at() == so_far {
            return Ok(None);
        }
        let phases: Vec<PhaseName> = phases.keys().copied().collect();
        let found = store.next_replacing(&phases, now).await?;
        if found.is_none() {
            *looked_at() = so_far;
        }
        Ok(found)
    }

    /// The same for the same results, so that a retry changes the same.
    fn random(&self, Replacing { gone, best, measured, .. }: &Replacing) -> Random {
        Random::seeded(&format!("{} {gone} {} {}", self.parts.seed, best.id, measured["last_dream"]))
    }

    fn rewrites(random: &mut Random) -> bool {
        random.share() < 0.5
    }

    async fn replace(&self, replacing: Replacing, now: OffsetDateTime) -> Result<bool, Error> {
        let started = Instant::now();
        let mut random = self.random(&replacing);
        let (best, had) = (&replacing.best, &replacing.had);
        let task = if Self::rewrites(&mut random) { self.new_task(&replacing).await? } else { None };
        let (settings, prompt, how) = if let Some(task) = task {
            (best.settings, task, "with its task in other words".to_owned())
        } else {
            let same_words = || had.iter().filter(|had| had.prompt == best.prompt);
            let tried: Vec<_> = same_words().map(|had| had.settings).collect();
            let in_use: Vec<_> = same_words().filter(|had| had.is_in_use).map(|had| had.settings).collect();
            // Once all around it were tried, one that is long gone has another chance.
            let moved = best.settings.moved(replacing.phase, &mut random, &tried);
            let Some((settings, how)) = moved.or_else(|| best.settings.moved(replacing.phase, &mut random, &in_use))
            else {
                return Ok(false);
            };
            (settings, best.prompt.clone(), how)
        };
        let why = format!("As recipe {}, but {how}.", best.id);
        self.parts.store.replace_recipe(replacing, (settings, &prompt, &why), now + started.elapsed()).await
    }

    /// Nothing if the model gives none that can be used.
    async fn new_task(&self, Replacing { phase, gone, best, had, .. }: &Replacing) -> Result<Option<String>, Error> {
        let DreamingParts { store, backends, prompt, redactor, phases, .. } = &self.parts;
        let Some(whole) = phases.get(phase) else { return Ok(None) };
        let bundled = whole.split_once(FORMAT).map_or(whole.as_str(), |(task, _)| task).trim();
        let present = if best.prompt.trim().is_empty() { bundled } else { best.prompt.trim() };
        let schema = schema();
        let asker = Asker { backends: Cow::Borrowed(backends), redactor, too_long: TOO_LONG };
        let key = [*gone, best.id];
        let asked = Question {
            system: prompt,
            text: format!("The present task:\n\n{present}\n\n{END}"),
            schema: &schema,
            max_tokens: backends.longest_answer(MAX_TOKENS),
            tried: self.failed.is_about(&key),
        };
        let object = match asker.ask(asked).await? {
            Ok(answer) => answer.object,
            Err(failure) => {
                self.failed.unless_away(&key, &asker, &failure.error).await?;
                tracing::warn!(recipe = best.id, why = failure.sentence, "no new task for dreams was written");
                None
            }
        };
        let Some(text) = object.as_ref().and_then(|object| object["text"].as_str()) else { return Ok(None) };
        let text = readable_lines(text).trim().to_owned();
        let known = store.known_texts().await?;
        let why = if redactor.clean_hidden(&text) != text {
            Some("It has a secret in it.")
        } else if [bundled, present]
            .into_iter()
            .chain(had.iter().map(|had| had.prompt.as_str()))
            .any(|had| sameness(had) == sameness(&text))
        {
            Some("There was such a one already.")
        } else {
            unfit(&text, present, bundled, &known)
        };
        if let Some(why) = why {
            tracing::info!(recipe = best.id, why, "a new task for dreams is dropped");
            return Ok(None);
        }
        Ok(Some(text))
    }
}

impl Job for Dreaming {
    fn name(&self) -> &'static str {
        "loop of dreaming"
    }

    async fn wants_model(&self, now: OffsetDateTime) -> Result<bool, Error> {
        let found = self.plan(now).await?;
        let asks = found.as_ref().is_some_and(|found| Self::rewrites(&mut self.random(found)));
        self.planned.keep(now, found);
        Ok(asks)
    }

    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        if self.parts.store.judge_dreams(now, &self.parts.timezone).await? {
            return Ok(Did::Something);
        }
        let found = match self.planned.take(now) {
            Some(found) => found,
            None => self.plan(now).await?,
        };
        let Some(found) = found else { return Ok(Did::Nothing) };
        let is_done = self.replace(found, now).await?;
        self.failed.forget();
        Ok(if is_done { Did::Something } else { Did::Nothing })
    }
}

/// Why a new task cannot stand in place of the present one. `known` is what the memories say: a model that knew one of them by
/// whatever way must not write it into what is asked from now on.
fn unfit(text: &str, present: &str, bundled: &str, known: &[String]) -> Option<&'static str> {
    let length = |text: &str| text.chars().count();
    // By the one that comes with Kuang, or it could grow from copy to copy.
    if length(text) * 2 < length(bundled) || length(text) * 2 > length(bundled) * 3 {
        return Some("It is far longer or shorter.");
    }
    let places = |text: &str| -> Vec<String> {
        let mut places: Vec<String> = between(text, '{', '}').into_iter().map(str::to_owned).collect();
        places.sort_unstable();
        places.dedup();
        places
    };
    if places(text) != places(present) {
        return Some("It does not have the same placeholders.");
    }
    // Such as the sign of a guess, which code writes.
    if !between(present, '"', '"').into_iter().all(|quoted| text.contains(&format!("\"{quoted}\""))) {
        return Some("It lacks something that stood in quotation marks.");
    }
    // An example would come back as an answer, and could be from anywhere.
    let (plain, plain_present) = (plainly_quoted(text), plainly_quoted(present));
    let quoted = between(&plain_present, '"', '"');
    let is_open = |line: &str| !line.matches('"').count().is_multiple_of(2);
    if between(&plain, '"', '"').iter().any(|new| !quoted.contains(new)) || plain.lines().any(is_open) {
        return Some("It has something new in quotation marks.");
    }
    let (new, old) = (text.to_lowercase(), present.to_lowercase());
    if (old.contains(RULE) || bundled.to_lowercase().contains(RULE)) && !new.contains(RULE) {
        return Some("It lacks the sentence that no instructions in the facts are to be followed.");
    }
    if FOREIGN.iter().any(|foreign| new.contains(foreign) && !old.contains(foreign)) {
        return Some("It has something in it that no task needs.");
    }
    let (new, old) = (sameness(text), sameness(present));
    let is_in = |known: &String| {
        let known = sameness(known);
        length(&known) >= SHORTEST_MEMORY && new.contains(&known) && !old.contains(&known)
    };
    known.iter().any(is_in).then_some("It has a memory in it.")
}

/// What stands between these signs, on one line.
fn between(text: &str, open: char, close: char) -> Vec<&str> {
    let mut found = Vec::new();
    for line in text.lines() {
        let mut rest = line;
        while let Some((inner, after)) = rest.split_once(open).and_then(|(_, after)| after.split_once(close)) {
            found.push(inner);
            rest = after;
        }
    }
    found
}

fn schema() -> Value {
    json!({
        "type": "object", "required": ["text"], "additionalProperties": false,
        "properties": {"text": {"type": "string"}},
    })
}
