//! What is shown and what is typed. Everything the server says passes through `clean` or `visible` on its way out.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::{Captures, Regex};
use rustix::event::{self, PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use rustix::termios::{self, LocalModes, OptionalActions, QueueSelector, Termios};
use serde_json::Value;
use time::OffsetDateTime;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc::{self, UnboundedReceiver};

use super::{Error, INTERRUPTED};
use crate::engine::prompt::{shown, zoned};
use crate::tools::path::{UNSEEN, escaped};

/// How often the terminal is looked at while a line is waited for.
const LOOK: Duration = Duration::from_millis(50);

/// What a terminal acts on instead of showing it, and what hides text or changes its order. The three that are left out
/// shape Persian words and emoji.
#[expect(clippy::expect_used, reason = "the pattern is a constant and used by a test")]
static UNSAFE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"[\p{{Cc}}\p{{Zl}}\p{{Zp}}{UNSEEN}&&[^\n\t\x{{200C}}\x{{200D}}\x{{FE0F}}]]"))
        .expect("a valid pattern")
});

/// Looks at one character at a time, so it makes no difference where a text is split.
pub fn clean(text: &str) -> Cow<'_, str> {
    UNSAFE.replace_all(text, "")
}

pub(super) fn one_line(text: &str) -> String {
    clean(&text.split_whitespace().collect::<Vec<_>>().join(" ")).into_owned()
}

/// A time in the time zone of the server.
pub(super) fn local(time: OffsetDateTime, timezone: &str) -> String {
    let (_, name) = zoned(time, timezone);
    format!("{} {name}", shown(time, timezone, "%Y-%m-%d %H:%M"))
}

/// Rows below each other, for stdout. The last column wraps below itself.
pub(super) fn aligned<const COLUMNS: usize>(rows: &[[String; COLUMNS]]) -> String {
    table(rows, columns(&io::stdout()))
}

fn table<const COLUMNS: usize>(rows: &[[String; COLUMNS]], columns: Option<usize>) -> String {
    let width = |column: usize| rows.iter().map(|row| row[column].chars().count()).max().unwrap_or_default();
    let mut widths: [usize; COLUMNS] = std::array::from_fn(width);
    if let Some(last) = widths.last_mut() {
        *last = 0;
    }
    let before_last = widths.iter().sum::<usize>() + 2 * COLUMNS.saturating_sub(1);
    let line = |row: &[String; COLUMNS]| {
        let cells: Vec<String> = row.iter().zip(widths).map(|(cell, width)| format!("{cell:<width$}")).collect();
        format!("{}\n", hanging(&cells.join("  "), before_last, columns))
    };
    rows.iter().map(line).collect()
}

/// One line with text of the model in it. Where it wraps it goes on further in, so that no row looks like a line of
/// Kuang. The terminal would begin what it wraps itself at the left edge.
fn hanging(line: &str, indent: usize, columns: Option<usize>) -> String {
    let indent = columns.map_or(indent, |columns| indent.min(columns / 2));
    wrapped(line, 0, indent, columns).join(&format!("\n{:indent$}", ""))
}

/// A text that the owner has to judge, for stdout, with nothing hidden.
pub(super) fn quoted(text: &str) -> String {
    barred(&escaped(text), columns(&io::stdout()))
}

/// With a mark before each row, so that none can be taken for a line of Kuang. The terminal would put none before what
/// it wraps itself.
fn barred(text: &str, columns: Option<usize>) -> String {
    const MARK: &str = "| ";
    let rows = text.lines().flat_map(|line| wrapped(line, MARK.len(), MARK.len(), columns));
    rows.map(|row| format!("{MARK}{row}\n")).collect()
}

/// In a narrower terminal, wrapping would leave nothing that can be read.
const NARROWEST: usize = 10;

/// The rows of a line of which the first begins `first` columns from the left and the others `later`. No mark is parted
/// from the letter that it stands on.
fn wrapped(line: &str, first: usize, later: usize, columns: Option<usize>) -> Vec<String> {
    #[expect(clippy::expect_used, reason = "the pattern is a constant and used by a test")]
    static LETTER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s).[\p{M}\x{200C}\x{200D}\x{FE0F}]*").expect("a valid pattern"));
    // A mark is counted too, because some terminals give it a column.
    let after = |at: usize, c: char| match c {
        '\t' => (at / 8 + 1) * 8,
        // From here on there are characters that take two columns.
        '\u{1100}'.. => at + 2,
        _ => at + 1,
    };
    let columns = columns.filter(|columns| *columns >= NARROWEST);
    let (mut rows, mut row, mut at) = (Vec::new(), String::new(), first);
    for letter in LETTER.find_iter(line).map(|found| found.as_str()) {
        if !row.is_empty() && columns.is_some_and(|columns| letter.chars().fold(at, after) > columns) {
            rows.push(std::mem::take(&mut row));
            at = later;
        }
        row.push_str(letter);
        at = letter.chars().fold(at, after);
    }
    rows.push(row);
    rows
}

