//! Reads past conversations of the owner and saves lasting facts from them: one request for each stretch of a
//! conversation, and one transaction for what came of it.
//!
//! Nothing from outside is in what the model reads: no attachment, and no answer with the outside mark. A judge then says
//! of each fact whether it is about the owner and will last. Without an answer it is kept.

use std::borrow::Cow;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Instant;

use regex::Regex;
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::checks::{Asked, Decider, Matter};
use crate::error::Error;
use crate::llm::{LlmError, Pool, estimate};
use crate::memory::asking::{Answer, Asker, LONGEST, NO_ANSWER, Question, is_an_example};
use crate::memory::librarian::{Did, Job, Planned};
use crate::memory::{valid, words};
use crate::store::harvests::{Harvested, HarvestedFact, Stretch, Unusable};
use crate::store::memories::{NewMemory, Source};
use crate::store::{Message, Role, Store};
use crate::tools::path::{readable, without_marks};
use crate::tools::redact::Redactor;

/// Of a stretch, if the model has the room.
const MOST_CHARS: usize = 60_000;
/// Of a message or a part of it.
const PART_CHARS: usize = 4_000;
/// With less room nobody could say anything about a conversation.
const FEWEST_BYTES: usize = 3_000;
const MOST_FACTS: usize = 20;
/// Of the conversation in a request to the judge. With the facts it is less than what is shortened for a judge, which
/// would take away the middle, and with it what a fact from there was made of.
const JUDGED_CHARS: usize = 12_000;
/// For so many facts with their quotations.
const MAX_TOKENS: u32 = 4096;
/// In tokens, what a request takes around its texts.
const FRAME: u32 = 64;

const LEFT_OUT: &str = "[an answer that is left out]";
const ATTACHED: &str = "[an attachment that is left out]";
/// Last, because a small model has forgotten the form after a long conversation.
const END: &str = "\n\n[END]\nThe conversation ends here. Now answer with JSON only.";
const TOO_LONG: &str = "This part of the conversation does not fit the model. Check context_size of its backend.";

pub struct HarvestParts {
    pub store: Store,
    /// The username in `app.owner`.
    pub owner: String,
    pub backends: Pool,
    /// Asks the decision model first, if there is one, and then the same backends.
    pub decider: Arc<Decider>,
    /// The whole system prompt.
    pub prompt: String,
    pub redactor: Redactor,
}

