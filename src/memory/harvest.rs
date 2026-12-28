//! Reads past conversations of the owner and saves lasting facts from them: one request for each stretch of a
//! conversation, and one transaction for what came of it.
//!
//! Nothing from outside is in what the model reads: no attachment, and no answer with the outside mark. So what it finds
//! need not wait for the owner.

use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use regex::Regex;
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::engine::question;
use crate::error::Error;
use crate::llm::{Finish, LlmError, Pool, PoolError, Request, estimate, object_in};
use crate::memory::librarian::{Did, Job};
use crate::memory::valid;
use crate::store::harvests::{Harvested, Stretch, Unusable};
use crate::store::memories::{NewMemory, Source};
use crate::store::{Message, Role, Store};
use crate::tools::path::readable;
use crate::tools::redact::Redactor;

/// Of a stretch, if the model has the room.
const MOST_CHARS: usize = 60_000;
/// Of a message or a part of it.
const PART_CHARS: usize = 4_000;
/// With less room nobody could say anything about a conversation.
const FEWEST_BYTES: usize = 3_000;
const MOST_FACTS: usize = 20;
/// For so many facts with their quotations.
const MAX_TOKENS: u32 = 4096;
/// In tokens, what a request takes around its texts.
const FRAME: u32 = 64;

const LEFT_OUT: &str = "[an answer that is left out]";
const ATTACHED: &str = "[an attachment that is left out]";
/// Last, because a small model has forgotten the form after a long conversation.
const END: &str = "\n\n[END]\nThe conversation ends here. Now answer with JSON only.";
const NO_ANSWER: &str = "The model gave no answer that can be used.";
/// The sentence of the error itself is about a chat.
const TOO_LONG: &str = "This part of the conversation does not fit the model. Check context_size of its backend.";

pub struct HarvestParts {
    pub store: Store,
    /// The username in `app.owner`.
    pub owner: String,
    pub backends: Pool,
    /// The whole system prompt.
    pub prompt: String,
    pub redactor: Redactor,
}

pub struct Harvest {
    parts: HarvestParts,
    /// In bytes, what the model could read in time and within its limits. Only in memory, because it can be faster after a restart.
    most_bytes: AtomicUsize,
}

/// What a request has room for beside its other texts.
#[derive(Debug, Clone, Copy)]
struct Room {
    chars: usize,
    bytes: usize,
}

/// A line of the conversation as the model reads it.
struct Line {
    /// Empty if the message has nothing to read.
    text: String,
    /// The place of its message in the stretch.
    message: usize,
    /// It ends after so many characters of that. Nothing if it has the end of it.
    chars_read: Option<usize>,
}

impl Harvest {
    pub fn new(parts: HarvestParts) -> Self {
        Self { parts, most_bytes: AtomicUsize::new(usize::MAX) }
    }

    fn room(&self, taken: u32, max_tokens: u32) -> Room {
        let tokens = self.parts.backends.configs().map(|config| {
            let left = config.context_size.saturating_sub(max_tokens.min(config.max_tokens)).saturating_sub(taken);
            left.min(config.context_size / 2)
        });
        // The reverse of `estimate`.
        let bytes = tokens.min().unwrap_or_default() as usize * 3;
        Room { chars: MOST_CHARS, bytes: bytes.min(self.most_bytes.load(Ordering::Relaxed)).max(FEWEST_BYTES) }
    }

