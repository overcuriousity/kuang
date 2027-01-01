//! Looks for when the owner writes, and about what, in counts that code has made of their messages. It is given no message.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use jiff::ToSpan;
use jiff::civil::{Date, Weekday};
use jiff::tz::TimeZone;
use oc_kit::OcError;
use serde_json::{Value, json};

use super::forecasts::{Said, name_of, names_of_weekdays, said_since};
use super::recipes::Recipe;
use super::{Event, Form, Material, Phase, PhaseName, Written};
use crate::background::when::{clock, local_time};
use crate::engine::prompt::zoned;
use crate::error::Error;
use crate::memory::alike::Aim;
use crate::store::Store;
use crate::tools::path::readable;

/// With fewer days nothing could be said of a weekday.
const FEWEST_DAYS: usize = 7;
/// What is expected has to have happened so often in its period, in the days that were looked at.
const FEWEST_EVENTS: usize = 5;
/// In minutes. A longer one leaves no other time of the same length in the day.
const LENGTHS: std::ops::RangeInclusive<i64> = 60..=12 * 60;
const MOST_WORDS: usize = 5;
/// How many topics the model is given, and for each of them how many hours.
const TOPICS: usize = 15;
const TOPIC_HOURS: usize = 5;
/// A word that a larger part of the messages have is no topic.
const FREQUENT: usize = 3;
const MOST_KNOWN: usize = 30;
const TEXT_CHARS: usize = 200;

pub struct Prediction {
    pub store: Store,
    /// The username in `app.owner`.
    pub owner: String,
    pub timezone: String,
}

impl Phase for Prediction {
    fn name(&self) -> PhaseName {
        PhaseName::Prediction
    }

    async fn material(&self, recipe: &Recipe, night: Date) -> Result<Result<Material, String>, Error> {
        let (zone, days_back) = (self.zone(), recipe.settings.days_back);
        let since = night.checked_sub(i64::from(days_back).days()).map_err(|_| Error::Impossible)?;
        let mut said = said_since(&self.store, &self.owner, since, &zone, true).await?;
        // The night belongs to a day that is not over.
        said.retain(|said| (since..night).contains(&said.at.date()));
        let days: BTreeSet<Date> = said.iter().map(|said| said.at.date()).collect();
        if days.len() < FEWEST_DAYS {
            // The same for all recipes, so that a night says it once.
            return Ok(Err(format!("That takes messages on at least {FEWEST_DAYS} different days.")));
        }
        let from = local_time(since, jiff::civil::Time::midnight(), &zone).ok_or(Error::Impossible)?;
        let mut tasks = Hours::default();
        for at in self.store.tasks_by_hand(&self.owner, from).await? {
            let at = zoned(at, &self.timezone).0.datetime();
            if at.date() < night {
                tasks.add(at.date().weekday(), at.hour());
            }
        }
        let known = self.store.expected_texts(MOST_KNOWN).await?;
        let most = recipe.settings.most;
        let count = move || {
            let text = counted(&said, &days, &tasks, &known, days_back, most);
            Material { text, schema: schema(), memories: Vec::new(), texts: Vec::new(), said, outside: false }
        };
        let counted = tokio::task::spawn_blocking(count).await;
        Ok(Ok(counted.map_err(|error| OcError::internal(format!("counting messages has failed: {error}")))?))
    }

    fn read(&self, answer: &Value, material: &Material) -> Vec<Written> {
        let given = answer["predictions"].as_array().into_iter().flatten();
        given.filter_map(|given| form(given, &material.said)).map(Written::Forecast).collect()
    }
}

impl Prediction {
    fn zone(&self) -> TimeZone {
        zoned(time::OffsetDateTime::UNIX_EPOCH, &self.timezone).0.time_zone().clone()
    }
}

/// How much there was in each hour of each weekday.
#[derive(Debug, Default)]
struct Hours(BTreeMap<(i8, i8), u32>);

impl Hours {
    fn add(&mut self, weekday: Weekday, hour: i8) {
        *self.0.entry((weekday.to_monday_zero_offset(), hour)).or_default() += 1;
    }

    /// Those with the most, in the order of the week.
    fn most(&self, most: usize) -> String {
        let mut hours: Vec<_> = self.0.iter().collect();
        hours.sort_by_key(|(_, count)| std::cmp::Reverse(**count));
        hours.truncate(most);
        hours.sort_unstable();
        let said = |((weekday, hour), count): (&(i8, i8), &u32)| {
            let weekday = Weekday::from_monday_zero_offset(*weekday).map(name_of).unwrap_or_default();
            format!("{weekday} {hour:02}:00 {count}")
        };
        hours.into_iter().map(said).collect::<Vec<_>>().join(", ")
    }
}

