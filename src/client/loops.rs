//! `kuang loops`.

use std::collections::BTreeMap;

use reqwest::Method;
use serde::Deserialize;

use super::Error;
use super::config::Login;
use super::http::{About, Server};
use super::terminal::{Screen, aligned, one_line, safe_json};
use crate::evolution::night::in_words;

#[derive(Deserialize)]
struct Loops {
    on: bool,
    loops: Vec<Loop>,
    judges: Vec<Judge>,
    cases: Cases,
    night: Night,
}

#[derive(Deserialize)]
struct Loop {
    name: String,
    goal: String,
    value: Option<f64>,
    measured: Vec<String>,
    last: Option<Act>,
}

#[derive(Deserialize)]
struct Act {
    at: String,
    what: String,
    why: String,
    change: Option<i64>,
    undone: bool,
}

#[derive(Deserialize)]
struct Judge {
    question: String,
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
    ended_at: Option<String>,
    next_at: Option<String>,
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
        for Loop { name, goal, value, measured, last } in &self.loops {
            let value = value.map(|value| format!(" {:.0}%", value * 100.0)).unwrap_or_default();
            text.push_str(&format!("{}: {}.{value}\n", one_line(name), one_line(goal)));
            for line in measured {
                text.push_str(&format!("  {}\n", one_line(line)));
            }
            if let Some(Act { at, what, why, change, undone }) = last {
                let day = at.split('T').next().unwrap_or_default();
                let way_back = match change {
                    _ if *undone => " Undone since.".to_owned(),
                    Some(change) => format!(" Change {change}."),
                    None => String::new(),
                };
                text.push_str(&format!("  {}: {} {}{way_back}\n", one_line(day), one_line(what), one_line(why)));
            }
        }
        if !self.judges.is_empty() {
            let share = |right: f64, all: f64| {
                if all == 0.0 { "-".to_owned() } else { format!("{:.0}%", right / all * 100.0) }
            };
            let head = ["Question", "Judge", "Yes right", "No right", "Answers", "Asked now"].map(str::to_owned);
            let row = |judge: &Judge| {
                [
                    one_line(&judge.question),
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
        let Self { cases: Cases { count, sealed }, night: Night { ended_at, next_at, done }, .. } = self;
        text.push_str(&format!("\nCases: {count}, sealed: {sealed}\n"));
        let time = |at: &Option<String>| at.as_deref().map_or_else(|| "none".to_owned(), one_line);
        text.push_str(&format!("Last night: {}\nNext night: {}\n", time(ended_at), time(next_at)));
        for (part, count) in done.iter().flatten() {
            text.push_str(&format!("  {}: {count}\n", one_line(in_words(part))));
        }
        text
    }
}