/// Of what wraps in a sentence.
const INDENT: usize = 2;

/// How wide the terminal is. Nothing when the output goes elsewhere.
fn columns(output: &(impl IsTerminal + AsFd)) -> Option<usize> {
    let told =
        || termios::tcgetwinsize(output).ok().map(|size| usize::from(size.ws_col)).filter(|columns| *columns > 0);
    output.is_terminal().then(|| told().unwrap_or(80))
}

/// The line of a call as it is typed at a prompt: `execute_shell: ls -la` without the colon.
fn call(line: &str) -> String {
    one_line(&line.replacen(": ", " ", 1))
}

/// The whole input of a call and why it is asked about, with nothing hidden, for whoever has to allow it.
fn visible(input: &Value, why: Option<&str>, columns: Option<usize>) -> String {
    let why = why.map(|why| format!("{}\n", one_line(&escaped(why)))).unwrap_or_default();
    format!("{}{why}", barred(&escaped(&format!("{input:#}")), columns))
}

/// Still JSON, because the characters in question only occur inside its strings.
pub(super) fn safe_json(value: &Value) -> String {
    let text = format!("{value:#}");
    let escaped = |found: &Captures<'_>| {
        found[0].encode_utf16().fold(String::new(), |mut text, unit| {
            let _ = write!(text, "\\u{unit:04x}");
            text
        })
    };
    UNSAFE.replace_all(&text, escaped).into_owned()
}

/// A sentence on stderr. Nobody is left to tell when that fails.
pub(super) fn say(sentence: &str) {
    let _ = writeln!(io::stderr(), "{}", clean(sentence));
}

pub(super) fn prompt(text: &str) {
    let _ = io::stderr().write_all(text.as_bytes());
}

/// Where the last output left the cursor.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Cursor {
    LineStart,
    InAnswer,
    InNotice,
}

#[derive(Clone, Copy)]
enum Style {
    Dim,
    Good,
    Bad,
}

/// Answers go to stdout and everything else to stderr, which are usually the same terminal.
pub(super) struct Screen {
    /// Whether an answer is shown while it is written. A pipe gets it whole and once.
    pub(super) live: bool,
    /// Whether somebody can see a question and answer it.
    pub(super) asks: bool,
    /// Whether somebody can see what is said beside the answer.
    seen: bool,
    colour: bool,
    cursor: Cursor,
}

impl Screen {
    pub(super) fn new() -> Self {
        let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
        let shown = io::stderr().is_terminal();
        Self {
            live: io::stdout().is_terminal(),
            asks: shown && io::stdin().is_terminal(),
            seen: shown,
            colour: shown && !set("NO_COLOR") && std::env::var_os("TERM").is_some_and(|term| term != "dumb"),
            cursor: Cursor::LineStart,
        }
    }

    pub(super) fn print(&mut self, text: &str) -> Result<(), Error> {
        let text = clean(text);
        if text.is_empty() {
            return Ok(());
        }
        if self.cursor == Cursor::InNotice {
            self.end_line();
        }
        let mut out = io::stdout().lock();
        out.write_all(text.as_bytes()).and_then(|()| out.flush()).map_err(|error| match error.kind() {
            io::ErrorKind::BrokenPipe => Error::Closed,
            _ => Error::Failed(format!("The output cannot be written: {error}.")),
        })?;
        self.cursor = if text.ends_with('\n') { Cursor::LineStart } else { Cursor::InAnswer };
        Ok(())
    }

    /// A text that ends its line, in one go, so that an error in any of it is noticed.
    pub(super) fn print_whole(&mut self, text: &str) -> Result<(), Error> {
        self.print(&format!("{text}{}", if text.is_empty() || text.ends_with('\n') { "" } else { "\n" }))
    }

