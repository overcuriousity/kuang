//! What comes up in a thread by itself while the chat is at its prompt: answers to reports, notices, and calls that
//! wait for the owner.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::Error;
use super::file;
use super::follow::Patience;
use super::http::{Event, Events, Heard, PAGE, Run, RunStatus, Server};
use super::terminal::Screen;
use crate::tools::path;

/// The workers of a busy thread can change many times a second, and one address may send two requests a second.
const BETWEEN_LOOKS: Duration = Duration::from_secs(1);

/// Who wants to make a call of the chat itself.
pub(super) const ASKER: &str = "Kuang";

pub(super) enum News {
    /// A run that nobody has asked for has ended.
    Ended(Run),
    Question {
        question: Question,
        /// It has not been on the screen yet.
        is_new: bool,
    },
    /// The question on the screen was answered elsewhere, or its run was stopped.
    Settled(Question),
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Question {
    pub(super) step: i64,
    /// Nothing for a call of the chat itself.
    pub(super) worker: Option<i64>,
    pub(super) line: String,
    pub(super) input: Value,
    pub(super) why: Option<String>,
}

impl Question {
    pub(super) fn who(&self) -> String {
        self.worker.map_or_else(|| ASKER.to_owned(), |worker| format!("Worker {worker}"))
    }
}

pub(super) struct Watch {
    thread: i64,
    /// Open while the chat is at the prompt.
    events: Option<Events>,
    connect_at: Instant,
    patience: Patience,
    /// The server refuses to tell anything, for instance because the token was revoked.
    over: bool,
    /// The newest run that is known.
    last: i64,
    /// Those that nobody has asked for and that have not been shown. A run that is neither here nor newer than `last`
    /// is never shown, so that none is shown twice.
    open: BTreeSet<i64>,
    runs_due: bool,
    /// A guest has no workers.
    has_workers: bool,
    workers_due: Option<Instant>,
    looked: Option<Instant>,
    /// Of a run in `open`.
    own_question: Option<Question>,
    of_workers: Vec<Question>,
    asked: Option<Question>,
    /// The calls that were asked about and are not known to be decided. Their input has been shown.
    shown: BTreeSet<i64>,
    /// As `shown`, for those that came up during an answer. The watch may not find them.
    of_turn: BTreeSet<i64>,
    /// Something else stands below the question by now.
    covered: bool,
}

impl Watch {
    /// Nothing when the server is too old to tell of its runs. What has ended by now is not news.
    pub(super) async fn start(server: &Server, thread: i64) -> Result<Option<Self>, Error> {
        let runs = match server.runs(thread, None).await {
            Ok(runs) => runs,
            Err(Error::Refused { status: 404, .. }) => return Ok(None),
            Err(error) => return Err(error),
        };
        let now = Instant::now();
        Ok(Some(Self {
            thread,
            events: None,
            connect_at: now,
            patience: Patience::new(now),
            over: false,
            last: runs.iter().map(|run| run.id).max().unwrap_or_default(),
            open: runs.iter().filter(|run| run.unasked && !run.status.has_ended()).map(|run| run.id).collect(),
            runs_due: true,
            has_workers: true,
            workers_due: None,
            looked: None,
            own_question: None,
            of_workers: Vec::new(),
            asked: None,
            shown: BTreeSet::new(),
            of_turn: BTreeSet::new(),
            covered: false,
        }))
    }

    /// Nothing is lost when this is dropped while it waits. Trouble with the connection is not told, because nobody
    /// waits for an answer.
    pub(super) async fn next(&mut self, server: &Server) -> News {
        loop {
            if self.over {
                std::future::pending::<()>().await;
            }
            match self.look(server).await {
                Ok(Some(news)) => return news,
                Ok(None) => {}
                Err(error) if error.may_pass() => self.lose(),
                Err(_) => {
                    self.over = true;
                    self.events = None;
                }
            }
        }
    }