pub struct Harvest {
    parts: HarvestParts,
    /// In bytes, what the model could read in time and within its limits. Only in memory, because it can be faster after
    /// a restart.
    most_bytes: AtomicUsize,
    planned: Planned<Stretch>,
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
        Self { parts, most_bytes: AtomicUsize::new(usize::MAX), planned: Planned::default() }
    }

    fn room(&self, taken: u32, max_tokens: u32) -> Room {
        let bytes = self.parts.backends.room(taken, max_tokens);
        Room { chars: MOST_CHARS, bytes: bytes.min(self.most_bytes.load(Ordering::Relaxed)).max(FEWEST_BYTES) }
    }

    async fn read(&self, mut stretch: Stretch, now: OffsetDateTime) -> Result<(), Error> {
        let started = Instant::now();
        let HarvestParts { store, backends, prompt, redactor, .. } = &self.parts;
        let max_tokens = backends.longest_answer(MAX_TOKENS);
        let schema = schema();
        let taken = [prompt, END, &schema.to_string()].iter().map(|text| estimate(text)).sum::<u32>() + FRAME;
        let room = self.room(taken, max_tokens);
        let lines = lines(&mut stretch, room, redactor);
        let transcript = joined(&lines);
        let said = said(&stretch, redactor);
        // The rest of a long answer, or nothing but attachments.
        if said.is_empty() {
            store.end_harvest(&stretch, Vec::new(), Harvested::default(), now).await?;
            return Ok(());
        }
        let asker = Asker { backends: Cow::Borrowed(backends), redactor, too_long: TOO_LONG };
        let text = format!("{transcript}{END}");
        let tried = stretch.tried;
        let asked = Question { system: prompt, text, schema: &schema, max_tokens, tried };
        let Answer { object, backend, usage } = match asker.ask(asked).await? {
            Ok(answer) => answer,
            Err(failure) => {
                let why = |counts| Unusable {
                    counts,
                    sentence: failure.sentence.clone(),
                    backend: failure.backend.clone(),
                    usage: Default::default(),
                };
                if !tried {
                    store.fail_harvest(&stretch, why(false), now + started.elapsed()).await?;
                }
                let is_about_the_text = tried || asker.is_about_the_text(&failure.error).await;
                // Some providers limit the tokens of each minute, and a small request still has room in that.
                let is_too_much = matches!(
                    failure.error,
                    LlmError::TimedOut | LlmError::ContextTooLarge | LlmError::RateLimited { .. }
                );
                let counts = is_about_the_text && !(is_too_much && self.shorten(&mut stretch, room, &transcript));
                self.give_up(&stretch, why(counts), now + started.elapsed()).await?;
                return if is_about_the_text { Ok(()) } else { Err(Error::Endpoint(failure.sentence)) };
            }
        };
        let backend = Some(backend);
        let Some(facts) = object.as_ref().and_then(facts) else {
            let why = Unusable { counts: true, sentence: NO_ANSWER.to_owned(), backend, usage };
            return self.give_up(&stretch, why, now + started.elapsed()).await;
        };
        let found = facts.len();
        let mut facts: Vec<_> = facts.into_iter().filter_map(|fact| self.memory(fact, &said)).collect();
        self.judge(&stretch, &lines, &mut facts).await;
        store.end_harvest(&stretch, facts, Harvested { found, backend, usage }, now).await?;
        Ok(())
    }

    /// Those from one part of the conversation in one request, with that part.
    async fn judge(&self, stretch: &Stretch, lines: &[Line], facts: &mut [HarvestedFact]) {
        const MATTERS: [Matter; 2] = [Matter::AboutUser, Matter::Lasting];
        let started = Instant::now();
        let decider = &self.parts.decider;
        for (runs, text) in parts(stretch, lines) {
            let mut facts: Vec<_> = facts.iter_mut().filter(|fact| runs.contains(&fact.run)).collect();
            if facts.is_empty() {
                continue;
            }
            let contents: Vec<String> = facts.iter().map(|fact| fact.memory.content.clone()).collect();
            let asked = contents.iter().flat_map(|about| MATTERS.map(|matter| Asked { matter, about }));
            // For all parts together, so that a judge that hangs does not hold the librarian up for each.
            let left = LONGEST.saturating_sub(started.elapsed());
            // Nothing in it is from outside, so what looks like a mark is none.
            let decided = decider.ask(&without_marks(&text), &asked.collect::<Vec<_>>(), left).await;
            for (fact, decided) in facts.iter_mut().zip(decided.chunks(MATTERS.len())) {
                fact.judged.clear();
                for decided in decided.iter().flatten() {
                    let decided = decider.for_source(Source::Harvest, decided.clone()).await;
                    fact.judged.push(decider.judged(decided));
                }
                fact.is_kept = fact.judged.iter().all(|judged| judged.decided.is_yes());
            }
        }
    }

    async fn give_up(&self, stretch: &Stretch, why: Unusable, now: OffsetDateTime) -> Result<(), Error> {
        tracing::warn!(thread = stretch.thread, why = why.sentence, "a part of a conversation was not harvested");
        self.parts.store.fail_harvest(stretch, why, now).await?;
        Ok(())
    }

    /// Makes the stretch half as long, and those after it no longer than that. False if it is as short as it can be.
    fn shorten(&self, stretch: &mut Stretch, room: Room, before: &str) -> bool {
        let bytes = (before.len() / 2).max(FEWEST_BYTES);
        let is_shorter = before.len() > FEWEST_BYTES
            && joined(&lines(stretch, Room { bytes, ..room }, &self.parts.redactor)).len() < before.len();
        // If even the shortest fails, it is not the length that the model cannot cope with.
        self.most_bytes.store(if is_shorter { bytes } else { usize::MAX }, Ordering::Relaxed);
        is_shorter
    }

    /// `said` is what the owner has said in the stretch, the last first. Nothing if the fact is not fit to be a memory.
    fn memory(&self, fact: Fact, said: &[Message]) -> Option<HarvestedFact> {
        // Reading the JSON can have uncovered a secret that was written with escapes.
        let content = valid::memory(&self.parts.redactor.clean_hidden(&fact.fact));
        let content = content.inspect_err(|why| tracing::debug!(why, "a harvested fact is not saved")).ok()?;
        if is_an_example(&self.parts.prompt, &content) {
            return None;
        }
        let quoted = valid::quoted_from(&self.parts.redactor.clean_hidden(&fact.quote), said);
        let (message, quote) = match quoted {
            Some((message, quote)) => (message, Some(quote)),
            None => (closest(&content, said)?, None),
        };
        let memory = NewMemory {
            content,
            source: Source::Harvest,
            // The words are the owner's, but the fact is what the model has made of them.
            stated: false,
            outside: false,
            quote,
            asked: None,
        };
        Some(HarvestedFact { memory, run: message.run_id, judged: Vec::new(), is_kept: true })
    }
}

