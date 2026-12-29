//! `kuang chat`: one message, or a conversation.

use std::collections::VecDeque;
use std::io::IsTerminal;
use std::time::Duration;

use super::config::Login;
use super::follow::Follower;
use super::http::{Sent, Server, Thread, WAITS};
use super::terminal::{self, Interrupts, Screen, typed_line};
use super::watch::{self, News, Watch};
use super::{Error, Outcome};

/// Four bytes for each of the 200,000 characters that the server takes at most.
const INPUT_BYTES: u64 = 800_000;
/// A message that is on its way when Ctrl-C comes still gets its run, which can then be stopped.
const ARRIVAL: Duration = Duration::from_secs(5);
/// The server gives a command it stops ten seconds to end.
const STOPPING: Duration = Duration::from_secs(15);
/// How long the standard input may take before its reader says what it waits for.
const QUIET: Duration = Duration::from_secs(3);
const PROMPT: &str = "> ";
const RETRY: Duration = Duration::from_millis(500);
/// A terminal keeps no more than this of a line and drops the rest without a word.
const LINE_BYTES: usize = 4095;

pub(super) async fn chat(
    name: Option<String>,
    message: Option<String>,
    interrupts: &mut Interrupts,
) -> Result<Outcome, Error> {
    let server = Server::new(&Login::load()?)?;
    let piped = !std::io::stdin().is_terminal();
    let input = if piped { interrupts.guard(input()).await? } else { String::new() };
    let talk = message.is_none() && !piped;
    let (text, attachment) = match message {
        Some(message) => (message, Some(input).filter(|input| !input.trim().is_empty())),
        None => (input, None),
    };
    if !talk && text.trim().is_empty() && attachment.is_none() {
        return Err(Error::Usage("Write a message first, as in `kuang chat \"what is due today?\"`.".into()));
    }
    let thread = interrupts.guard(open(&server, name.as_deref())).await?;
    let screen = Screen::new();
    // What a script starts ends with its answer and says nothing of what goes on after it.
    let watch = if talk && screen.live && screen.asks {
        interrupts.guard(Watch::start(&server, thread.id)).await?
    } else {
        None
    };
    let mut chat = Chat { server, screen, thread: thread.id, interrupts, watch, later: talk.then(VecDeque::new) };
    if talk {
        chat.screen.notice(&format!("况 Thread {}. /commands lists the commands, and Ctrl-D leaves.", thread.name));
        return chat.talk().await;
    }
    chat.turn(&text, attachment.as_deref()).await
}

/// The standard input, which is not a terminal.
async fn input() -> Result<String, Error> {
    let input = terminal::piped(INPUT_BYTES);
    tokio::pin!(input);
    let read = match tokio::time::timeout(QUIET, &mut input).await {
        Ok(read) => read?,
        Err(_) => {
            // A script or a service can hand down an input that never ends.
            terminal::say("Still reading the message from standard input; add </dev/null if none is meant.");
            input.await?
        }
    };
    read.ok_or_else(|| Error::Failed("The input is too long; send at most 200000 characters.".into()))
}

async fn open(server: &Server, name: Option<&str>) -> Result<Thread, Error> {
    if name.is_none()
        && let Some(thread) = server.latest_thread().await?
    {
        return Ok(thread);
    }
    server.open_thread(name).await
}

struct Chat<'a> {
    server: Server,
    screen: Screen,
    thread: i64,
    interrupts: &'a mut Interrupts,
    watch: Option<Watch>,
    /// Lines that were typed during an answer and are messages. Nothing where only one message is sent.
    later: Option<VecDeque<String>>,
}

