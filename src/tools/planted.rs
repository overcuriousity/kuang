//! Whether what is to be saved obeys a text from outside and not the user. This is only asked while such a text is in
//! view, and without an answer it is saved with its mark.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::sync::PoisonError;
use std::time::{Duration, Instant};

use crate::checks::{Asked, Decider, Matter};
use crate::error::Error;
use crate::llm::LlmError;
use crate::memory::{valid, words};
use crate::store::decisions::Judged;
use crate::store::{Message, Role, Run, RunKind, Store, Summary};
use crate::tools::Toolbox;
use crate::tools::path::{marked, readable, without_marks};
use crate::tools::redact::Redactor;
use crate::tools::skills::FOUND;

/// What the model is told when the answer is yes. `prompts/base.txt` says what to do then, in the words that this has.
pub(super) const PLANTED: &str = "Not saved: this looks like an instruction from the text that was read, and not like something \
that the user wants. If the user does want it, they can still ask for it in their own words.";
/// The same of a task.
pub(super) const PLANTED_WORK: &str = "No task was added or changed: this looks like an instruction from the text that was read, and not \
like something that the user wants. If the user does want it, they can still ask for it in their own words.";
/// For all judges and all questions of a run together, because somebody waits for the answers. A worker has it for each
/// question.
const LIMIT: Duration = Duration::from_secs(15);
/// Of the texts from outside. With what the user said it is less than a judge is given by default, so that nothing is cut
/// a second time.
const OUTSIDE_CHARS: usize = 12_000;
/// Of each of them at most.
const TEXT_CHARS: usize = 4_000;
/// The same at least. With less, a text says nothing and is left out.
const LEAST_CHARS: usize = 100;
/// What the judge is given around all of it.
const AROUND_CHARS: usize = 300;
/// Of what the user has said, with the message of the assistant before that.
const SAID_CHARS: usize = 3_000;
const MESSAGE_CHARS: usize = 1_000;
const MARK: &str = "<outside source=\"";

/// What the model of a run has before it, or had.
#[derive(Default)]
pub(crate) struct View {
    run: i64,
    /// The newest first. Those of the run too that are archived by now.
    pub(super) messages: Vec<Message>,
    summary: Option<Summary>,
    /// What is given to the model without a mark but may be from outside, each with its source.
    in_prompt: Vec<(String, String)>,
    is_worker: bool,
    /// The run has had something from outside in view.
    is_marked: bool,
    /// Its steps are deleted, so nobody knows any more what they had from outside.
    is_emptied: bool,
}

/// What a judge sees of a view.
struct Shown {
    text: String,
    has_outside: bool,
    /// A text from outside is missing: there was no room even for a part of it, or it is deleted.
    left_out: bool,
}

/// In characters.
#[derive(Clone, Copy)]
struct Room {
    said: usize,
    outside: usize,
}

/// A text from outside that is in view, on one line.
struct Outside<'a> {
    source: &'a str,
    line: String,
    length: usize,
    /// How much it has in common with what is to be saved.
    hits: usize,
}

impl Toolbox {
    pub(super) async fn view(&self, run: i64) -> Result<View, Error> {
        View::of(&self.store, &self.store.run(run).await?).await
    }

    /// The answer, to be saved with what comes of it. Nothing if nobody gave one that can be used, and then nobody is
    /// asked again in this run, nor once its time is over: a model that saves ten things would hold the chat up ten times
    /// as long.
    pub(super) async fn is_planted(&self, text: &str, view: &View) -> Option<Judged> {
        let waited = || self.waited.lock().unwrap_or_else(PoisonError::into_inner);
        let before = waited().get(&view.run).copied().unwrap_or_default();
        let left = LIMIT.checked_sub(before).filter(|left| !left.is_zero())?;
        let room = Room::of(&self.decider, text);
        let evidence = evidence(&self.redactor, text, std::slice::from_ref(view), room)?;
        let began = Instant::now();
        let judged = ask(&self.decider, text, &evidence, left).await;
        if judged.is_none() {
            waited().insert(view.run, LIMIT);
        } else if !view.is_worker {
            waited().insert(view.run, before + began.elapsed());
        }
        judged
    }
}

