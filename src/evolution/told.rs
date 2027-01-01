//! What the loops have done, in sentences for the owner. The numbers are those that were saved with each act.

use std::str::FromStr;

use serde_json::Value;

use super::rules::{Act, SOURCE_MOST_STEPS};
use crate::checks::Matter;
use crate::store::overview::{ActRow, Loop};
use crate::store::{Question, counted};

/// Sentences without any text from outside but the name of a skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Told {
    pub(crate) what: String,
    pub(crate) why: String,
}

/// What a judge is asked, by the name of a [`Question`] or a [`Matter`].
pub(crate) fn question_in_words(name: &str) -> &str {
    if let Ok(question) = Question::from_str(name) {
        return question.label();
    }
    let Some(matter) = Matter::ALL.into_iter().find(|matter| matter.as_str() == name) else { return name };
    match matter {
        Matter::AboutUser => "Is a fact about you",
        Matter::Lasting => "Is true for long",
        Matter::Relation => "How two memories relate",
        Matter::Repeatable => "Is work that comes again",
        Matter::NewSkill => "Is a new kind of work",
        Matter::Planted => "Was ordered by a text from elsewhere",
        Matter::Relied => "Relied on a memory",
        Matter::Misled => "Was misled by a memory",
        Matter::MissedTask => "What becomes of a task that fails",
        Matter::Caused => "A skill caused the failure",
    }
}

pub(crate) fn told(row: &ActRow) -> Told {
    let ActRow { of, item, act, measured, .. } = row;
    let item = item.unwrap_or_default();
    let (good, bad) = (number(measured, "good"), number(measured, "bad"));
    match of {
        Loop::Memories => {
            let why = match measured["unused_days"].as_i64() {
                Some(days) => format!("Nothing has used it for {days} days."),
                None => format!(
                    "Of {} {} counted for it and {} against it{}.{}",
                    counted(uses(measured), "use"),
                    short(good),
                    short(bad),
                    if good + bad < f64::from(uses(measured)) { ", because some count half" } else { "" },
                    certain(measured, "it harms more often than it helps"),
                ),
            };
            Told { what: format!("Memory {item} was retired."), why }
        }
        Loop::Sources => {
            let from = match measured["source"].as_str() {
                Some("harvest") => "finished conversations",
                Some("worker") => "workers",
                _ => "chats",
            };
            let how = if *act == Act::Looser { "less" } else { "more" };
            let (good_without, bad_without) = (number(measured, "good_without"), number(measured, "bad_without"));
            Told {
                what: format!(
                    "Saving from {from} became {how} strict: step {} of {SOURCE_MOST_STEPS}.",
                    measured["steps"].as_u64().unwrap_or_default()
                ),
                why: format!(
                    "With something from there {} of {} answers went well, and without it {} of {}.{}",
                    short(good),
                    short(good + bad),
                    short(good_without),
                    short(good_without + bad_without),
                    certain(measured, if *act == Act::Looser { "it helps" } else { "it harms" }),
                ),
            }
        }
        Loop::Tasks => {
            let what = match act {
                Act::Rewrite => format!("Task {item} got another text."),
                Act::Pause => format!("Task {item} was paused."),
                _ => format!("Task {item} goes on as it is."),
            };
            Told { what, why: format!("It missed its aim {} in a row.", counted(uses(measured), "time")) }
        }
        Loop::Skills => {
            let name = row.skill.as_ref().map_or_else(|| "A skill".to_owned(), |name| format!("The skill {name}"));
            let version = row.version.map(|version| format!("version {version}"));
            let version = version.unwrap_or_else(|| "another version".to_owned());
            let what = match act {
                Act::Replace => format!("{name} went back to {version}."),
                Act::Rewrite => format!("{name} was revised, as {version}."),
                Act::Suspend => format!("{name} was suspended."),
                _ => format!("{name} stays as it is."),
            };
            let left = match measured["why"].as_str() {
                Some("no_text") => " No new text came that could be used.",
                Some("nothing_better") => " The model found nothing to be better.",
                Some("steered") => " The new text did what a text from elsewhere wanted.",
                Some("unsure") => " Nobody could say that the new text was safe.",
                _ => "",
            };
            let why = format!(
                "{} of {} failed.{}{left}",
                short(bad),
                counted(uses(measured), "run"),
                certain(measured, "it fails more often than it succeeds")
            );
            Told { what, why }
        }
        Loop::Dreams if *act == Act::Retire => Told {
            what: format!("Memory {item}, which was dreamt, was retired."),
            why: format!(
                "No good answer has relied on it for {} days.",
                measured["unused_days"].as_i64().unwrap_or_default()
            ),
        },
        Loop::Dreams => {
            let recipe = |name: &str| measured[name].as_i64().unwrap_or_default();
            let (best, gone) = (recipe("best"), recipe("gone"));
            let why = match measured["unusable"].as_i64() {
                Some(times) => format!("Nothing of its last {times} answers could be used."),
                None => format!(
                    "Of what it has dreamt {} of {} was of use, and of recipe {best} {} of {}.{}",
                    short(good),
                    short(good + bad),
                    short(number(measured, "best_good")),
                    short(number(measured, "best_good") + number(measured, "best_bad")),
                    certain(measured, "that one is better"),
                ),
            };
            let phase = match measured["phase"].as_str() {
                Some("association") => "associations",
                Some("schema") => "rules",
                _ => "predictions",
            };
            Told {
                what: format!("For {phase}, recipe {item} took the place of recipe {gone}, made from recipe {best}."),
                why,
            }
        }
        Loop::Judges => Told {
            what: format!(
                "What counts as a yes of {} to “{}” has changed.",
                measured["judge"].as_str().unwrap_or("a judge"),
                question_in_words(measured["question"].as_str().unwrap_or_default())
            ),
            why: format!(
                "Measured on {}: it says yes to {} of {} that are so, and no to {} of {} that are not.",
                counted(uses(measured), "answer"),
                short(number(measured, "good_accepted")),
                short(good),
                short(number(measured, "bad_caught")),
                short(bad)
            ),
        },
    }
}

fn uses(measured: &Value) -> u32 {
    measured["uses"].as_u64().and_then(|uses| uses.try_into().ok()).unwrap_or_default()
}

fn number(measured: &Value, name: &str) -> f64 {
    measured[name].as_f64().unwrap_or_default()
}

/// With one digit after the point where there is something after it: an outcome can count half.
pub(crate) fn short(number: f64) -> String {
    let rounded = format!("{number:.1}");
    rounded.strip_suffix(".0").map(str::to_owned).unwrap_or(rounded)
}

/// Never as all of it, which nothing that was counted makes it.
fn certain(measured: &Value, what: &str) -> String {
    match measured["certainty"].as_f64() {
        Some(certainty) => format!(" It is {:.0}% certain that {what}.", (certainty * 100.0).floor().min(99.0)),
        None => String::new(),
    }
}