    async fn read(&self, mut stretch: Stretch, now: OffsetDateTime) -> Result<(), Error> {
        let started = Instant::now();
        let HarvestParts { store, backends, prompt, redactor, .. } = &self.parts;
        let max_tokens = backends.longest_answer(MAX_TOKENS);
        let schema = schema();
        let taken = [prompt, END, &schema.to_string()].iter().map(|text| estimate(text)).sum::<u32>() + FRAME;
        let room = self.room(taken, max_tokens);
        let transcript = transcript(&mut stretch, room, redactor);
        let said = said(&stretch, redactor);
        // The rest of a long answer, or nothing but attachments.
        if said.is_empty() {
            store.end_harvest(&stretch, Vec::new(), Harvested::default(), now).await?;
            return Ok(());
        }
        // Before the stretch, because that may end the server, and then nobody could say whose fault it was.
        if stretch.tried {
            self.probe().await.map_err(|error| Error::Endpoint(self.sentence(&error)))?;
        }
        let messages = [question(format!("{transcript}{END}"))];
        let request = Request { system: prompt, messages: &messages, tools: &[], max_tokens, schema: Some(&schema) };
        let answered = backends.call(&request, &mut |_| {}).await;
        let (completion, backend) = match answered {
            Ok(answered) => answered,
            Err(error) => {
                let is_its_fault = stretch.tried || self.is_about_the_text(&error).await;
                // Some providers limit the tokens of each minute, and a small request still has room in that.
                let is_too_much = matches!(
                    error.error,
                    LlmError::TimedOut | LlmError::ContextTooLarge | LlmError::RateLimited { .. }
                );
                let counts = is_its_fault && !(is_too_much && self.shorten(&mut stretch, room, &transcript));
                let sentence = self.sentence(&error);
                let backend = Some(error.backend).filter(|name| !name.is_empty());
                let why = Unusable { counts, sentence: sentence.clone(), backend, usage: Default::default() };
                self.give_up(&stretch, why, now + started.elapsed()).await?;
                return if is_its_fault { Ok(()) } else { Err(Error::Endpoint(sentence)) };
            }
        };
        let (usage, backend) = (completion.usage, Some(backend));
        // One that was cut off can end within a fact.
        let is_whole = completion.finish != Finish::Length;
        let Some(facts) = facts(&redactor.clean(&completion.content)).filter(|_| is_whole) else {
            let why = Unusable { counts: true, sentence: NO_ANSWER.to_owned(), backend, usage };
            return self.give_up(&stretch, why, now + started.elapsed()).await;
        };
        let found = facts.len();
        let memories = facts.into_iter().filter_map(|fact| self.memory(fact, &said)).collect();
        store.end_harvest(&stretch, memories, Harvested { found, backend, usage }, now).await?;
        Ok(())
    }

    async fn give_up(&self, stretch: &Stretch, why: Unusable, now: OffsetDateTime) -> Result<(), Error> {
        tracing::warn!(thread = stretch.thread, why = why.sentence, "a part of a conversation was not harvested");
        self.parts.store.fail_harvest(stretch, why, now).await?;
        Ok(())
    }

    fn sentence(&self, error: &PoolError) -> String {
        match error.error {
            LlmError::ContextTooLarge => TOO_LONG.to_owned(),
            _ => self.parts.redactor.clean(&error.to_string()),
        }
    }

    /// Makes the stretch half as long, and those after it no longer than that. False if it is as short as it can be.
    fn shorten(&self, stretch: &mut Stretch, room: Room, before: &str) -> bool {
        let bytes = (before.len() / 2).max(FEWEST_BYTES);
        let is_shorter = before.len() > FEWEST_BYTES
            && transcript(stretch, Room { bytes, ..room }, &self.parts.redactor).len() < before.len();
        // If even the shortest fails, it is not the length that the model cannot cope with.
        self.most_bytes.store(if is_shorter { bytes } else { usize::MAX }, Ordering::Relaxed);
        is_shorter
    }

    /// A small request that every model can answer.
    async fn probe(&self) -> Result<(), PoolError> {
        let messages = [question("Answer with the word yes.".to_owned())];
        let request = Request { system: "", messages: &messages, tools: &[], max_tokens: 16, schema: None };
        self.parts.backends.call(&request, &mut |_| {}).await.map(|_| ())
    }

    /// Whether the model would have answered to something else. One that is away or takes nothing says nothing about the
    /// conversation, which would otherwise be passed over.
    async fn is_about_the_text(&self, error: &PoolError) -> bool {
        match error.error {
            LlmError::ContextTooLarge => true,
            LlmError::Unreachable | LlmError::Unauthorized | LlmError::RateLimited { .. } => false,
            LlmError::TimedOut | LlmError::BadResponse(_) | LlmError::Status(_) => self.probe().await.is_ok(),
        }
    }

