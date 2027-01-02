//! Looks for when the owner writes, and about what, in counts that code has made of their messages. It is given no message.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use jiff::ToSpan;
use jiff::civil::{Date, Weekday};
use jiff::tz::TimeZone;
use oc_kit::OcError;
use serde_json::{Value, json};

use super::forecasts::{Said, can_be_checked, name_of, names_of_weekdays, said_since};
use super::recipes::Recipe;
use super::{Event, Form, Material, Phase, PhaseName, Written};
use crate::background::when::{clock, local_time};
use crate::engine::prompt::zoned;
use crate::error::Error;
use crate::evolution::rules::{FORECAST_OPEN, FORECAST_WEEKLY};
use crate::memory::alike::Aim;
use crate::store::Store;

/// With fewer days nothing could be said of a weekday.
const FEWEST_DAYS: usize = 7;
/// What is expected has to have happened so often in its period, in the days that were looked at.
const FEWEST_EVENTS: usize = 5;
/// On so many days. One evening with five messages is none that comes again.
const FEWEST_EVENT_DAYS: usize = 3;
/// In minutes. A longer one leaves no other time of the same length in the day.
const LENGTHS: std::ops::RangeInclusive<i64> = 60..=12 * 60;
const MOST_WORDS: usize = 5;
/// How many topics the model is given, and for each of them how many hours.
const TOPICS: usize = 15;
const TOPIC_HOURS: usize = 5;
/// Among so many of the most frequent words they are looked for.
const CANDIDATES: usize = 300;
/// A word that a larger part of the messages have is no topic.
const FREQUENT: usize = 3;
const MOST_KNOWN: usize = 30;
const NOT_WEEKLY: &str = "Predict nothing for a single weekday this time.";

pub struct Prediction {
    pub store: Store,
    /// The username in `app.owner`.
    pub owner: String,
    pub timezone: String,
    /// That of the settings, for the sentence.
    pub language: String,
}

impl Phase for Prediction {
    fn name(&self) -> PhaseName {
        PhaseName::Prediction
    }

    /// The days end with the one before the night.
    fn is_once_a_night(&self) -> bool {
        true
    }

    async fn material(&self, recipe: &Recipe, night: Date) -> Result<Result<Material, String>, Error> {
        // Nothing of an answer could be saved.
        if self.store.undecided_forecasts().await?.0 >= FORECAST_OPEN {
            return Ok(Err(format!("The {FORECAST_OPEN} that are still checked come first.")));
        }
        let (zone, days_back) = (self.zone(), recipe.settings.days_back);
        let since = night.checked_sub(i64::from(days_back).days()).map_err(|_| Error::Impossible)?;
        let mut said = said_since(&self.store, &self.owner, since, &zone, true).await?;
        // The night belongs to a day that is not over.
        said.retain(|said| !said.is_answer && (since..night).contains(&said.at.date()));
        let days: BTreeSet<Date> = said.iter().map(|said| said.at.date()).collect();
        if days.len() < FEWEST_DAYS {
            // The same for all recipes, so that a night says it once.
            return Ok(Err(format!("That takes messages on at least {FEWEST_DAYS} different days.")));
        }
        let before = local_time(night, jiff::civil::Time::midnight(), &zone).ok_or(Error::Impossible)?;
        let from = local_time(since, jiff::civil::Time::midnight(), &zone).ok_or(Error::Impossible)?;
        let mut tasks = Hours::default();
        for at in self.store.tasks_by_hand(&self.owner, from).await? {
            let at = zoned(at, &self.timezone).0.datetime();
            if at.date() < night {
                tasks.add(at.date().weekday(), at.hour());
            }
        }
        let known = self
            .store
            .known_forms(before)
            .await?
            .into_iter()
            .take(MOST_KNOWN)
            .map(|form| form.text)
            .collect::<Vec<_>>();
        let has_weekly = self.store.undecided_forecasts().await?.1 < FORECAST_WEEKLY;
        let most = recipe.settings.most;
        let count = move || {
            let text = counted(&said, &days, &tasks, &known, days_back, most);
            let text = if has_weekly { text } else { format!("{NOT_WEEKLY}\n\n{text}") };
            Material { text, schema: schema(), memories: Vec::new(), texts: Vec::new(), said, outside: false }
        };
        let counted = tokio::task::spawn_blocking(count).await;
        Ok(Ok(counted.map_err(|error| OcError::internal(format!("counting messages has failed: {error}")))?))
    }