impl Job for Harvest {
    fn name(&self) -> &'static str {
        "harvest"
    }

    async fn wants_model(&self, now: OffsetDateTime) -> Result<bool, Error> {
        let stretch = self.parts.store.harvest_due(&self.parts.owner, MOST_CHARS, now).await?;
        let asks = stretch.is_some();
        self.planned.keep(now, stretch);
        Ok(asks)
    }

    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        let stretch = match self.planned.take(now) {
            Some(stretch) => stretch,
            None => self.parts.store.harvest_due(&self.parts.owner, MOST_CHARS, now).await?,
        };
        let Some(stretch) = stretch else { return Ok(Did::Nothing) };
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

/// The message that has most of the words of a fact, or the last one of several.
fn closest<'a>(fact: &str, said: &'a [Message]) -> Option<&'a Message> {
    // Without words such as "the", which nearly every message has.
    let long = fact.split_whitespace().filter(|word| word.chars().count() > 3).collect::<Vec<_>>().join(" ");
    let terms = words::terms(&long);
    said.iter().rev().max_by_key(|message| words::passage(&message.content, &terms, usize::MAX).hits)
}

fn own_text(message: &Message, redactor: &Redactor) -> String {
    redactor.clean_hidden(valid::typed(&message.content))
}

/// As much of the stretch as there is room for, which then ends there. A question and its answer are parted only if they
/// are too long together.
fn lines(stretch: &mut Stretch, room: Room, redactor: &Redactor) -> Vec<Line> {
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
    lines
}

fn joined(lines: &[Line]) -> String {
    lines.iter().map(|line| line.text.as_str()).filter(|text| !text.is_empty()).collect::<Vec<_>>().join("\n")
}

/// The conversation in parts of whole runs, as few as [`JUDGED_CHARS`] allows, each with its runs. Only a run that is
/// longer by itself makes a longer part.
fn parts(stretch: &Stretch, lines: &[Line]) -> Vec<(Vec<i64>, String)> {
    let mut parts: Vec<(Vec<i64>, String)> = Vec::new();
    let run_of = |line: &Line| stretch.messages.get(line.message).map(|message| message.run_id);
    for of_run in lines.chunk_by(|one, other| run_of(one) == run_of(other)) {
        let (Some(run), text) = (run_of(&of_run[0]), joined(of_run)) else { continue };
        match parts.last_mut() {
            Some((runs, before)) if before.chars().count() + text.chars().count() < JUDGED_CHARS => {
                runs.push(run);
                before.push('\n');
                before.push_str(&text);
            }
            _ => parts.push((vec![run], text)),
        }
    }
    parts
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
        false => redactor.clean_hidden(&message.content),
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
fn facts(object: &Value) -> Option<Vec<Fact>> {
    let given = object["facts"].as_array()?;
    let read = |entry: &Value| {
        let fact = entry["fact"].as_str()?;
        Some(Fact { fact: fact.to_owned(), quote: entry["quote"].as_str().unwrap_or_default().to_owned() })
    };
    let facts: Vec<Fact> = given.iter().filter_map(read).take(MOST_FACTS).collect();
    (given.is_empty() || !facts.is_empty()).then_some(facts)
}