    async fn look(&mut self, server: &Server) -> Result<Option<News>, Error> {
        if self.events.is_none() {
            tokio::time::sleep_until(self.connect_at.into()).await;
            self.events = Some(server.events(self.thread, 0).await?);
            // What happened before a stream was opened is not in it.
            self.look_at_all();
        }
        if self.runs_due
            && let Some(run) = self.look_at_runs(server).await?
        {
            return Ok(Some(News::Ended(run)));
        }
        if self.workers_due.is_some_and(|due| due <= Instant::now()) {
            self.look_at_workers(server).await?;
        }
        if let Some(news) = self.question() {
            return Ok(Some(news));
        }
        let Some(events) = &mut self.events else { return Ok(None) };
        let due = self.workers_due;
        let looking = async move {
            match due {
                Some(due) => tokio::time::sleep_until(due.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            heard = events.next() => match heard {
                Some(heard) => self.take(heard),
                None => self.lose(),
            },
            () = looking => {}
        }
        Ok(None)
    }

    fn look_at_all(&mut self) {
        self.runs_due = true;
        self.look_at_workers_soon();
    }

    fn look_at_workers_soon(&mut self) {
        if self.has_workers && self.workers_due.is_none() {
            let now = Instant::now();
            self.workers_due = Some(self.looked.map_or(now, |looked| now.max(looked + BETWEEN_LOOKS)));
        }
    }

    fn take(&mut self, heard: Heard) {
        let Heard::Event { run, event } = heard else { return self.look_at_all() };
        let new = self.open.contains(&run) || run > self.last;
        match event {
            Event::Background => self.look_at_workers_soon(),
            Event::Ended | Event::ApprovalNeeded { .. } => self.runs_due |= new,
            Event::ToolStarted { .. } | Event::ToolEnded { .. } => self.runs_due |= new && self.own_question.is_some(),
            _ => {}
        }
    }

    /// The next run that has ended and that nobody has asked for. It is given once, so it has to be shown.
    async fn look_at_runs(&mut self, server: &Server) -> Result<Option<Run>, Error> {
        loop {
            let runs = server.runs(self.thread, Some(self.last)).await?;
            for run in &runs {
                self.last = self.last.max(run.id);
                if run.unasked {
                    self.open.insert(run.id);
                }
            }
            if runs.len() < PAGE {
                break;
            }
        }
        let mut question = None;
        for id in self.open.clone() {
            let run = server.run(id).await?;
            // At once, not only after the look at the workers. Otherwise a line for a call whose run the user has seen
            // end would still be taken for a decision.
            for step in run.steps.iter().filter(|step| step.status != "waiting") {
                self.forget(step.id);
            }
            if run.status.has_ended() {
                self.open.remove(&id);
                return Ok(Some(run));
            }
            question = question.or_else(|| {
                let step = run.steps.into_iter().find(|step| step.kind == "tool" && step.status == "waiting")?;
                let line = path::line(&step.name, &step.input);
                Some(Question { step: step.id, worker: None, line, input: step.input, why: step.why })
            });
        }
        self.own_question = question;
        self.runs_due = false;
        Ok(None)
    }

    async fn look_at_workers(&mut self, server: &Server) -> Result<(), Error> {
        let workers = match server.workers(self.thread).await {
            Err(Error::Refused { status: 403 | 404, .. }) => {
                self.has_workers = false;
                Vec::new()
            }
            workers => workers?,
        };
        self.of_workers = workers
            .into_iter()
            .filter_map(|worker| {
                let approval = worker.approval?;
                let (line, input, why) = (approval.line, approval.input, approval.why);
                Some(Question { step: approval.step, worker: Some(worker.run), line, input, why })
            })
            .collect();
        self.workers_due = None;
        self.looked = Some(Instant::now());
        Ok(())
    }

    fn question(&mut self) -> Option<News> {
        self.forget_settled();
        let mut waiting = self.own_question.iter().chain(&self.of_workers);
        let covered = std::mem::take(&mut self.covered);
        let next = match &self.asked {
            Some(asked) => waiting.find(|question| question.step == asked.step),
            None => waiting.next(),
        };
        match next.cloned() {
            Some(_) if self.asked.is_some() && !covered => None,
            Some(question) => {
                self.asked = Some(question.clone());
                Some(News::Question { is_new: self.shown.insert(question.step), question })
            }
            None => {
                let asked = self.asked.take()?;
                self.shown.remove(&asked.step);
                Some(News::Settled(asked))
            }
        }
    }

    /// The calls that an answer can be meant for. A question may have been asked before the last message.
    pub(super) fn open_questions(&self) -> BTreeSet<i64> {
        self.shown.union(&self.of_turn).copied().collect()
    }

    /// For a call that was asked about while something else had the thread.
    pub(super) fn has_shown(&mut self, step: i64) {
        self.of_turn.insert(step);
    }

    /// For a call that was asked about in this way and no longer waits.
    pub(super) fn forget(&mut self, step: i64) {
        self.shown.remove(&step);
        self.of_turn.remove(&step);
    }

    /// To be called when an answer is complete, before which every earlier call has been decided, or was stopped. A call
    /// that still waits then is asked about anew.
    pub(super) fn forget_turn(&mut self) {
        self.of_turn.clear();
    }

    /// Once everything has been looked at, a question that is not among those that wait was settled during an answer.
    fn forget_settled(&mut self) {
        let waiting: BTreeSet<i64> =
            self.own_question.iter().chain(&self.of_workers).map(|question| question.step).collect();
        self.shown.extend(self.of_turn.extract_if(.., |step| waiting.contains(step)));
        if !self.runs_due && self.workers_due.is_none() {
            self.shown.retain(|step| waiting.contains(step));
        }
    }

    /// The question on the screen no longer counts, and comes again if its call still waits.
    pub(super) fn ask_again(&mut self) {
        self.asked = None;
    }

    /// To be called when something was shown below the question. It is repeated if its call still waits.
    pub(super) fn cover(&mut self) {
        if self.asked.is_some() {
            self.covered = true;
            self.look_at_all();
            // At once, so that no question is repeated that was answered meanwhile.
            self.workers_due = self.workers_due.map(|_| Instant::now());
        }
    }

    pub(super) fn decided(&mut self, step: i64) {
        self.asked = None;
        self.forget(step);
        self.own_question = self.own_question.take().filter(|question| question.step != step);
        self.of_workers.retain(|question| question.step != step);
        self.look_at_all();
    }

    /// To be called before something else has the thread. The next look begins anew.
    pub(super) fn rest(&mut self) {
        self.events = None;
        self.over = false;
        self.connect_at = Instant::now();
        self.asked = None;
        self.own_question = None;
        self.of_workers.clear();
    }

    /// As [`News::Ended`], for a run that has ended while the chat waits for the answer to a message.
    pub(super) async fn ended(&mut self, server: &Server) -> Option<Run> {
        // What cannot be had now is asked for again at the prompt.
        self.look_at_runs(server).await.ok().flatten()
    }

    fn lose(&mut self) {
        let now = Instant::now();
        let opened = self.events.take().map_or(Duration::ZERO, |events| events.opened.elapsed());
        self.patience.lasted(opened, now);
        self.connect_at = now + self.patience.pause();
    }
}

/// Whether there is anything in it to tell.
pub(super) fn says_something(run: &Run) -> bool {
    let has_sent = run.files.iter().any(|file| file.step.is_some());
    match run.status {
        RunStatus::Done => has_sent || run.reply.as_ref().is_some_and(|reply| !reply.text.trim().is_empty()),
        RunStatus::Failed => true,
        RunStatus::Cancelled => has_sent,
        _ => false,
    }
}

pub(super) fn show(screen: &mut Screen, run: &Run) -> Result<(), Error> {
    if !says_something(run) {
        return Ok(());
    }
    if run.status == RunStatus::Failed {
        screen.notice("Kuang could not tell you what came of its work in the background.");
        screen.error(run.error.as_deref().unwrap_or("The run failed; its page on the web says more."));
    } else if run.status == RunStatus::Cancelled {
        screen.notice("An answer was stopped after it had sent this:");
    } else if let Some(reply) = &run.reply {
        screen.print_whole(&reply.text)?;
        if let Some(doubt) = reply.doubt() {
            screen.notice(&doubt);
        }
    }
    file::tell(screen, &run.files);
    Ok(())
}