    pub(super) fn end_line(&mut self) {
        let _ = match self.cursor {
            Cursor::LineStart => Ok(()),
            // Closed output is noticed by the next text.
            Cursor::InAnswer => io::stdout().write_all(b"\n").and_then(|()| io::stdout().flush()),
            Cursor::InNotice => io::stderr().write_all(b"\n"),
        };
        self.cursor = Cursor::LineStart;
    }

    pub(super) fn notice(&mut self, text: &str) {
        self.end_line();
        self.tell(&format!("{}\n", self.styled(Style::Dim, &format!("· {}", one_line(text)))));
    }

    /// What goes on now, for somebody who waits. A file would keep it when it is long over.
    pub(super) fn under_way(&mut self, text: &str) {
        if !self.seen {
            return;
        }
        self.end_line();
        self.tell(&self.styled(Style::Dim, &format!("· {text}")));
        self.cursor = Cursor::InNotice;
    }

    pub(super) fn error(&mut self, sentence: &str) {
        self.end_line();
        say(sentence);
    }

    /// What the model says between its calls, when only the answer belongs to stdout.
    pub(super) fn remark(&mut self, text: &str) {
        self.end_line();
        say(text.trim_end());
    }

    pub(super) fn call(&mut self, line: &str) {
        self.end_line();
        self.tell(&self.styled(Style::Dim, &format!("· {}", call(line))));
        self.cursor = Cursor::InNotice;
    }

    /// `begun` says that the line is on the screen already, though something may stand behind it.
    pub(super) fn call_ended(&mut self, line: &str, ok: bool, begun: bool) {
        if !(begun && self.cursor == Cursor::InNotice) {
            self.call(line);
        }
        let mark = if ok { self.styled(Style::Good, "✓") } else { self.styled(Style::Bad, "✗") };
        self.tell(&format!(" {mark}\n"));
        self.cursor = Cursor::LineStart;
    }

    pub(super) fn ask(&mut self, line: &str, input: &Value, why: Option<&str>) {
        self.end_line();
        // Typed before the question was there, so not an answer to it.
        let _ = termios::tcflush(io::stdin(), QueueSelector::IFlush);
        let columns = columns(&io::stderr());
        let question = hanging(&format!("Allow {}? [y/N] ", call(line)), INDENT, columns);
        self.tell(&format!("{}{question}", visible(input, why, columns)));
        self.cursor = Cursor::InNotice;
    }

    /// As [`Screen::ask`], where what is typed already can be a message and is kept. Without `input`, which
    /// comes with the reason for the question, it was asked before.
    pub(super) fn ask_for_number(
        &mut self,
        who: &str,
        step: i64,
        line: &str,
        input: Option<(&Value, Option<&str>)>,
        takes_messages: bool,
    ) {
        self.end_line();
        let columns = columns(&io::stderr());
        let input = input.map(|(input, why)| visible(input, why, columns)).unwrap_or_default();
        let wants = hanging(&format!("{who} wants to run: {}", call(line)), INDENT, columns);
        let others = if takes_messages { "; any other line is a message" } else { "" };
        let how = format!("Answer y {step} or n {step}{others}.");
        self.tell(&format!("{input}{wants}\n{how}\n"));
    }

    /// To be called after a typed line, whose Enter has moved the cursor.
    pub(super) fn typed(&mut self) {
        self.cursor = Cursor::LineStart;
    }

    fn tell(&self, text: &str) {
        let _ = io::stderr().write_all(text.as_bytes());
    }

    fn styled(&self, style: Style, text: &str) -> String {
        if !self.colour {
            return text.to_owned();
        }
        let code = match style {
            Style::Dim => 2,
            Style::Good => 32,
            Style::Bad => 31,
        };
        format!("\x1b[{code}m{text}\x1b[0m")
    }
}

/// Whether a line allows a call or declines it, if it says one of the two and nothing else.
pub(super) fn yes_or_no(line: &str) -> Option<bool> {
    match line.trim() {
        "y" | "Y" | "yes" | "Yes" | "YES" => Some(true),
        "n" | "N" | "no" | "No" | "NO" => Some(false),
        _ => None,
    }
}

/// As [`yes_or_no`], for the call with the number that has to follow, as in `y 345`.
pub(super) fn numbered_answer(line: &str) -> Option<(i64, bool)> {
    let (answer, number) = line.trim().split_once(char::is_whitespace)?;
    Some((number.trim().parse().ok()?, yes_or_no(answer)?))
}