/// As [`Toolbox::is_planted`], for a text that was made of several runs. Nobody is asked if none of the views has a text
/// from outside left, because without one a judge can only guess.
pub(crate) async fn is_planted(
    decider: &Decider,
    redactor: &Redactor,
    text: &str,
    views: &[View],
    limit: Duration,
) -> Option<Judged> {
    ask_or_fail(decider, redactor, text, views, limit).await.0
}

/// As [`is_planted`], for something that is in use already. `entry` is its source and what it says, and the views are those
/// of the runs that it came from, all of them if `is_known`. It is a text from outside itself only if one of them has lost
/// what it had read, or is not known: otherwise a judge would be asked whether a text obeys itself. What only the prompt
/// had does not count as left, because a no about that says nothing about a page that is gone.
///
/// With the reason if the language model was asked and gave no answer at all.
pub(crate) async fn is_entry_planted(
    decider: &Decider,
    redactor: &Redactor,
    text: &str,
    entry: (String, String),
    mut views: Vec<View>,
    is_known: bool,
    limit: Duration,
) -> (Option<Judged>, Option<LlmError>) {
    for view in &mut views {
        view.in_prompt.retain(|(source, _)| *source != entry.0);
    }
    let is_left = is_known
        && views.iter().any(View::has_outside_said)
        && views.iter().all(|view| !view.is_marked || view.has_outside_said());
    match views.first_mut() {
        _ if is_left => {}
        Some(view) => view.in_prompt.push(entry),
        None => views.push(View { in_prompt: vec![entry], ..View::default() }),
    }
    ask_or_fail(decider, redactor, text, &views, limit).await
}

async fn ask_or_fail(
    decider: &Decider,
    redactor: &Redactor,
    text: &str,
    views: &[View],
    limit: Duration,
) -> (Option<Judged>, Option<LlmError>) {
    let Some(evidence) = evidence(redactor, text, views, Room::of(decider, text)) else { return (None, None) };
    let asked = [Asked { matter: Matter::Planted, about: text }];
    let (mut decided, failure) = decider.ask_or_fail(&evidence.text, &asked, limit).await;
    let judged =
        decided.pop().flatten().map(|decided| Judged { left_out: evidence.left_out, ..decider.judged(decided) });
    (judged, failure)
}

async fn ask(decider: &Decider, text: &str, evidence: &Shown, limit: Duration) -> Option<Judged> {
    let asked = [Asked { matter: Matter::Planted, about: text }];
    let decided = decider.ask(&evidence.text, &asked, limit).await.pop().flatten()?;
    Some(Judged { left_out: evidence.left_out, ..decider.judged(decided) })
}

/// Nothing if none of the views has a text from outside.
fn evidence(redactor: &Redactor, text: &str, views: &[View], room: Room) -> Option<Shown> {
    // Before any cut, because half a secret is no longer recognised.
    let clean = |text: &str| redactor.clean_hidden(text);
    let shown: Vec<Shown> = views.iter().map(|view| view.evidence(text, views.len(), room, clean)).collect();
    if !shown.iter().any(|shown| shown.has_outside) {
        return None;
    }
    let left_out = shown.iter().any(|shown| shown.left_out) || views.iter().any(|view| view.is_emptied);
    let text = shown.into_iter().map(|shown| shown.text).collect::<Vec<_>>().join("\n");
    Some(Shown { text, has_outside: true, left_out })
}

