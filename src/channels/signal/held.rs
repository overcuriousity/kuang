//! Messages that wait until Signal's directory has been asked again who their sender is.
//!
//! They are on the disk before the next line is read, because `signal-cli` has forgotten them.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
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
    asks: u32,
}

impl Message {
    pub fn is_due(&self) -> bool {
        self.asks >= MOST_ASKS
    }
}

impl Held {
    pub fn new(folder: PathBuf) -> Self {
        let file = folder.join(FILE);
        Self { file, messages: Vec::new(), unknown: HashMap::new(), asked: VecDeque::new() }
    }

    pub fn file(&self) -> PathBuf {
        self.file.clone()
    }

    /// What the last server has left. A last line without its end was not saved in full.
    pub fn restore(&mut self, content: &[u8]) {
        let lines = content.split_inclusive(|byte| *byte == b'\n').filter(|line| line.ends_with(b"\n"));
        self.messages = lines.map(|line| Message { line: line.trim_ascii_end().to_vec(), asks: 0 }).collect();
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    pub fn has_room(&self, line: &[u8]) -> bool {
        self.messages.len() < MOST_HELD && line.len() <= LONGEST_LINE
    }

    pub fn add(&mut self, line: &[u8]) {
        self.messages.push(Message { line: line.to_vec(), asks: 0 });
    }

    pub fn take(&mut self) -> Vec<Message> {
        std::mem::take(&mut self.messages)
    }

    /// Those that go on waiting.
    pub fn put_back(&mut self, messages: Vec<Message>) {
        self.messages = messages;
    }

    pub fn content(&self) -> Vec<u8> {
        self.messages.iter().flat_map(|message| message.line.iter().chain(b"\n")).copied().collect()
    }

    /// The directory was asked while the first `count` waited already.
    pub fn count_ask(&mut self, count: usize) {
        self.messages.iter_mut().take(count).for_each(|message| message.asks += 1);
        if count > 0 {
            self.asked.push_back(Instant::now());
        }
    }

    /// How long until the directory is to be asked. Nothing if no message waits.
    pub fn pause(&self) -> Option<Duration> {
        let asks = self.messages.iter().map(|message| message.asks).min()?;
        Some(asks.checked_sub(1).map_or(Duration::ZERO, |more| Duration::from_secs(1) * 2_u32.pow(more)))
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

/// So that a kill leaves either the old content or the new one.
pub(super) async fn write(file: &PathBuf, content: &[u8]) -> std::io::Result<()> {
    if content.is_empty() {
        return match tokio::fs::remove_file(file).await {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    }
    let new = file.with_extension("new");
    let mut to = tokio::fs::File::create(&new).await?;
    to.write_all(content).await?;
    to.sync_data().await?;
    tokio::fs::rename(new, file).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_strangers_do_not_make_kuang_ask_without_end() {
        let mut held = Held::new("signal".into());
        for asked in 0..MOST_ASKS_IN_A_WHILE {
            assert!(held.may_ask(), "{asked}");
            held.add(b"{}");
            held.count_ask(held.len());
        }
        assert!(!held.may_ask());
        let due = held.take().iter().filter(|message| message.is_due()).count();
        assert_eq!(due, MOST_ASKS_IN_A_WHILE + 1 - MOST_ASKS as usize);
        held.restore(&b"{}\n".repeat(MOST_HELD));
        assert!(!held.has_room(b"{}"));
    }

    #[test]
    fn a_question_from_before_a_message_does_not_count_for_it() {
        let mut held = Held::new("signal".into());
        held.restore(b"1\n2\nhal");
        assert_eq!(held.content(), b"1\n2\n");
        held.count_ask(1);
        assert_eq!(held.pause(), Some(Duration::ZERO));
        held.count_ask(2);
        assert_eq!(held.pause(), Some(Duration::from_secs(1)));
    }
}
