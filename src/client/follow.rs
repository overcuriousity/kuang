//! Shows one run until it has ended, through lost events and lost connections.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use super::file;
use super::http::{self, Event, Events, Heard, Run, RunStatus, Server, Step};
use super::terminal::{Screen, no_such_question, numbered_answer, typed_line, yes_or_no};
use super::watch::{self, ASKER, Watch};
use super::{Error, Outcome};
use crate::tools::path;

/// A run normally starts at once.
const START: Duration = Duration::from_secs(2);

pub(super) struct Follower<'a> {
    server: &'a Server,
    screen: &'a mut Screen,
    thread: i64,
    run: i64,
    text: Text,
    calls: HashMap<i64, Call>,
    /// Some events may be missing, so the pieces of an answer that still come may be its middle.
    gap: bool,
    /// The last saved message that is part of `text`.
    message: i64,
    /// The last saved message that an event told of while there was a gap.
    heard: Option<i64>,
    /// A message was saved and nothing is known to have come after it.
    saved: bool,
    /// More text came straight after a saved message. It goes on with it or answers a call that had no event, and
    /// only the run says which.
    unclear: bool,
    /// What the question on the screen is about.
    question: Option<Asked>,
    begun: bool,
    told_of_queue: bool,
    /// Another run has to end before this one begins.
    queued: bool,
    /// For what nobody has asked for, if that is shown at all.
    watch: Option<&'a mut Watch>,
    /// Another run of the thread has ended.
    other_ended: bool,
    /// Lines that were typed while an earlier run waited for a decision, if any are sent after this answer.
    later: Option<&'a mut VecDeque<String>>,
    /// The input has ended, so nothing about an earlier run is asked any more.
    deaf: bool,
    /// When to look at the earlier runs again, after that alone has failed.
    earlier_at: Option<tokio::time::Instant>,
    earlier_patience: Patience,
    /// The screen says that the last answer is being checked.
    checking: bool,
    /// The last message of which the screen says what a check has found.
    doubted: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    Waiting,
    Started,
    Ended,
}

struct Call {
    stage: Stage,
    line: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Asked {
    /// This one, or an earlier one that keeps it waiting.
    run: i64,
    step: i64,
}

struct Decision {
    step: i64,
    allow: bool,
    /// The screen says that it has arrived.
    confirmed: bool,
}

enum Next {
    Listen,
    Ask(i64),
    End(Outcome),
}

impl<'a> Follower<'a> {
    pub(super) fn new(
        server: &'a Server,
        screen: &'a mut Screen,
        thread: i64,
        run: i64,
        watch: Option<&'a mut Watch>,
        later: Option<&'a mut VecDeque<String>>,
    ) -> Self {
        Self {
            server,
            screen,
            thread,
            run,
            text: Text::default(),
            calls: HashMap::new(),
            gap: false,
            message: 0,
            heard: None,
            saved: false,
            unclear: false,
            question: None,
            begun: false,
            told_of_queue: false,
            queued: false,
            watch,
            other_ended: false,
            later,
            deaf: false,
            earlier_at: None,
            earlier_patience: Patience::new(Instant::now()),
            checking: false,
            doubted: None,
        }
    }