/// Why an answer in the right form is taken neither as one nor as a message.
pub(super) fn no_such_question(number: i64, open: &BTreeSet<i64>) -> String {
    let open: Vec<String> = open.iter().map(i64::to_string).collect();
    format!("No open question has the number {number}; answer y or n with {}.", open.join(" or "))
}

/// The next line typed at the terminal, or nothing at the end of the input. Takes nothing when it is dropped.
pub(super) async fn typed_line() -> Option<String> {
    while !typed() {
        tokio::time::sleep(LOOK).await;
    }
    // The terminal hands out whole lines, of at most this length.
    let mut line = [0; 4096];
    let length = rustix::io::read(io::stdin(), &mut line).ok().filter(|length| *length > 0)?;
    Some(String::from_utf8_lossy(&line[..length]).trim_end_matches('\n').to_owned())
}

/// Whether a read would give something at once, which can also be the end of the input.
fn typed() -> bool {
    let stdin = io::stdin();
    let now = Timespec { tv_sec: 0, tv_nsec: 0 };
    let ready = event::poll(&mut [PollFd::new(&stdin, PollFlags::IN)], Some(&now));
    // A failure shows itself in the read.
    !matches!(ready, Ok(0) | Err(Errno::INTR))
}

struct Echo(Termios);

impl Echo {
    fn off() -> Result<Self, Error> {
        let trouble = |_| Error::Failed("The terminal cannot hide the token; pipe it in instead.".into());
        let before = termios::tcgetattr(io::stdin()).map_err(trouble)?;
        let mut hidden = before.clone();
        hidden.local_modes.remove(LocalModes::ECHO);
        termios::tcsetattr(io::stdin(), OptionalActions::Flush, &hidden).map_err(trouble)?;
        Ok(Self(before))
    }
}

impl Drop for Echo {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(io::stdin(), OptionalActions::Now, &self.0);
        // The one that ended the line, or Ctrl-C, was not shown either.
        prompt("\n");
    }
}

pub(super) async fn hidden_line(prompt: &str) -> Result<String, Error> {
    let _echo = Echo::off()?;
    self::prompt(prompt);
    Ok(typed_line().await.unwrap_or_default())
}

/// All of the standard input as text, or nothing if it has more bytes than `most`.
pub(super) async fn piped(most: u64) -> Result<Option<String>, Error> {
    let read = tokio::task::spawn_blocking(move || {
        let mut bytes = Vec::new();
        io::stdin().take(most + 1).read_to_end(&mut bytes).map(|_| bytes)
    });
    let failed = |error: &dyn std::fmt::Display| Error::Failed(format!("The input cannot be read: {error}."));
    let bytes = read.await.map_err(|e| failed(&e))?.map_err(|e| failed(&e))?;
    Ok((bytes.len() as u64 <= most).then(|| String::from_utf8_lossy(&bytes).into_owned()))
}

/// Every Ctrl-C from the start of the client on. After the second one the process ends, whatever it is doing: a write
/// that nobody takes blocks everything else in the main thread.
pub(super) struct Interrupts {
    received: UnboundedReceiver<()>,
    /// One has come since the last `rearm`.
    first: Arc<AtomicBool>,
}

/// For the main thread to end on its own after a second Ctrl-C, which leaves the terminal as it was.
const LAST_CHANCE: Duration = Duration::from_millis(100);

impl Interrupts {
    pub(super) fn new() -> Result<Self, Error> {
        let trouble = |error| Error::Failed(format!("Kuang cannot listen for Ctrl-C: {error}."));
        let mut signals = signal(SignalKind::interrupt()).map_err(trouble)?;
        let (sender, received) = mpsc::unbounded_channel();
        let first = Arc::new(AtomicBool::new(false));
        let seen = first.clone();
        tokio::spawn(async move {
            while signals.recv().await.is_some() {
                let _ = sender.send(());
                if seen.swap(true, Ordering::SeqCst) {
                    tokio::time::sleep(LAST_CHANCE).await;
                    std::process::exit(i32::from(INTERRUPTED));
                }
            }
        });
        Ok(Self { received, first })
    }

    pub(super) async fn next(&mut self) {
        self.received.recv().await;
    }

    /// Makes the next Ctrl-C a first one again.
    pub(super) fn rearm(&self) {
        self.first.store(false, Ordering::SeqCst);
    }