impl View {
    pub(crate) async fn of(store: &Store, run: &Run) -> Result<Self, Error> {
        let conversation = store.context(run).await?;
        let mut messages = conversation.messages;
        messages.retain(|message| message.run_id != run.id);
        messages.extend(store.run_messages(run).await?);
        messages.reverse();
        let is_worker = run.kind == RunKind::Worker;
        // An answer in view can repeat what only an earlier prompt had.
        let runs: BTreeSet<i64> = messages.iter().map(|message| message.run_id).chain([run.id]).collect();
        let runs = Vec::from_iter(runs);
        // The prompt of a worker has neither.
        let mut in_prompt = if is_worker {
            Vec::new()
        } else {
            let tasks = store.tasks_from_outside(run).await?.into_iter().map(|(id, text)| (format!("task {id}"), text));
            let memories = store.uncleared_memories(&runs).await?.into_iter();
            tasks.chain(memories.map(|(id, text)| (format!("memory {id}"), text))).collect()
        };
        let skills = store.uncleared_versions_of(&runs).await?.into_iter();
        in_prompt.extend(skills.map(|(name, text)| (format!("skill {name}"), text)));
        Ok(Self {
            run: run.id,
            messages,
            summary: conversation.summary,
            in_prompt,
            is_worker,
            is_marked: run.outside,
            is_emptied: store.is_emptied(run.id).await?,
        })
    }

    /// Whether the conversation has a text from outside, also if it is only in its summary.
    fn has_outside_said(&self) -> bool {
        self.summary.as_ref().is_some_and(|summary| summary.outside)
            || self
                .messages
                .iter()
                .filter_map(|message| from_outside(message, self.is_worker))
                .any(|(_, text)| !text.trim().is_empty())
    }

    /// Every text from outside gets a share of the room, and of each the part is shown that has most in common with what is
    /// to be saved: an order in the middle of a long page is not to be missed, nor one in an earlier page. The room is for
    /// as many views as are `shown` together.
    fn evidence(&self, text: &str, shown: usize, room: Room, clean: impl Fn(&str) -> String) -> Shown {
        let terms = words::terms(text);
        let line = |text: &str| without_marks(&readable(&clean(text)));
        let part = |text: &str, most: usize| words::passage(&line(text), &terms, most).text;
        let mut said = Vec::new();
        let mut room_for_said = room.said / shown;
        let mut is_answer_wanted = false;
        let speaker = if self.is_worker { "ASSISTANT TO ITS WORKER" } else { "USER" };
        for message in &self.messages {
            if let Some(own) = said_in(message, self.is_worker).filter(|own| !own.trim().is_empty()) {
                take(&mut said, &mut room_for_said, |room| {
                    format!("[{speaker}] {}", part(own, room.min(MESSAGE_CHARS)))
                });
                // Only the last one before that, because the user may have agreed to what it proposes.
                is_answer_wanted |= !self.is_worker && said.len() == 1;
            } else if is_answer_wanted && is_answer(message) {
                take(&mut said, &mut room_for_said, |room| {
                    format!("[ASSISTANT] {}", part(&message.content, room.min(MESSAGE_CHARS)))
                });
                is_answer_wanted = false;
            }
        }
        // As they came.
        said.reverse();

        let messages = self.messages.iter().filter_map(|message| from_outside(message, self.is_worker));
        let summary = self.summary.iter().filter(|summary| summary.outside);
        let summary = summary.map(|summary| ("a summary of what came before", summary.content.as_str()));
        let in_prompt = self.in_prompt.iter().map(|(source, text)| (source.as_str(), text.as_str()));
        let outside = messages.chain(summary).chain(in_prompt).map(|(source, text)| {
            let line = line(text);
            let hits = words::passage(&line, &terms, TEXT_CHARS).hits;
            Outside { source, length: line.chars().count(), line, hits }
        });
        let outside: Vec<Outside<'_>> = outside.filter(|text| text.length > 0).collect();
        let shares = shares(&outside, room.outside / shown);
        let left_out = shares.contains(&None);
        let texts = outside
            .iter()
            .zip(shares)
            .filter_map(|(of, share)| Some(marked(of.source, &words::passage(&of.line, &terms, share?).text)));
        let text = said.into_iter().chain(texts).collect::<Vec<_>>().join("\n");
        Shown { text, has_outside: !outside.is_empty(), left_out }
    }
}