    /// `events` must have been opened before the message was sent.
    pub(super) async fn follow(&mut self, events: Events) -> Result<Outcome, Error> {
        let mut events = Some(events);
        let mut fresh = false;
        let mut patience = Patience::new(Instant::now());
        let start = tokio::time::sleep(START);
        tokio::pin!(start);
        loop {
            let mut decision = None;
            // What happened before a stream was opened is not in it.
            let look = std::mem::take(&mut fresh) || {
                let opened = events.as_ref().map(|events| events.opened);
                let pause = if opened.is_none() { patience.pause() } else { Duration::ZERO };
                let earlier_at = self.earlier_at;
                let earlier = async {
                    match earlier_at {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                };
                let next = async {
                    match &mut events {
                        Some(events) => events.next().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    heard = next => match heard {
                        Some(heard) => self.take(heard)?,
                        None => {
                            patience.lasted(opened.map_or(Duration::ZERO, |opened| opened.elapsed()), Instant::now());
                            self.lose(&mut events);
                            false
                        }
                    },
                    line = typed_line(), if self.question.is_some() => {
                        if line.is_some() {
                            self.screen.typed();
                        }
                        decision = self.answered(line);
                        false
                    },
                    () = &mut start, if !self.begun => {
                        self.begun = true;
                        true
                    },
                    () = tokio::time::sleep(pause), if opened.is_none() => true,
                    () = earlier => {
                        self.earlier_at = None;
                        true
                    },
                }
            };
            if std::mem::take(&mut self.other_ended) {
                self.show_others().await?;
            }
            let mut answered = false;
            if look {
                match self.server.run(self.run).await {
                    Ok(run) => {
                        answered = true;
                        patience.answered(Instant::now());
                        match self.see(&run)? {
                            Next::End(outcome) => {
                                if let Some(watch) = &mut self.watch {
                                    watch.forget_turn();
                                }
                                return Ok(outcome);
                            }
                            Next::Ask(step) => decision = self.ask(step, &run),
                            Next::Listen => {}
                        }
                        match self.see_earlier(run.status).await {
                            Ok(()) => {
                                self.earlier_at = None;
                                self.earlier_patience = Patience::new(Instant::now());
                            }
                            // The stream is as good as before.
                            Err(error) if error.may_pass() => {
                                self.earlier_at = Some(tokio::time::Instant::now() + self.earlier_patience.pause());
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    Err(error) if error.may_pass() => {
                        if patience.is_over(Instant::now()) {
                            return Err(self.gone());
                        }
                        self.lose(&mut events);
                    }
                    Err(error) => return Err(error),
                }
            }
            if let Some(Decision { step, allow, confirmed }) = decision {
                match self.server.decide(step, allow).await {
                    Ok(()) => {
                        self.forget(step);
                        if confirmed {
                            self.screen.notice(if allow { "Allowed." } else { "Declined." });
                        }
                    }
                    // Decided elsewhere in the meantime.
                    Err(Error::Refused { status: 409, sentence }) => {
                        self.forget(step);
                        self.screen.notice(&sentence);
                    }
                    // The run is asked for again and then says whether the decision has arrived.
                    Err(error) if error.may_pass() => self.lose(&mut events),
                    Err(error) => return Err(error),
                }
            }
            // Only after the run, because the server may refuse a stream and still tell how the run stands.
            if look && events.is_none() && answered {
                events = self.server.events(self.thread, 0).await.ok();
                fresh = events.is_some();
            }
        }
    }

    /// What a typed line says about the call on the screen. That of an earlier run has to be named by its number,
    /// because the line can be the next message.
    fn answered(&mut self, line: Option<String>) -> Option<Decision> {
        let Asked { run, step } = self.question?;
        if run == self.run {
            self.question = None;
            // The number is not asked for here, but does no harm.
            let allows = |line: String| yes_or_no(&line) == Some(true) || numbered_answer(&line) == Some((step, true));
            return Some(Decision { step, allow: line.is_some_and(allows), confirmed: false });
        }
        let Some(line) = line else {
            self.question = None;
            self.deaf = true;
            self.told_of_queue = true;
            self.screen.notice("The call still waits for your decision on the web page.");
            return None;
        };
        if let Some((number, allow)) = numbered_answer(&line) {
            // A worker can have asked at the prompt before.
            let mut open = self.watch.as_ref().map(|watch| watch.open_questions()).unwrap_or_default();
            open.insert(step);
            if !open.contains(&number) {
                self.screen.notice(&no_such_question(number, &open));
                return None;
            }
            self.question = self.question.filter(|question| question.step != number);
            return Some(Decision { step: number, allow, confirmed: true });
        }
        if line.trim().is_empty() {
            return None;
        }
        let kept = self.later.as_mut().map(|later| later.push_back(line)).is_some();
        let sent = if kept { "This is sent after the answer. " } else { "" };
        self.screen.notice(&format!("{sent}Answer y {step} or n {step} to the question."));
        None
    }

    fn forget(&mut self, step: i64) {
        if let Some(watch) = &mut self.watch {
            watch.forget(step);
        }
    }

    /// The answers that come before this one in the thread. Any other has to wait until this one is complete.
    async fn show_others(&mut self) -> Result<(), Error> {
        let begun = !(self.calls.is_empty() && self.text.target.is_empty() && self.text.shown.is_empty());
        let Some(watch) = self.watch.as_mut().filter(|_| !begun) else { return Ok(()) };
        while let Some(run) = watch.ended(self.server).await {
            watch::show(self.screen, &run)?;
        }
        Ok(())
    }

    /// While this run is queued, a call of an earlier one can be what everything waits for.
    async fn see_earlier(&mut self, status: RunStatus) -> Result<(), Error> {
        self.queued = status == RunStatus::Queued;
        let asks = self.screen.asks && !self.deaf;
        let waiting = if self.queued && asks { self.waiting_earlier().await? } else { None };
        let asked = waiting.as_ref().map(|(run, step)| Asked { run: *run, step: step.id });
        if let Some(settled) = self.question.filter(|question| question.run != self.run && Some(*question) != asked) {
            self.question = None;
            self.forget(settled.step);
            self.screen.notice("Kuang no longer waits for your decision.");
        }
        match (waiting, asked) {
            (Some((_, step)), Some(_)) => {
                if self.question != asked {
                    let takes_messages = self.later.is_some();
                    let input = Some((&step.input, step.why.as_deref()));
                    self.screen.ask_for_number(ASKER, step.id, &line(&step), input, takes_messages);
                    self.question = asked;
                    if let Some(watch) = &mut self.watch {
                        watch.has_shown(step.id);
                    }
                }
            }
            _ if self.queued && !std::mem::replace(&mut self.told_of_queue, true) => {
                let where_to = if asks { "" } else { " or waits for your decision on the web page" };
                self.screen.notice(&format!("An earlier message in this thread is still being answered{where_to}."));
            }
            _ => {}
        }
        Ok(())
    }

    async fn waiting_earlier(&self) -> Result<Option<(i64, Step)>, Error> {
        let runs = match self.server.runs(self.thread, None).await {
            // The server is too old to tell.
            Err(Error::Refused { status: 404, .. }) => return Ok(None),
            runs => runs?,
        };
        for run in runs.iter().filter(|run| run.id < self.run && !run.status.has_ended()) {
            if let Some(step) = self.server.run(run.id).await?.steps.into_iter().find(waits) {
                return Ok(Some((run.id, step)));
            }
        }
        Ok(None)
    }

    fn lose(&mut self, events: &mut Option<Events>) {
        *events = None;
        self.question = None;
        if !std::mem::replace(&mut self.gap, true) {
            self.screen.notice("The connection broke; trying again.");
        }
    }

    fn gone(&self) -> Error {
        Error::Failed(format!(
            "{} has not answered for {} minutes; the run continues on the server, so look at the thread later.",
            self.server.name(),
            PATIENCE.as_secs() / 60
        ))
    }

    /// True when the run has to be asked for.
    fn take(&mut self, heard: Heard) -> Result<bool, Error> {
        let event = match heard {
            Heard::Resync => {
                self.gap = true;
                return Ok(true);
            }
            Heard::Event { run, event } if run == self.run => event,
            Heard::Event { run, event } => {
                self.other_ended |= matches!(event, Event::Ended);
                let of_question = self.question.is_some_and(|question| question.run == run);
                return Ok(match event {
                    Event::ApprovalNeeded { .. } => !self.begun || self.queued,
                    Event::ToolStarted { .. } | Event::ToolEnded { .. } | Event::Ended => of_question,
                    _ => false,
                });
            }
        };
        let begins = !matches!(event, Event::Queued);
        self.begun |= begins;
        self.queued &= !begins;
        match event {
            Event::Delta { .. } | Event::DraftDropped if self.gap => {}
            Event::Delta { text } => {
                self.text.push(&text);
                if std::mem::take(&mut self.saved) {
                    self.unclear = true;
                    return Ok(true);
                }
                self.show(false)?;
            }
            Event::DraftDropped => self.text.drop_draft(),
            Event::Reply { message, markdown } => {
                self.checking = false;
                if self.gap {
                    self.heard = Some(message);
                    return Ok(true);
                }
                if message > self.message {
                    self.message = message;
                    self.text.save(&markdown);
                    self.saved = true;
                    self.show(false)?;
                }
            }
            Event::ToolStarted { step, line } => {
                self.reach(step, Stage::Started, true, line);
            }
            Event::ToolEnded { step, ok } => match self.calls.get(&step) {
                Some(call) => {
                    let line = call.line.clone();
                    self.reach(step, Stage::Ended, ok, line);
                }
                None => {
                    self.gap = true;
                    return Ok(true);
                }
            },
            Event::ApprovalNeeded { step, line } => {
                self.reach(step, Stage::Waiting, true, line);
                return Ok(true);
            }
            // After a gap the run says how the check stands.
            Event::Checking | Event::Checked { .. } if self.gap => {}
            Event::Checking => self.check(),
            // Without a terminal only the last answer is shown, and that is not known yet.
            Event::Checked { message, questions } if self.screen.live => self.doubt(message, http::doubt(&questions)),
            Event::Checked { .. } => {}
            Event::Ended => return Ok(true),
            Event::Queued | Event::Started | Event::Background | Event::Unknown => {}
        }
        Ok(false)
    }

    fn check(&mut self) {
        if !std::mem::replace(&mut self.checking, true) {
            self.screen.under_way("Checking the answer");
        }
    }

    fn doubt(&mut self, message: i64, doubt: Option<String>) {
        if let Some(doubt) = doubt.filter(|_| self.doubted != Some(message)) {
            self.doubted = Some(message);
            self.screen.notice(&doubt);
        }
    }

    /// Shows how far a call is, unless that is known already.
    fn reach(&mut self, step: i64, stage: Stage, ok: bool, line: String) {
        let known = self.calls.get(&step).map(|call| call.stage);
        if known >= Some(stage) {
            return;
        }
        if self.question.is_some_and(|question| question.step == step) {
            self.question = None;
        }
        // This is newer than everything known of the run, so no piece of an answer after it can be missing.
        self.gap = false;
        self.start_over();
        match stage {
            Stage::Waiting => {}
            Stage::Started => self.screen.call(&line),
            Stage::Ended => self.screen.call_ended(&line, ok, known == Some(Stage::Started)),
        }
        match self.calls.entry(step) {
            Entry::Occupied(mut call) => call.get_mut().stage = stage,
            Entry::Vacant(free) => drop(free.insert(Call { stage, line })),
        }
    }

    /// What was said before a call is not part of the answer after it.
    fn start_over(&mut self) {
        if !self.screen.live && !self.text.target.trim().is_empty() {
            self.screen.remark(&self.text.target);
        }
        self.text = Text::default();
        self.saved = false;
        self.unclear = false;
    }

    /// To be called when the user wants no more of this. The terminal drops what is typed at Ctrl-C, and so do we.
    pub(super) fn stop(&mut self) {
        let typed = self.later.as_mut().is_some_and(|later| !std::mem::take(&mut **later).is_empty());
        self.screen.notice(if typed { "Stopping; what you typed meanwhile is not sent." } else { "Stopping." });
    }

    /// Shows how a run that was stopped has ended.
    pub(super) fn end(&mut self, run: &Run) -> Result<Outcome, Error> {
        Ok(match self.see(run)? {
            Next::End(outcome) => outcome,
            Next::Listen | Next::Ask(_) => Outcome::Cancelled,
        })
    }

    fn see(&mut self, run: &Run) -> Result<Next, Error> {
        let outcome = match run.status {
            RunStatus::Done => Some(Outcome::Done),
            RunStatus::Failed => Some(Outcome::Failed),
            RunStatus::Cancelled | RunStatus::Skipped => Some(Outcome::Cancelled),
            RunStatus::Queued | RunStatus::Open => None,
        };
        let answer = run.reply.as_ref().map_or("", |reply| &reply.text);
        let draft = std::mem::take(&mut self.unclear).then(|| self.text.draft().to_owned());
        if draft.is_some() {
            self.text.drop_draft();
        }
        if self.gap || outcome.is_some() {
            self.catch_up(run, answer);
            self.show(outcome == Some(Outcome::Done))?;
        } else if let Some(draft) = draft {
            match rest(&self.text.saved, answer).filter(|_| !answer.is_empty()) {
                None => {
                    self.catch_up_calls(run);
                    self.start_over();
                    self.screen.end_line();
                }
                // The draft may have been saved since.
                Some(more) => {
                    let continues = run.reply.as_ref().is_some_and(|reply| reply.continues);
                    let new_part = if more.is_empty() { !continues } else { more.starts_with(BETWEEN) };
                    if new_part {
                        self.text.save(BETWEEN);
                    }
                }
            }
            self.text.push(&draft);
            self.show(false)?;
        }
        if let Some(outcome) = outcome {
            self.finish(outcome, run, answer)?;
            return Ok(Next::End(outcome));
        }
        if run.steps.last().is_some_and(|step| step.kind == "check" && step.status == "started") {
            self.check();
        }
        let waiting = run.steps.iter().find(|step| waits(step));
        Ok(match waiting {
            Some(step) if self.question != Some(Asked { run: self.run, step: step.id }) => Next::Ask(step.id),
            _ => Next::Listen,
        })
    }

    fn catch_up(&mut self, run: &Run, answer: &str) {
        let shown = &self.text.shown;
        let same = !answer.is_empty() && !shown.is_empty() && rest(shown, answer).is_some();
        // Without a saved answer, the text on the screen can be the beginning of the one that is being written, unless
        // a call is the last thing that happened.
        let at_call = run.steps.last().is_some_and(|step| step.kind == "tool");
        if !same && (shown.is_empty() || at_call || !answer.is_empty()) {
            self.catch_up_calls(run);
        }
        self.text.replace(answer);
        if let Some(reply) = &run.reply {
            self.message = reply.message;
            // The stream has just told of this message, so what comes next is complete.
            if self.heard.take() == Some(reply.message) {
                self.gap = false;
                self.saved = true;
            }
        }
    }

    /// Also those that had no event, because they were refused before they began.
    fn catch_up_calls(&mut self, run: &Run) {
        let gap = self.gap;
        for step in run.steps.iter().filter(|step| step.kind == "tool") {
            let stage = match step.status.as_str() {
                "waiting" => continue,
                "approved" | "started" => Stage::Started,
                _ => Stage::Ended,
            };
            self.reach(step.id, stage, step.status == "done", line(step));
        }
        self.gap = gap;
    }

    fn ask(&mut self, step: i64, run: &Run) -> Option<Decision> {
        let step = run.steps.iter().find(|s| s.id == step)?;
        self.reach(step.id, Stage::Waiting, true, line(step));
        if self.screen.asks {
            self.screen.ask(&line(step), &step.input, step.why.as_deref());
            self.question = Some(Asked { run: self.run, step: step.id });
            return None;
        }
        self.screen.notice("The next call is declined, because there is no terminal to ask on.");
        Some(Decision { step: step.id, allow: false, confirmed: false })
    }

    fn show(&mut self, last: bool) -> Result<(), Error> {
        let Some(piece) = self.text.next(last) else { return Ok(()) };
        if !self.screen.live {
            return Ok(());
        }
        match piece {
            Piece::More(text) => self.screen.print(&text),
            Piece::Again(text) => {
                self.screen.notice("The answer starts again.");
                self.screen.print(&text)
            }
        }
    }

    fn finish(&mut self, outcome: Outcome, run: &Run, answer: &str) -> Result<(), Error> {
        match outcome {
            Outcome::Done => {
                if !self.screen.live {
                    self.screen.print_whole(answer)?;
                }
                self.screen.end_line();
                if let Some(reply) = &run.reply {
                    self.doubt(reply.message, reply.doubt());
                }
            }
            Outcome::Failed => {
                let sentence = run.error.as_deref().unwrap_or("The run failed; its page on the web says more.");
                self.screen.error(sentence);
            }
            Outcome::Cancelled => self.screen.notice("Stopped."),
        }
        // Also when the run has failed later, because they are given.
        file::tell(self.screen, &run.files);
        Ok(())
    }
}

/// What the server puts between two messages of one answer, unless the second goes on in the middle of the first.
const BETWEEN: &str = "\n\n";

/// As the events give it, so that a call looks the same either way.
fn line(step: &Step) -> String {
    path::line(&step.name, &step.input)
}

/// For the owner.
fn waits(step: &Step) -> bool {
    step.kind == "tool" && step.status == "waiting"
}

/// The text since the last call.
#[derive(Default)]
struct Text {
    /// Of saved messages.
    saved: String,
    /// With the draft of the next message.
    target: String,
    /// On the screen, or held back for a pipe.
    shown: String,
    /// `shown` is not `target`.
    behind: bool,
}

enum Piece {
    More(String),
    /// What is on the screen has turned out to be another text.
    Again(String),
}

impl Text {
    fn push(&mut self, delta: &str) {
        self.target.push_str(delta);
        self.behind = true;
    }

    fn drop_draft(&mut self) {
        self.target.clone_from(&self.saved);
        self.behind = true;
    }

    fn draft(&self) -> &str {
        self.target.get(self.saved.len()..).unwrap_or_default()
    }

    fn save(&mut self, message: &str) {
        self.saved.push_str(message);
        self.target.clone_from(&self.saved);
        self.behind = true;
    }

    fn replace(&mut self, saved: &str) {
        saved.clone_into(&mut self.saved);
        saved.clone_into(&mut self.target);
        self.behind = true;
    }

    /// What to show now. After a dropped draft, a new one that begins the same is waited for until it says more or
    /// something else. `last` says that no more will come.
    fn next(&mut self, last: bool) -> Option<Piece> {
        if !std::mem::take(&mut self.behind) || self.target.is_empty() {
            return None;
        }
        let piece = match rest(&self.shown, &self.target) {
            Some(more) => Piece::More(more.to_owned()),
            None if !last && rest(&self.target, &self.shown).is_some() => return None,
            None => Piece::Again(self.target.clone()),
        };
        self.shown.clone_from(&self.target);
        Some(piece)
    }
}

/// What `whole` has after `start`, if it begins with that. White space may differ, because the server puts a blank line
/// between messages that arrive without one.
fn rest<'a>(start: &str, whole: &'a str) -> Option<&'a str> {
    if let Some(rest) = whole.strip_prefix(start) {
        return Some(rest);
    }
    let mut chars = whole.chars();
    for expected in start.chars().filter(|c| !c.is_whitespace()) {
        if chars.find(|c| !c.is_whitespace()) != Some(expected) {
            return None;
        }
    }
    Some(chars.as_str())
}

/// How long the server may stay away.
const PATIENCE: Duration = Duration::from_secs(120);
const FIRST_PAUSE: Duration = Duration::from_millis(500);
const LONGEST_PAUSE: Duration = Duration::from_secs(10);
/// A stream that breaks sooner does not make the next pause short again, or a proxy that cuts every stream would lead
/// to more requests than the server allows.
const STEADY: Duration = Duration::from_secs(30);

pub(super) struct Patience {
    last_answer: Instant,
    pause: Duration,
}

impl Patience {
    pub(super) fn new(now: Instant) -> Self {
        Self { last_answer: now, pause: FIRST_PAUSE }
    }

    pub(super) fn pause(&mut self) -> Duration {
        let pause = self.pause;
        self.pause = (pause * 2).min(LONGEST_PAUSE);
        pause
    }

    /// To be called when a stream breaks that was open for this long.
    pub(super) fn lasted(&mut self, time: Duration, now: Instant) {
        self.last_answer = now;
        if time >= STEADY {
            self.pause = FIRST_PAUSE;
        }
    }

    fn answered(&mut self, now: Instant) {
        self.last_answer = now;
    }

    fn is_over(&self, now: Instant) -> bool {
        now.duration_since(self.last_answer) >= PATIENCE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a reader has seen after each change, with `|` where the answer starts again.
    fn read(changes: impl FnOnce(&mut Text, &mut dyn FnMut(&mut Text, bool))) -> String {
        let mut seen = String::new();
        changes(&mut Text::default(), &mut |text, last| match text.next(last) {
            Some(Piece::More(more)) => seen.push_str(&more),
            Some(Piece::Again(all)) => seen.push_str(&format!("|{all}")),
            None => {}
        });
        seen
    }

    fn push(text: &mut Text, show: &mut dyn FnMut(&mut Text, bool), pieces: &[&str]) {
        for piece in pieces {
            text.push(piece);
            show(text, false);
        }
    }

    #[test]
    fn a_draft_that_is_written_again_the_same_way_is_shown_once() {
        let seen = read(|text, show| {
            push(text, show, &["One ", "two"]);
            text.drop_draft();
            show(text, false);
            push(text, show, &["On", "e two", " three"]);
            text.save("One two three");
            show(text, true);
        });
        assert_eq!(seen, "One two three");
    }

    #[test]
    fn a_draft_that_turns_out_different_starts_again() {
        let seen = read(|text, show| {
            push(text, show, &["One ", "two"]);
            text.drop_draft();
            push(text, show, &["One", " six"]);
        });
        assert_eq!(seen, "One two|One six");
        let shorter = read(|text, show| {
            push(text, show, &["One two"]);
            text.save("One");
            show(text, true);
        });
        assert_eq!(shorter, "One two|One");
    }

    #[test]
    fn only_the_rest_of_a_saved_answer_is_shown_after_a_gap() {
        let seen = read(|text, show| {
            push(text, show, &["One ", "two"]);
            text.replace("One two three");
            show(text, false);
            text.replace("One two three\n\nfour");
            show(text, true);
        });
        assert_eq!(seen, "One two three\n\nfour");
        assert_eq!(rest("ab c", "ab\n\nc d"), Some(" d"));
        assert_eq!(rest("ab", "a"), None);
    }

    #[test]
    fn the_server_may_stay_away_for_two_minutes() {
        let start = Instant::now();
        let mut patience = Patience::new(start);
        let pauses: Vec<f32> = (0..7).map(|_| patience.pause().as_secs_f32()).collect();
        assert_eq!(pauses, [0.5, 1.0, 2.0, 4.0, 8.0, 10.0, 10.0]);
        patience.lasted(Duration::from_secs(1), start);
        assert_eq!(patience.pause(), LONGEST_PAUSE);
        patience.lasted(STEADY, start);
        assert_eq!(patience.pause(), FIRST_PAUSE);
        assert!(!patience.is_over(start + Duration::from_secs(119)));
        assert!(patience.is_over(start + Duration::from_secs(120)));
        patience.answered(start + Duration::from_secs(60));
        assert!(!patience.is_over(start + Duration::from_secs(179)));
    }
}
