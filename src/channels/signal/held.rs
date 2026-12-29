//! Messages that wait until Signal's directory has been asked again who their sender is.
//!
//! They are on the disk before the next line is read, because `signal-cli` has forgotten them.

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::time::Instant;

const FILE: &str = "waiting.jsonl";
/// How often the directory is asked for one message, after 0 s, 1 s, 2 s and 4 s.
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
    unknown: HashMap<String, Instant>,
    /// When the directory was asked for messages that waited.
    asked: VecDeque<Instant>,
}

pub(super) struct Message {
    pub line: Vec<u8>,
    pub chat: String,
    /// Otherwise it waits only for one before it in its chat.
    pub is_in_doubt: bool,
    asks: u32,
    next_ask: Instant,
    /// The question that is under way is for this one too.
    is_asked_for: bool,
}

impl Message {
    pub fn new(line: Vec<u8>, chat: String, is_in_doubt: bool) -> Self {
        Self { line, chat, is_in_doubt, asks: 0, next_ask: Instant::now(), is_asked_for: false }
    }

    pub fn is_due(&self) -> bool {
        self.asks >= MOST_ASKS
    }

    fn needs_ask(&self) -> bool {
        self.is_in_doubt && !self.is_due()
    }
}

impl Held {
    pub fn new(folder: &Path) -> Self {
        let file = folder.join(FILE);
        Self { file, messages: Vec::new(), unknown: HashMap::new(), asked: VecDeque::new() }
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
    }

    pub fn take(&mut self) -> Vec<Message> {
        std::mem::take(&mut self.messages)
    }

    pub fn put(&mut self, messages: Vec<Message>) {
        self.messages = messages;
    }

    pub fn content(&self) -> Vec<u8> {
        self.messages.iter().flat_map(|message| message.line.iter().chain(b"\n")).copied().collect()
    }

    /// The directory is asked now, for those whose time has come. An answer to an earlier question says nothing about
    /// a message that has come since.
    pub fn begin_ask(&mut self) {
        let now = Instant::now();
        for message in &mut self.messages {
            message.is_asked_for = message.needs_ask() && message.next_ask <= now;
        }
    }

    /// The question that was begun was answered or refused.
    pub fn count_ask(&mut self) {
        let now = Instant::now();
        let mut is_counted = false;
        for message in self.messages.iter_mut().filter(|message| message.is_asked_for) {
            message.is_asked_for = false;
            message.next_ask = now + Duration::from_secs(1) * 2_u32.pow(message.asks);
            message.asks += 1;
            is_counted = true;
        }
        if is_counted {
            self.asked.push_back(now);
        }
    }

    /// When the directory is to be asked. Nothing if no message needs it.
    pub fn next_ask(&self) -> Option<Instant> {
        self.messages.iter().filter(|message| message.needs_ask()).map(|message| message.next_ask).min()
    }

    pub fn may_ask(&mut self) -> bool {
        while self.asked.front().is_some_and(|at| at.elapsed() >= WHILE) {
            self.asked.pop_front();
        }
        self.asked.len() < MOST_ASKS_IN_A_WHILE
    }

    /// False if it was unknown before.
    pub fn give_up(&mut self, aci: &str) -> bool {
        self.unknown.insert(aci.to_owned(), Instant::now()).is_none()
    }

    pub fn is_unknown(&self, aci: &str) -> bool {
        self.unknown.get(aci).is_some_and(|at| at.elapsed() < WHILE)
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

    fn message() -> Message {
        Message::new(b"{}".to_vec(), "user:a".into(), true)
    }

    #[test]
    fn many_strangers_do_not_make_kuang_ask_without_end() {
        let mut held = Held::new(Path::new("signal"));
        for asked in 0..MOST_ASKS_IN_A_WHILE {
            assert!(held.may_ask(), "{asked}");
            held.add(message());
            held.begin_ask();
            held.count_ask();
        }
        assert!(!held.may_ask());
        held.put((0..MOST_HELD).map(|_| message()).collect());
        assert!(!held.has_room(b"{}"));
    }

    #[test]
    fn those_that_come_later_do_not_shorten_the_wait_of_one() {
        let mut held = Held::new(Path::new("signal"));
        for _ in 0..10 {
            held.add(message());
            held.begin_ask();
            // While it is under way, so it is not for this one.
            held.add(message());
            held.count_ask();
        }
        let asks: Vec<u32> = held.take().iter().map(|message| message.asks).collect();
        assert_eq!((asks[0], asks.iter().max()), (1, Some(&1)));
        assert_eq!(asks.last(), Some(&0));
    }

    #[test]
    fn what_waits_only_for_its_turn_asks_nothing() {
        let mut held = Held::new(Path::new("signal"));
        held.add(Message::new(b"{}".to_vec(), "group:a".into(), false));
        assert_eq!(held.next_ask(), None);
        assert!(held.has_of("group:a"));
        assert_eq!(whole_lines(b"1\n2\nhal").collect::<Vec<_>>(), [b"1", b"2"]);
    }
}