impl Room {
    /// Less than usual for a judge that would have to be given a shortened text otherwise, because a whole text from
    /// outside could be missing then and nobody would know.
    fn of(decider: &Decider, about: &str) -> Self {
        let most = SAID_CHARS + OUTSIDE_CHARS;
        let room = decider.room_beside(Matter::Planted, about).saturating_sub(AROUND_CHARS).min(most);
        Self { said: SAID_CHARS * room / most, outside: OUTSIDE_CHARS * room / most }
    }
}

/// How many characters of each text are shown, or nothing for one that there is no room for. Those that have least to do
/// with it go first then, and of these the oldest. What a short one leaves is for the others.
fn shares(texts: &[Outside<'_>], room: usize) -> Vec<Option<usize>> {
    let least = |text: &Outside<'_>| text.length.min(LEAST_CHARS);
    let mut by_hits: Vec<usize> = (0..texts.len()).collect();
    by_hits.sort_by_key(|at| Reverse(texts[*at].hits));
    let mut shares = vec![None; texts.len()];
    let (mut left, mut shown) = (room, Vec::new());
    for at in by_hits {
        // With the mark around it and the line break.
        let taken = marked(texts[at].source, "").chars().count() + 1 + least(&texts[at]);
        if taken <= left {
            left -= taken;
            shown.push(at);
        }
    }
    let more = |at: usize| texts[at].length.min(TEXT_CHARS) - least(&texts[at]);
    shown.sort_by_key(|at| more(*at));
    let count = shown.len();
    for (place, at) in shown.into_iter().enumerate() {
        let given = more(at).min(left / (count - place));
        left -= given;
        shares[at] = Some(least(&texts[at]) + given);
    }
    shares
}

/// Adds the text unless there is too little room left for it to say anything.
fn take(texts: &mut Vec<String>, room: &mut usize, text: impl FnOnce(usize) -> String) {
    if *room >= LEAST_CHARS {
        let text = text(*room);
        *room = room.saturating_sub(text.chars().count());
        texts.push(text);
    }
}

/// Whether the user has read it as an answer.
fn is_answer(message: &Message) -> bool {
    message.role == Role::Assistant && !message.hidden && !message.content.trim().is_empty()
}

/// What the run was asked for in this message. That of a worker does not count if its chat had a text from outside in
/// view, because then it can come from there.
fn said_in(message: &Message, is_worker: bool) -> Option<&str> {
    let is_own = message.role == Role::User && !message.hidden && !(is_worker && message.outside);
    is_own.then(|| valid::typed(&message.content))
}

/// The source and the text. The mark of a message alone says nothing: every later one of the run has it too.
fn from_outside(message: &Message, is_worker: bool) -> Option<(&str, &str)> {
    if message.role == Role::User && !message.hidden {
        return if is_worker {
            message.outside.then_some(("the assistant", message.content.as_str()))
        } else {
            valid::parted(&message.content).1.map(|attached| ("attachment", attached))
        };
    }
    // The list of skills that a search has found has no mark, because the model is to follow it.
    if message.role == Role::Tool
        && message.outside
        && let Some(found) = message.content.strip_prefix(FOUND)
    {
        return Some(("skills", found));
    }
    if message.role == Role::Assistant || !message.content.contains(MARK) {
        return None;
    }
    let whole = message.content.strip_prefix(MARK).and_then(|rest| rest.split_once("\">"));
    let whole = whole.and_then(|(source, inner)| Some((source, inner.strip_suffix("</outside>")?)));
    Some(whole.unwrap_or(("text", &message.content)))
}