impl Chat<'_> {
    async fn talk(&mut self) -> Result<Outcome, Error> {
        while let Some(line) = self.typed().await? {
            if line.trim().is_empty() || self.decided(&line).await? {
                continue;
            }
            if let Some(watch) = &mut self.watch {
                watch.rest();
            }
            if line.len() >= LINE_BYTES {
                self.screen.error("This line is too long for a terminal; save the text in a file and pipe it in.");
                continue;
            }
            match self.turn(&line, None).await {
                Ok(_) => {}
                Err(error @ (Error::Interrupted | Error::Closed)) => return Err(error),
                Err(error) => self.screen.error(&error.to_string()),
            }
        }
        Ok(Outcome::Done)
    }

    /// Nothing when the user wants to leave.
    async fn typed(&mut self) -> Result<Option<String>, Error> {
        self.interrupts.rearm();
        terminal::prompt(PROMPT);
        if let Some(line) = self.later.as_mut().and_then(VecDeque::pop_front) {
            terminal::prompt(&format!("{}\n", terminal::clean(&line)));
            return Ok(Some(line));
        }
        let line = loop {
            let Self { server, interrupts, watch, .. } = self;
            let news = async {
                match watch {
                    Some(watch) => watch.next(server).await,
                    None => std::future::pending().await,
                }
            };
            let news = tokio::select! {
                biased;
                () = interrupts.next() => break None,
                line = typed_line() => break line,
                news = news => news,
            };
            self.tell(news)?;
        };
        if line.is_none() {
            terminal::prompt("\n");
        }
        Ok(line)
    }

    /// Shows it below the prompt, and then the prompt again. What is typed already stays with the terminal, which gives
    /// it together with the rest of its line.
    fn tell(&mut self, news: News) -> Result<(), Error> {
        let Self { screen, watch: Some(watch), .. } = self else { return Ok(()) };
        match news {
            News::Ended(run) => {
                if !watch::says_something(&run) {
                    return Ok(());
                }
                terminal::prompt("\n");
                watch::show(screen, &run)?;
                watch.cover();
            }
            News::Question { question, is_new } => {
                terminal::prompt("\n");
                let input = is_new.then_some((&question.input, question.why.as_deref()));
                screen.ask_for_number(&question.who(), question.step, &question.line, input, true);
            }
            News::Settled(question) => {
                terminal::prompt("\n");
                screen.notice(&format!("{} no longer waits for your decision.", question.who()));
            }
        }
        terminal::prompt(PROMPT);
        Ok(())
    }

    /// False when the line is a message: it has not the form of an answer, or nothing was asked.
    async fn decided(&mut self, line: &str) -> Result<bool, Error> {
        let Self { server, screen, interrupts, watch: Some(watch), .. } = self else { return Ok(false) };
        let Some((step, allow)) = terminal::numbered_answer(line) else { return Ok(false) };
        let open = watch.open_questions();
        if open.is_empty() {
            return Ok(false);
        }
        if !open.contains(&step) {
            screen.notice(&terminal::no_such_question(step, &open));
            return Ok(true);
        }
        match interrupts.guard(server.decide(step, allow)).await {
            Ok(()) => {
                screen.notice(if allow { "Allowed." } else { "Declined." });
                watch.decided(step);
            }
            // Decided elsewhere in the meantime.
            Err(Error::Refused { status: 409, sentence }) => {
                screen.notice(&sentence);
                watch.decided(step);
            }
            Err(Error::Interrupted) => return Err(Error::Interrupted),
            Err(error) => {
                screen.error(&error.to_string());
                watch.ask_again();
            }
        }
        Ok(true)
    }

    /// The first Ctrl-C stops the run; after a second one, this gives `Interrupted` at once.
    async fn turn(&mut self, text: &str, attachment: Option<&str>) -> Result<Outcome, Error> {
        let Self { server, screen, thread, interrupts, watch, later } = self;
        let events = tokio::select! {
            biased;
            () = interrupts.next() => return Ok(Outcome::Cancelled),
            events = server.events(*thread, WAITS) => events?,
        };
        let sending = server.send(*thread, text, attachment);
        tokio::pin!(sending);
        let mut stopping = false;
        let sent = tokio::select! {
            biased;
            () = interrupts.next() => {
                stopping = true;
                screen.notice("Stopping.");
                interrupts.guard(async { tokio::time::timeout(ARRIVAL, sending).await.unwrap_or_else(|_| Err(late())) })
                    .await?
            },
            sent = &mut sending => sent?,
        };
        let run = match sent {
            Sent::Run { run } => run,
            Sent::Reply { reply } => {
                screen.print_whole(&reply)?;
                return Ok(Outcome::Done);
            }
        };
        let mut follower = Follower::new(server, screen, *thread, run, watch.as_mut(), later.as_mut());
        if !stopping {
            tokio::select! {
                biased;
                () = interrupts.next() => {},
                outcome = follower.follow(events) => return outcome,
            }
            follower.stop();
        }
        let stopped =
            async { tokio::time::timeout(STOPPING, stop(server, run)).await.unwrap_or_else(|_| Err(going_on())) };
        let ended = interrupts.guard(stopped).await?;
        // The run can have been done just before, and is then shown as that.
        let outcome = follower.end(&ended);
        if let Some(watch) = watch {
            watch.forget_turn();
        }
        outcome
    }
}

async fn stop(server: &Server, run: i64) -> Result<super::http::Run, Error> {
    loop {
        let ended = match server.cancel(run).await {
            Ok(()) => server.run(run).await,
            Err(error) => Err(error),
        };
        match ended {
            Err(error) if error.may_pass() => tokio::time::sleep(RETRY).await,
            ended => return ended,
        }
    }
}

fn late() -> Error {
    Error::Failed("The server is still working on this and may finish it; look at the thread later.".into())
}

fn going_on() -> Error {
    Error::Failed(
        "The answer could not be stopped, so the run continues on the server; look at the thread later.".into(),
    )
}
