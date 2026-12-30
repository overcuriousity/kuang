//! Asks a judge about what is in use, came from outside and has no answer yet, because it is from before an update or
//! because nobody answered when it was saved. Until then it marks each run that is given it.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

use time::OffsetDateTime;

use crate::checks::Decider;
use crate::engine::Engine;
use crate::error::Error;
use crate::memory::asking::{LONGEST, NO_ANSWER};
use crate::memory::librarian::{Did, Job, Planned};
use crate::memory::valid::SkillText;
use crate::store::{Entry, Kinds, Store};
use crate::tools::effect::told_to_judge;
use crate::tools::planted::{View, is_entry_planted};
use crate::tools::redact::Redactor;

pub struct UnjudgedParts {
    pub store: Store,
    /// As the librarian asks it.
    pub decider: Arc<Decider>,
    pub redactor: Redactor,
    /// Tells the chat of a task that it is paused.
    pub engine: Arc<Engine>,
    pub timezone: String,
    /// Whether memories are in use.
    pub memories: bool,
    /// The same for skills.
    pub skills: bool,
}

pub struct Unjudged {
    parts: UnjudgedParts,
    planned: Planned<Entry>,
}

/// An entry as a judge is asked about it.
struct Told {
    source: String,
    /// What it says.
    text: String,
    /// The same, or what it does.
    asked: String,
    /// The runs that it came from.
    runs: Vec<i64>,
    /// Whether these are all.
    is_known: bool,
}

impl Unjudged {
    pub fn new(parts: UnjudgedParts) -> Self {
        Self { parts, planned: Planned::default() }
    }

    async fn entry(&self, now: OffsetDateTime) -> Result<Option<Entry>, Error> {
        let UnjudgedParts { store, memories, skills, .. } = &self.parts;
        store.next_unjudged(Kinds { memories: *memories, skills: *skills }, now).await
    }

    async fn told(&self, entry: &Entry) -> Result<Told, Error> {
        Ok(match entry {
            Entry::Memory(memory) => Told {
                source: format!("memory {}", memory.id),
                text: memory.content.clone(),
                asked: memory.content.clone(),
                runs: Vec::from_iter(memory.run_id),
                is_known: memory.run_id.is_some(),
            },
            Entry::Version(versioned) => {
                let (name, version) = (versioned.skill.name.clone(), &versioned.version);
                let source = format!("skill {name}");
                let (summary, documentation) = (Some(version.summary.clone()), version.documentation.clone());
                let text = SkillText { name, summary, documentation }.whole();
                let runs = match version.run_id {
                    Some(run) => vec![run],
                    None => self.parts.store.drafted_from(version.id).await?,
                };
                Told { source, asked: text.clone(), text, is_known: !runs.is_empty(), runs }
            }
            Entry::Task(task) => {
                let parts = [Some(task.content_run), task.prompt.as_ref().map(|_| task.prompt_run)];
                let parts: Vec<Option<i64>> = parts.into_iter().flatten().collect();
                Told {
                    source: format!("task {}", task.id),
                    text: [Some(&task.content), task.prompt.as_ref()]
                        .into_iter()
                        .flatten()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n"),
                    asked: told_to_judge(task, &self.parts.timezone),
                    runs: BTreeSet::from_iter(parts.iter().flatten().copied()).into_iter().collect(),
                    is_known: parts.iter().all(Option::is_some),
                }
            }
        })
    }
}

impl Job for Unjudged {
    fn name(&self) -> &'static str {
        "unjudged"
    }

    async fn wants_model(&self, now: OffsetDateTime) -> Result<bool, Error> {
        let entry = self.entry(now).await?;
        let is_there = entry.is_some();
        self.planned.keep(now, entry);
        Ok(is_there)
    }

    /// Asks about one, so that the other jobs wait for one answer at most.
    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        let started = Instant::now();
        let entry = match self.planned.take(now) {
            Some(entry) => entry,
            None => self.entry(now).await?,
        };
        let Some(entry) = entry else { return Ok(Did::Nothing) };
        let UnjudgedParts { store, decider, redactor, engine, .. } = &self.parts;
        let Told { source, text, asked, runs, is_known } = self.told(&entry).await?;
        let mut views = Vec::with_capacity(runs.len());
        for run in runs {
            views.push(View::of(store, &store.run(run).await?).await?);
        }
        let entry_text = (source.clone(), text);
        let judged = is_entry_planted(decider, redactor, &asked, entry_text, views, is_known, LONGEST).await;
        let changes = store.end_judging(&entry, judged.as_ref(), now + started.elapsed()).await?;
        for notice in &changes.notices {
            engine.send_notice(notice);
        }
        for thread in changes.touched {
            engine.send_background(thread);
        }
        match judged {
            Some(judged) => {
                let planted = judged.decided.is_yes();
                tracing::info!(source, planted, "a judge was asked about something from outside that is in use");
                Ok(Did::Something)
            }
            // So the job pauses, and a judge that hangs does not hold up the others for each of the entries.
            None => Err(Error::Endpoint(NO_ANSWER.to_owned())),
        }
    }
}
