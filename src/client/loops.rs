//! `kuang loops`.

use std::collections::BTreeMap;

use reqwest::Method;
use serde::Deserialize;
use time::OffsetDateTime;

use super::Error;
use super::config::Login;
use super::http::{About, Server};
use super::terminal::{Screen, aligned, local, one_line, safe_json};
use crate::evolution::night::in_words;

#[derive(Deserialize)]
struct Loops {
    on: bool,
    timezone: String,
    loops: Vec<Loop>,
    /// A server of an earlier version does not say it.
    #[serde(default)]
    left_out: Vec<LeftOut>,
    judges: Vec<Judge>,
    cases: Cases,
    night: Night,
    /// A server of an earlier version does not say it.
    dreaming: Option<Dreaming>,
}

#[derive(Deserialize)]
struct Dreaming {
    told: Vec<String>,
}

#[derive(Deserialize)]
struct Loop {
    title: String,
    goal: String,
    value: Option<f64>,
    measured: Vec<String>,
    last: Option<Act>,
}

#[derive(Deserialize)]
struct Act {
    #[serde(with = "time::serde::rfc3339")]
    at: OffsetDateTime,
    what: String,
    why: String,
    change: Option<i64>,
    undone: bool,
}

#[derive(Deserialize)]
struct LeftOut {
    told: String,
}

#[derive(Deserialize)]
struct Judge {
    label: String,
    judge: String,
    accepted: f64,
    good: f64,
    caught: f64,
    bad: f64,
    answers: u32,
    asked: bool,
}

#[derive(Deserialize)]
struct Cases {
    count: u32,
    sealed: u32,
}

#[derive(Deserialize)]
struct Night {
    begun: bool,
    #[serde(with = "time::serde::rfc3339::option")]
    ended_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    next_at: Option<OffsetDateTime>,
    done: Option<BTreeMap<String, u64>>,
}

pub(super) async fn loops(json: bool) -> Result<(), Error> {
    let server = Server::new(&Login::load()?)?;
    let answer = server.learned(Method::GET, "/loops", &[], None, About::All).await?;
    let mut screen = Screen::new();
    if json {
        return screen.print(&format!("{}\n", safe_json(&answer)));
    }
    let loops: Loops = server.understood(answer)?;
    screen.print(&loops.text())
}

impl Loops {
    fn text(&self) -> String {
        let mut text = String::new();
        if !self.on {
            text.push_str("These loops are off in the configuration of the server.\n\n");
        }
        for Loop { title, goal, value, measured, last } in &self.loops {
            let value = value.map(|value| format!(" {:.0}%", value * 100.0)).unwrap_or_default();
            text.push_str(&format!("{}: {}.{value}\n", one_line(title), one_line(goal)));
            for line in measured {
                text.push_str(&format!("  {}\n", one_line(line)));
            }
            if let Some(Act { at, what, why, change, undone }) = last {
                let day = local(*at, &self.timezone);
                let way_back = match change {
                    _ if *undone => " Undone since.".to_owned(),
                    Some(change) => format!(" Change {change}."),
                    None => String::new(),
                };
                text.push_str(&format!("  {}: {} {}{way_back}\n", one_line(&day), one_line(what), one_line(why)));
            }
        }
        if !self.left_out.is_empty() {
            text.push_str("\nLeft out by chance, to compare:\n");
        }
        for LeftOut { told } in &self.left_out {
            text.push_str(&format!("  {}\n", one_line(told)));
        }
        if !self.judges.is_empty() {
            let share = |right: f64, all: f64| {
                if all == 0.0 { "-".to_owned() } else { format!("{:.0}%", right / all * 100.0) }
            };
            let head = ["Question", "Judge", "Yes right", "No right", "Answers", "Asked now"].map(str::to_owned);
            let row = |judge: &Judge| {
                [
                    one_line(&judge.label),
                    one_line(&judge.judge),
                    share(judge.accepted, judge.good),
                    share(judge.caught, judge.bad),
                    judge.answers.to_string(),
                    if judge.asked { "yes" } else { "no" }.to_owned(),
                ]
            };
            let rows: Vec<[String; 6]> = std::iter::once(head).chain(self.judges.iter().map(row)).collect();
            text.push_str(&format!("\n{}", aligned(&rows)));
        }
        let Self { cases: Cases { count, sealed }, night: Night { begun, ended_at, next_at, done }, timezone, .. } =
            self;
        text.push_str(&format!("\nCases: {count}, sealed: {sealed}\n"));
        let time = |at: &Option<OffsetDateTime>, none: &str| {
            at.map_or_else(|| none.to_owned(), |at| one_line(&local(at, timezone)))
        };
        let last = time(ended_at, if *begun { "not done yet" } else { "none" });
        text.push_str(&format!("Last night: {last}\nNext night: {}\n", time(next_at, "none")));
        for (part, count) in done.iter().flatten() {
            text.push_str(&format!("  {}: {count}\n", one_line(in_words(part))));
        }
        if let Some(Dreaming { told }) = &self.dreaming {
            let told: Vec<String> = told.iter().map(|line| one_line(line)).collect();
            text.push_str(&format!("Dreaming: {}\n", told.join("\n")));
        }
        text
    }
}
