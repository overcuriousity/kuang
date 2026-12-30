//! Messages that wait until Signal's directory has been asked again who their sender is.
//!
//! They are on the disk before the next line is read, because `signal-cli` has forgotten them.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::time::Instant;

const FILE: &str = "waiting.jsonl";
/// What is asked for a mention of somebody who may be Kuang, in the place of an ACI. The answer is the same whoever is
/// mentioned.
pub(super) const WHO_IS_KUANG: &str = "";
/// How often the directory is asked for one ACI: 0 s, 1 s, 2 s and 4 s after its first message.
const MOST_ASKS: u32 = 4;
/// Anybody can write to Kuang, and the directory answers only so many questions.
const MOST_ASKS_IN_A_WHILE: usize = 20;
/// Also how long nobody asks again about an ACI that has stayed unknown.
const WHILE: Duration = Duration::from_secs(60 * 60);
const MOST_HELD: usize = 100;
const LONGEST_LINE: usize = 256 << 10;

pub(super) struct Held {
    file: PathBuf,
    messages: Vec<Message>,
    /// By the ACI, or for [`WHO_IS_KUANG`]. As long as messages wait for it, and for a while once it has stayed unknown.
    questions: HashMap<String, Questions>,
    /// When the directory was asked for messages that waited.
    asked: VecDeque<Instant>,
}

pub(super) struct Message {
    pub line: Vec<u8>,
    pub chat: String,
    /// The ACIs that the directory may know more of, or [`WHO_IS_KUANG`]. Without any, it waits only for one before it in its chat.
    pub unclear: Vec<String>,
    came: Instant,
}

struct Questions {
    count: u32,
    last: Instant,
    next: Instant,
}

impl Message {
    pub fn new(line: Vec<u8>, chat: String, unclear: Vec<String>) -> Self {
        Self { line, chat, unclear, came: Instant::now() }
    }

    /// When it has held up others for long enough. Nobody is held up in a chat with one person.
    pub fn end(&self, group_limit: Duration) -> Option<Instant> {
        (!self.unclear.is_empty() && self.chat.starts_with("group:")).then(|| self.came + group_limit)
    }
}

impl Questions {
    fn new() -> Self {
        let now = Instant::now();
        Self { count: 0, last: now, next: now }
    }

    fn count(&mut self, now: Instant) {
        (self.count, self.last) = (self.count + 1, now);
        // From now on, because without the network it can be long ago that this one was due.
        self.next = now + Duration::from_secs(1) * 2_u32.pow(self.count.saturating_sub(2));
    }

    fn are_over(&self) -> bool {
        self.count >= MOST_ASKS
    }
}

impl Held {
    pub fn new(folder: &Path) -> Self {
        let file = folder.join(FILE);
        Self { file, messages: Vec::new(), questions: HashMap::new(), asked: VecDeque::new() }
    }

    pub fn file(&self) -> PathBuf {
        self.file.clone()
    }