fn counted(said: &[Said], days: &BTreeSet<Date>, tasks: &Hours, known: &[String], days_back: u32, most: u32) -> String {
    let mut text = format!(
        "The last {days_back} days. The user wrote {} messages, on {} of these days.\n\n# Messages by weekday and hour\n",
        said.len(),
        days.len()
    );
    for weekday in Weekday::Monday.cycle_forward().take(7) {
        let written = days.iter().filter(|day| day.weekday() == weekday).count();
        let mut hours: BTreeMap<i8, (u32, BTreeSet<Date>)> = BTreeMap::new();
        for at in said.iter().map(|said| said.at).filter(|at| at.date().weekday() == weekday) {
            let (count, on) = hours.entry(at.hour()).or_default();
            *count += 1;
            on.insert(at.date());
        }
        let hours = hours.into_iter().map(|(hour, (count, on))| format!("{hour:02}:00 {count} on {} days", on.len()));
        let hours = hours.collect::<Vec<_>>().join(", ");
        let hours = if hours.is_empty() { "none".to_owned() } else { hours };
        text.push_str(&format!("\n- {} (wrote on {written} of them): {hours}", name_of(weekday)));
    }

    let mut topics: HashMap<&str, (usize, Hours)> = HashMap::new();
    for said in said {
        for word in said.about.telling() {
            let (count, hours) = topics.entry(word).or_default();
            *count += 1;
            hours.add(said.at.date().weekday(), said.at.hour());
        }
    }
    let mut topics: Vec<_> = topics
        .into_iter()
        .filter(|(_, (count, _))| *count >= FEWEST_EVENTS && *count * FREQUENT <= said.len())
        .collect();
    topics.sort_unstable_by_key(|(word, (count, _))| (std::cmp::Reverse(*count), *word));
    if !topics.is_empty() {
        text.push_str("\n\n# Messages with a word in them, and the hours with the most of them\n");
    }
    for (word, (count, hours)) in topics.into_iter().take(TOPICS) {
        text.push_str(&format!("\n- {}: {count}; {}", json!(word), hours.most(TOPIC_HOURS)));
    }
    if !tasks.0.is_empty() {
        text.push_str(&format!("\n\n# Tasks that the user added by hand\n\n{}", tasks.most(usize::MAX)));
    }
    if !known.is_empty() {
        text.push_str("\n\n# Expected already, so do not repeat it\n");
        text.extend(known.iter().map(|known| format!("\n- {}", json!(known))));
    }
    text.push_str(&format!("\n\nWrite at most {most} predictions. Answer with JSON only."));
    text
}

/// What the model has written, if code can check it and it has happened often enough.
fn form(given: &Value, said: &[Said]) -> Option<Form> {
    let what: Event = serde_json::from_value(given["what"].clone()).ok()?;
    let strings = |name: &str| -> Option<Vec<&str>> { given[name].as_array()?.iter().map(Value::as_str).collect() };
    let words = if what == Event::Topic { topic(&strings("words")?, said)? } else { Vec::new() };
    let named: Vec<String> = strings("weekdays")?.iter().map(|name| name.trim().to_lowercase()).collect();
    if named.is_empty() || !named.iter().all(|name| names_of_weekdays().any(|of| of == name)) {
        return None;
    }
    let weekdays = names_of_weekdays().filter(|name| named.iter().any(|of| of == name)).map(str::to_owned).collect();
    let time = |name: &str| match given[name].as_str()?.trim() {
        "24:00" => clock("00:00").ok(),
        time => clock(time).ok(),
    };
    let text = readable(given["text"].as_str()?);
    let form = Form { what, words, weekdays, from: time("from")?, to: time("to")?, text };
    let happened = form.events(said).into_iter().filter(|at| form.covers(*at)).count();
    let fits =
        LENGTHS.contains(&form.minutes()) && form.text.chars().count() <= TEXT_CHARS && happened >= FEWEST_EVENTS;
    fits.then_some(form)
}

/// The words in the form in which they are compared. Nothing if one of them is none that says something, or nobody wrote it.
fn topic(words: &[&str], said: &[Said]) -> Option<Vec<String>> {
    if !(1..=MOST_WORDS).contains(&words.len()) {
        return None;
    }
    let mut topic = BTreeSet::new();
    for word in words {
        let of = Aim::of(word);
        let mut telling = of.telling();
        let (Some(word), None) = (telling.next(), telling.next()) else { return None };
        if !said.iter().any(|said| said.about.has_word_of(&of)) {
            return None;
        }
        topic.insert(word.to_owned());
    }
    Some(topic.into_iter().collect())
}

fn schema() -> Value {
    let weekdays: Vec<&str> = names_of_weekdays().collect();
    json!({
        "type": "object", "required": ["predictions"], "additionalProperties": false,
        "properties": {"predictions": {"type": "array", "items": {
            "type": "object", "additionalProperties": false,
            "required": ["what", "words", "weekdays", "from", "to", "text"],
            "properties": {
                "what": {"type": "string", "enum": ["message", "topic"]},
                "words": {"type": "array", "items": {"type": "string"}},
                "weekdays": {"type": "array", "items": {"type": "string", "enum": weekdays}},
                "from": {"type": "string"},
                "to": {"type": "string"},
                "text": {"type": "string"},
            },
        }}},
    })
}