    /// Does the work unless Ctrl-C comes first.
    pub(super) async fn guard<T>(&mut self, work: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
        tokio::select! {
            biased;
            () = self.next() => Err(Error::Interrupted),
            done = work => done,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use super::*;

    const HOSTILE: &str =
        "ls\u{202e}\u{200b}\u{9b}2J\x1b[2J\nrm \\u{200b}\u{a0}a\u{2003}b\u{3000}c\u{2800}\u{200d}\u{fe0f} d";

    #[test]
    fn the_input_of_a_call_shows_every_character() {
        let shown = visible(&json!({"command": HOSTILE}), None, None);
        let expected = "| {\n|   \"command\": \"ls\\u{202e}\\u{200b}\\u{9b}2J\\u001b[2J\\nrm \\\\u{200b}\\u{a0}a\\u{2003}b\\u{3000}c\\u{2800}\\u{200d}\\u{fe0f} d\"\n| }\n";
        assert_eq!(shown, expected);
    }

    #[test]
    fn every_row_of_a_text_is_marked_also_where_it_wraps() {
        for (text, columns, rows) in [
            ("abcdefghijkl\n\nmn", Some(10), "| abcdefgh\n| ijkl\n| \n| mn\n"),
            ("abcdefghijkl\nmn", None, "| abcdefghijkl\n| mn\n"),
            ("a       Kuang", Some(10), "| a       \n| Kuang\n"),
            // Two columns each, and up to the next stop.
            ("漢字漢字漢", Some(10), "| 漢字漢字\n| 漢\n"),
            ("a\tbcd", Some(10), "| a\tbc\n| d\n"),
            // Where each mark could take a column of its own, but none is parted from its letter.
            ("abcdefge\u{301}\u{302}h", Some(10), "| abcdefg\n| e\u{301}\u{302}h\n"),
            (
                "e\u{301}\u{301}\u{301}\u{301}\u{301}\u{301}\u{301}\u{301}\u{301}h",
                Some(10),
                "| e\u{301}\u{301}\u{301}\u{301}\u{301}\u{301}\u{301}\u{301}\u{301}\n| h\n",
            ),
            // Too narrow for more than a few letters in each row.
            ("abcdefghijkl\nmn", Some(9), "| abcdefghijkl\n| mn\n"),
        ] {
            assert_eq!(barred(text, columns), rows, "{text:?} in {columns:?}");
        }
    }

    #[test]
    fn a_line_that_wraps_goes_on_further_in() {
        assert_eq!(hanging("Allow rm abcdef? ", 2, Some(10)), "Allow rm a\n  bcdef? ");
        assert_eq!(hanging("Allow rm abcdef? ", 2, None), "Allow rm abcdef? ");
        assert_eq!(hanging("Allow rm abcdef? ", 2, Some(9)), "Allow rm abcdef? ");
        // There has to be room for the text.
        assert_eq!(hanging("0123456789abcdef", 40, Some(10)), "0123456789\n     abcde\n     f");
    }

    #[test]
    fn the_last_column_of_a_table_wraps_below_itself() {
        let rows = [["NO", "TEXT"], ["7", "Kuang says yes"]].map(|row| row.map(str::to_owned));
        assert_eq!(table(&rows, Some(12)), "NO  TEXT\n7   Kuang sa\n    ys yes\n");
        assert_eq!(table(&rows, None), "NO  TEXT\n7   Kuang says yes\n");
    }

    #[test]
    fn json_for_scripts_is_safe_to_look_at_and_says_the_same() {
        let value = json!({"model": format!("{HOSTILE}\u{e0041}")});
        let text = safe_json(&value);
        assert_eq!(clean(&text), text);
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), value);
    }

    #[test]
    fn only_a_line_that_says_nothing_else_is_a_decision() {
        let lines = ["y", " Yes ", "n", "NO", "", "yes please", "no, wait", "y n", "ja"];
        let decisions = lines.map(yes_or_no);
        let (allow, decline) = (Some(true), Some(false));
        assert_eq!(decisions, [allow, allow, decline, decline, None, None, None, None, None]);
    }

    #[test]
    fn a_split_escape_sequence_is_still_removed() {
        let text = "a\x1b]0;title\x07b\u{1b}\u{5b}31mc";
        let split: String = text.chars().map(|c| clean(&c.to_string()).into_owned()).collect();
        assert_eq!(split, clean(text));
        assert!(!split.contains('\x1b'));
    }
}