    pub fn has_room(&self, line: &[u8]) -> bool {
        self.messages.len() < MOST_HELD && line.len() <= LONGEST_LINE
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    pub fn has_of(&self, chat: &str) -> bool {
        self.messages.iter().any(|message| message.chat == chat)
    }

    pub fn add(&mut self, message: Message) {
        self.messages.push(message);
        self.arrange();
    }

    pub fn take(&mut self) -> Vec<Message> {
        std::mem::take(&mut self.messages)
    }

    pub fn put(&mut self, messages: Vec<Message>) {
        self.messages = messages;
        self.arrange();
    }

    /// One schedule for each ACI, however many messages wait for it.
    fn arrange(&mut self) {
        let unclear: HashSet<&String> = self.messages.iter().flat_map(|message| &message.unclear).collect();
        self.questions.retain(|aci, questions| match questions.are_over() {
            true => questions.last.elapsed() < WHILE,
            false => unclear.contains(aci),
        });
        for aci in unclear {
            self.questions.entry(aci.clone()).or_insert_with(Questions::new);
        }
    }

    /// When the first message in a group has held it up for long enough.
    pub fn next_end(&self, group_limit: Duration) -> Option<Instant> {
        self.messages.iter().filter_map(|message| message.end(group_limit)).min()
    }

    pub fn lines(&self) -> impl Iterator<Item = &[u8]> {
        self.messages.iter().map(|message| message.line.as_slice())
    }

    pub fn content(&self) -> Vec<u8> {
        self.messages.iter().flat_map(|message| message.line.iter().chain(b"\n")).copied().collect()
    }

    /// For whom the directory is asked now. An answer to an earlier question says nothing about somebody who has
    /// written since.
    pub fn due(&self) -> Vec<String> {
        let now = Instant::now();
        let due = self.questions.iter().filter(|(_, questions)| !questions.are_over() && questions.next <= now);
        due.map(|(aci, _)| aci.clone()).collect()
    }

    /// A question for these was answered or refused.
    pub fn count(&mut self, due: &[String]) {
        let now = Instant::now();
        for aci in due {
            if let Some(questions) = self.questions.get_mut(aci) {
                questions.count(now);
            }
        }
        if !due.is_empty() {
            self.asked.push_back(now);
        }
    }

    /// When the directory is to be asked. Nothing if no message needs it.
    pub fn next_ask(&self) -> Option<Instant> {
        self.questions.values().filter(|questions| !questions.are_over()).map(|questions| questions.next).min()
    }

    pub fn may_ask(&mut self) -> bool {
        while self.asked.front().is_some_and(|at| at.elapsed() >= WHILE) {
            self.asked.pop_front();
        }
        self.asked.len() < MOST_ASKS_IN_A_WHILE
    }

    /// The directory was asked often enough.
    pub fn is_unknown(&self, aci: &str) -> bool {
        self.questions.get(aci).is_some_and(|questions| questions.are_over() && questions.last.elapsed() < WHILE)
    }
}

/// The lines that an earlier start has left. A last one without its end was not saved in full.
pub(super) fn whole_lines(content: &[u8]) -> impl Iterator<Item = &[u8]> {
    content.split_inclusive(|byte| *byte == b'\n').filter_map(|line| line.strip_suffix(b"\n"))
}

/// So that a kill or a power cut leaves either the old content or the new one.
pub(super) fn write(file: &Path, content: &[u8]) -> io::Result<()> {
    if content.is_empty() {
        match std::fs::remove_file(file) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            removed => removed?,
        }
    } else {
        let new = file.with_extension("new");
        let mut to = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&new)?;
        to.write_all(content)?;
        to.sync_all()?;
        std::fs::rename(new, file)?;
    }
    file.parent().map_or(Ok(()), |folder| File::open(folder)?.sync_all())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(aci: &str) -> Message {
        Message::new(b"{}".to_vec(), format!("user:{aci}"), vec![aci.to_owned()])
    }

    #[test]
    fn many_strangers_do_not_make_kuang_ask_without_end() {
        let mut held = Held::new(Path::new("signal"));
        for asked in 0..MOST_ASKS_IN_A_WHILE {
            assert!(held.may_ask(), "{asked}");
            held.add(message(&asked.to_string()));
            let due = held.due();
            held.count(&due);
        }
        assert!(!held.may_ask());
        held.put((0..MOST_HELD).map(|_| message("a")).collect());
        assert!(!held.has_room(b"{}"));
    }

    #[test]
    fn an_aci_has_one_schedule_that_others_do_not_change() {
        let mut held = Held::new(Path::new("signal"));
        held.add(message("a"));
        let due = held.due();
        assert_eq!(due, ["a"]);
        // While the question is under way, so it is not for this one.
        held.add(message("b"));
        held.add(message("a"));
        held.count(&due);
        assert_eq!(held.due(), ["b"]);
        held.count(&["b".to_owned()]);
        assert!(held.due().is_empty() && held.next_ask().is_some_and(|at| at > Instant::now()));
        for _ in 1..MOST_ASKS {
            assert!(!held.is_unknown("a"));
            held.count(&due);
        }
        assert!(held.is_unknown("a") && !held.is_unknown("b"));
        // The first is over, and nobody waits for the second any more.
        held.put(Vec::new());
        assert!(held.is_unknown("a") && held.next_ask().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn the_pauses_between_the_questions_stay_when_there_was_no_network() {
        let mut held = Held::new(Path::new("signal"));
        held.add(message("a"));
        let mut pauses = Vec::new();
        for asked in 0..MOST_ASKS {
            // None of the questions gets there for an hour.
            tokio::time::advance(if asked == 1 { WHILE } else { Duration::ZERO }).await;
            let due = held.due();
            assert_eq!(due, ["a"]);
            held.count(&due);
            let Some(next) = held.next_ask() else { break };
            pauses.push(next.saturating_duration_since(Instant::now()).as_secs());
            tokio::time::advance(next.saturating_duration_since(Instant::now())).await;
        }
        assert_eq!(pauses, [1, 1, 2]);
        assert!(held.is_unknown("a"));
    }

    #[test]
    fn what_waits_only_for_its_turn_asks_nothing() {
        let mut held = Held::new(Path::new("signal"));
        held.add(Message::new(b"{}".to_vec(), "group:a".into(), Vec::new()));
        assert_eq!((held.next_ask(), held.next_end(Duration::ZERO)), (None, None));
        assert!(held.has_of("group:a"));
        assert_eq!(whole_lines(b"1\n2\nhal").collect::<Vec<_>>(), [b"1", b"2"]);
    }
}