    fn read(&self, answer: &Value, material: &Material) -> Vec<Written> {
        let given = answer["predictions"].as_array().into_iter().flatten();
        let Some(night) = material.said.last().and_then(|said| said.at.date().tomorrow().ok()) else {
            return Vec::new();
        };
        let forms = given.filter_map(|given| form(given, &material.said, &self.language));
        // One that cannot would only take the place of another one until it is given up.
        forms.filter(|form| can_be_checked(form, &material.said, night, &self.zone())).map(Written::Forecast).collect()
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

    let topics = topics(said);
    if !topics.is_empty() {
        text.push_str("\n\n# Messages with a word in them, and the hours with the most of them\n");
    }
    for (word, count, hours) in topics {
        text.push_str(&format!("\n- {}: {count}; {}", json!(word), hours.most(TOPIC_HOURS)));
    }
    if !tasks.0.is_empty() {
        text.push_str(&format!("\n\n# Tasks that the user added by hand\n\n{}", tasks.most(usize::MAX)));
    }
    if !known.is_empty() {
        text.push_str("\n\n# Expected already, or dropped not long ago, so do not repeat it\n");
        text.extend(known.iter().map(|known| format!("\n- {}", json!(known))));
    }
    text.push_str(&format!("\n\nWrite at most {most} predictions. Answer with JSON only."));
    text
}

/// The words that come up most, without those that are in most messages. All forms of a word count as one, as they do when a
/// prediction is checked.
fn topics(said: &[Said]) -> Vec<(&str, usize, Hours)> {
    let mut places: HashMap<&str, Vec<usize>> = HashMap::new();
    for (place, said) in said.iter().enumerate() {
        for word in said.about.telling() {
            places.entry(word).or_default().push(place);
        }
    }
    let mut words: Vec<(&str, Aim, Vec<usize>)> =
        places.into_iter().map(|(word, places)| (word, Aim::of(word), places)).collect();
    words.sort_unstable_by(|(a, _, one), (b, _, other)| (other.len(), a).cmp(&(one.len(), b)));
    let mut topics: Vec<(&str, usize, Hours)> = Vec::new();
    let mut taken: Vec<&Aim> = Vec::new();
    for (word, aim, _) in words.iter().take(CANDIDATES) {
        if taken.iter().any(|taken| taken.has_word_of(aim)) {
            continue;
        }
        taken.push(aim);
        let forms = words.iter().filter(|(_, other, _)| other.has_word_of(aim));
        let places: BTreeSet<usize> = forms.flat_map(|(_, _, places)| places.iter().copied()).collect();
        if places.len() < FEWEST_EVENTS || places.len() * FREQUENT > said.len() {
            continue;
        }
        let mut hours = Hours::default();
        for at in places.iter().map(|place| said[*place].at) {
            hours.add(at.date().weekday(), at.hour());
        }
        topics.push((word, places.len(), hours));
    }
    topics.sort_by_key(|(_, count, _)| std::cmp::Reverse(*count));
    topics.truncate(TOPICS);
    topics
}

/// What the model has written, if code can check it and it has happened often enough.
fn form(given: &Value, said: &[Said], language: &str) -> Option<Form> {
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
    let form = Form { what, words, weekdays, from: time("from")?, to: time("to")?, text: String::new() };
    let happened: Vec<_> = form.events(said, &[]).0.into_iter().filter(|at| form.covers(*at)).collect();
    let on: BTreeSet<Date> = happened.iter().map(|at| at.date()).collect();
    let fits = LENGTHS.contains(&form.minutes()) && happened.len() >= FEWEST_EVENTS && on.len() >= FEWEST_EVENT_DAYS;
    fits.then(|| Form { text: form.sentence(language), ..form })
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
            "required": ["what", "words", "weekdays", "from", "to"],
            "properties": {
                "what": {"type": "string", "enum": ["message", "topic"]},
                "words": {"type": "array", "items": {"type": "string"}},
                "weekdays": {"type": "array", "items": {"type": "string", "enum": weekdays}},
                "from": {"type": "string"},
                "to": {"type": "string"},
            },
        }}},
    })
}
