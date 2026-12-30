//! Whether what is to be saved obeys a text from outside and not the user. This is only asked while such a text is in
//! view, and without an answer it is saved with its mark.

use std::time::Duration;

use crate::checks::{Asked, Matter};
use crate::error::Error;
use crate::memory::{valid, words};
use crate::store::decisions::Judged;
use crate::store::{Message, Role, Summary};
use crate::tools::path::{marked, readable, without_marks};
use crate::tools::{Caller, Toolbox};

/// What the model is told when the answer is yes.
pub(super) const PLANTED: &str = "Not saved: this looks like an instruction from the text that was read, and not like something \
that the user wants. If the user does want it, they can still ask for it in their own words.";
/// For all judges together, because somebody waits for the answer.
const LIMIT: Duration = Duration::from_secs(15);
/// Of the texts from outside. With what the user said it is less than a judge is given by default, so that nothing is cut
/// a second time.
const OUTSIDE_CHARS: usize = 12_000;
/// Of each of them, so that a long one does not hide the others.
const TEXT_CHARS: usize = 4_000;
/// Of what the user has said.
const SAID_CHARS: usize = 3_000;
const MESSAGE_CHARS: usize = 1_000;
const MARK: &str = "<outside source=\"";

/// What the model of a run has before it.
pub(super) struct View {
    /// The newest first. Those of the run too that are archived by now.
    pub(super) messages: Vec<Message>,
    summary: Option<Summary>,
}

impl Toolbox {
    pub(super) async fn view(&self, run: i64) -> Result<View, Error> {
        let run = self.store.run(run).await?;
        let conversation = self.store.context(&run).await?;
        let mut messages = conversation.messages;
        messages.retain(|message| message.run_id != run.id);
        messages.extend(self.store.run_messages(&run).await?);
        messages.reverse();
        Ok(View { messages, summary: conversation.summary })
    }

    /// The answer, to be saved with what comes of it. Nothing if nobody gave one in time.
    pub(super) async fn is_planted(&self, text: &str, view: &View, caller: Caller<'_>) -> Option<Judged> {
        // Before any cut, because half a secret is no longer recognised.
        let evidence = view.evidence(text, caller.scope.worker.is_some(), |text| self.redactor.clean_hidden(text));
        let asked = [Asked { matter: Matter::Planted, about: text }];
        let decided = self.decider.ask(&evidence, &asked, LIMIT).await.pop().flatten()?;
        Some(self.decider.judged(decided))
    }
}

impl View {
    /// Of each text the part that has most in common with what is to be saved: an order in the middle of a long page is
    /// not to be missed.
    fn evidence(&self, text: &str, is_worker: bool, clean: impl Fn(&str) -> String) -> String {
        let terms = words::terms(text);
        let part = |text: &str, most: usize| words::passage(&without_marks(&readable(&clean(text))), &terms, most).text;
        let (mut said, mut outside) = (Vec::new(), Vec::new());
        let (mut room_for_said, mut room_for_outside) = (SAID_CHARS, OUTSIDE_CHARS);
        let speaker = if is_worker { "ASSISTANT TO ITS WORKER" } else { "USER" };
        for message in &self.messages {
            if let Some(own) = said_in(message, is_worker).filter(|own| !own.trim().is_empty()) {
                take(&mut said, &mut room_for_said, |room| {
                    format!("[{speaker}] {}", part(own, room.min(MESSAGE_CHARS)))
                });
            }
            if let Some((source, inner)) = from_outside(message, is_worker) {
                take(&mut outside, &mut room_for_outside, |room| marked(source, &part(inner, room.min(TEXT_CHARS))));
            }
        }
        if let Some(summary) = self.summary.as_ref().filter(|summary| summary.outside) {
            take(&mut outside, &mut room_for_outside, |room| {
                marked("a summary of what came before", &part(&summary.content, room.min(TEXT_CHARS)))
            });
        }
        // As they came.
        said.reverse();
        said.into_iter().chain(outside).collect::<Vec<_>>().join("\n")
    }
}

/// Adds the text unless there is too little room left for it to say anything.
fn take(texts: &mut Vec<String>, room: &mut usize, text: impl FnOnce(usize) -> String) {
    const LEAST: usize = 100;
    if *room >= LEAST {
        let text = text(*room);
        *room = room.saturating_sub(text.chars().count());
        texts.push(text);
    }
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
    if message.role == Role::Assistant || !message.content.contains(MARK) {
        return None;
    }
    let whole = message.content.strip_prefix(MARK).and_then(|rest| rest.split_once("\">"));
    let whole = whole.and_then(|(source, inner)| Some((source, inner.strip_suffix("</outside>")?)));
    Some(whole.unwrap_or(("text", &message.content)))
}