    /// `said` is what the owner has said in the stretch, the last first. Nothing if the fact is not fit to be a memory
    /// or is not in the owner's words: a small model also gives what only Kuang has said.
    fn memory(&self, fact: Fact, said: &[Message]) -> Option<NewMemory> {
        // Reading the JSON can have uncovered a secret that was written with escapes.
        let content = valid::memory(&self.parts.redactor.clean(&fact.fact));
        let content = content.inspect_err(|why| tracing::debug!(why, "a harvested fact is not saved")).ok()?;
        if self.is_an_example(&content) {
            return None;
        }
        let quote = valid::quoted_in(&self.parts.redactor.clean(&fact.quote), said)?;
        Some(NewMemory {
            content,
            source: Source::Harvest,
            // The words are the owner's, but the fact is what the model has made of them.
            stated: false,
            outside: false,
            quote: Some(quote),
            asked: None,
        })
    }

    /// A small model repeats the examples of the prompt when it finds nothing.
    fn is_an_example(&self, fact: &str) -> bool {
        let (prompt, fact) = (valid::sameness(&self.parts.prompt), valid::sameness(fact));
        ["", "."].iter().any(|end| prompt.contains(&format!("\"{fact}{end}\"")))
    }
}

impl Job for Harvest {
    fn name(&self) -> &'static str {
        "harvest"
    }

    async fn wants_model(&self, now: OffsetDateTime) -> Result<bool, Error> {
        Ok(self.parts.store.harvest_due(&self.parts.owner, 1, now).await?.is_some())
    }

    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        let Some(stretch) = self.parts.store.harvest_due(&self.parts.owner, MOST_CHARS, now).await? else {
            return Ok(Did::Nothing);
        };
        self.read(stretch, now).await?;
        Ok(Did::Something)
    }
}

/// What the owner has typed in the messages of the stretch, the last first. The whole of each, also when only a part of
/// it is read, because a piece alone could say the opposite.
fn said(stretch: &Stretch, redactor: &Redactor) -> Vec<Message> {
    let own = stretch.messages.iter().rev().filter(|message| message.role == Role::User);
    own.map(|message| Message { content: own_text(message, redactor), ..message.clone() })
        .filter(|message| !message.content.is_empty())
        .collect()
}

fn own_text(message: &Message, redactor: &Redactor) -> String {
    redactor.clean(valid::typed(&message.content))
}

/// As much of the stretch as there is room for, which then ends there. A question and its answer are parted only if they
/// are too long together.
fn transcript(stretch: &mut Stretch, room: Room, redactor: &Redactor) -> String {
    let mut lines: Vec<Line> = Vec::new();
    let mut left = room;
    let mut next = 0;
    while let Some(first) = stretch.messages.get(next) {
        let run = first.run_id;
        let length = stretch.messages[next..].iter().take_while(|message| message.run_id == run).count();
        let of_run: Vec<Line> =
            (next..next + length).flat_map(|message| lines_of(stretch, message, room, redactor)).collect();
        let mut after = left;
        if of_run.iter().all(|line| after.take(line)) {
            lines.extend(of_run);
            (left, next) = (after, next + length);
            continue;
        }
        if next > 0 {
            stretch.end_at(next, None);
            break;
        }
        // At least one, or this would never end.
        let fit = of_run.iter().take_while(|line| left.take(line)).count().max(1);
        lines.extend(of_run.into_iter().take(fit));
        if let Some(last) = lines.last() {
            stretch.end_at(last.message + 1, last.chars_read);
        }
        break;
    }
    let lines: Vec<String> = lines.into_iter().map(|line| line.text).filter(|text| !text.is_empty()).collect();
    lines.join("\n")
}

impl Room {
    /// False if the line does not fit.
    fn take(&mut self, line: &Line) -> bool {
        let (chars, bytes) = (line.text.chars().count() + 1, line.text.len() + 1);
        let fits = chars <= self.chars && bytes <= self.bytes;
        if fits {
            (self.chars, self.bytes) = (self.chars - chars, self.bytes - bytes);
        }
        fits
    }
}

/// The message in parts of at most 4000 characters, each on one line, without what was in another stretch.
fn lines_of(stretch: &Stretch, at: usize, room: Room, redactor: &Redactor) -> Vec<Line> {
    let message = &stretch.messages[at];
    let is_own = message.role == Role::User;
    let speaker = if is_own { "USER" } else { "KUANG" };
    let whole = |text: &str| vec![Line { text: format!("[{speaker}] {text}"), message: at, chars_read: None }];
    // Before it is parted, because a part of a secret is not recognised.
    let text = match is_own {
        true => own_text(message, redactor),
        false if message.outside => return whole(LEFT_OUT),
        false => redactor.clean(&message.content),
    };
    if is_own && text.is_empty() {
        return whole(ATTACHED);
    }
    let chars: Vec<char> = text.chars().collect();
    let first = if at == 0 { stretch.skipped } else { 0 };
    let last =
        stretch.chars_read.filter(|_| at + 1 == stretch.messages.len()).map_or(chars.len(), |end| end.min(chars.len()));
    let mut lines = Vec::new();
    let mut start = first;
    while start < last {
        let end = start + part(&chars[start..last], room.bytes);
        let text = readable(&chars[start..end].iter().collect::<String>());
        let text = if text.is_empty() {
            text
        } else {
            let more = if start > 0 { ", continued" } else { "" };
            format!("[{speaker}{more}] {}", without_labels(&text))
        };
        lines.push(Line { text, message: at, chars_read: Some(end).filter(|end| *end < chars.len()) });
        start = end;
    }
    lines
}

/// How many characters the next part has. It ends between two words if there is a place for that in its last quarter.
fn part(chars: &[char], bytes: usize) -> usize {
    // What is around the text takes room too.
    let mut left = bytes.saturating_sub(100);
    let fits = chars.iter().take(PART_CHARS).take_while(|c| {
        let fits = c.len_utf8() <= left;
        left = left.saturating_sub(c.len_utf8());
        fits
    });
    let most = fits.count().max(1);
    if most == chars.len() {
        return most;
    }
    let is_break = |at: &usize| chars[at - 1].is_whitespace();
    (most - most / 4..=most).rev().filter(|at| *at > 0).find(is_break).unwrap_or(most)
}

/// The line with nothing left in it that looks like the start of another one or like the end of the conversation.
fn without_labels(line: &str) -> String {
    #[expect(clippy::expect_used, reason = "the pattern is a constant that the tests use")]
    static LABEL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\[(\s*(?:user|kuang|end)\b)").expect("the pattern is valid"));
    LABEL.replace_all(line, r"\[$1").into_owned()
}

struct Fact {
    fact: String,
    quote: String,
}

fn schema() -> Value {
    let text = json!({"type": "string"});
    let fact = json!({
        "type": "object", "required": ["fact", "quote"], "additionalProperties": false,
        "properties": {"fact": text, "quote": text},
    });
    // Not every server knows how to limit the length of a list, so the prompt says it.
    json!({
        "type": "object", "required": ["facts"], "additionalProperties": false,
        "properties": {"facts": {"type": "array", "items": fact}},
    })
}

/// Nothing if the answer has not the form that was asked for. A single entry that has not is left out.
fn facts(answer: &str) -> Option<Vec<Fact>> {
    let object = object_in(answer)?;
    let given = object["facts"].as_array()?;
    let read = |entry: &Value| {
        let fact = entry["fact"].as_str()?;
        Some(Fact { fact: fact.to_owned(), quote: entry["quote"].as_str().unwrap_or_default().to_owned() })
    };
    let facts: Vec<Fact> = given.iter().filter_map(read).take(MOST_FACTS).collect();
    (given.is_empty() || !facts.is_empty()).then_some(facts)
}
