//! What the owner sees of the loops by which Kuang gets better: what each is for, what it has measured and what it did last.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};

use oc_kit::identity::users::User;
use serde::Serialize;
use time::{Duration, OffsetDateTime};
use utoipa::ToSchema;

use super::dreams::Dreaming;
use super::{Service, ServiceParts, counted};
use crate::checks::Matter;
use crate::engine::prompt::shown;
use crate::error::Error;
use crate::evolution::night::in_words;
use crate::evolution::rules::{
    Act, DREAM_JUDGED, JUDGE_FEWEST, LEFT_OUT_FEWEST, MEMORY_HARMS, SKILL_FAILS, SOURCE_DAYS, SOURCE_FEWEST,
    TASK_MISSED_IN_A_ROW,
};
use crate::evolution::told::{question_in_words, short, told};
use crate::store::Question;
use crate::store::changes::{Area, Source};
use crate::store::overview::{Compared, Learned, Loop, Went};
use crate::store::sources::Weighed;

/// For so long back the loops are measured.
const DAYS: u32 = 28;

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Loops {
    /// Whether they act, and not only show what they did before they were turned off.
    pub on: bool,
    /// Over so many days the values are counted.
    pub days: u32,
    pub loops: Vec<LoopView>,
    /// How runs went with something that was learned, and how those from which it was left out by chance.
    pub left_out: Vec<LeftOutView>,
    /// How often each judge was right, as it is asked now.
    pub judges: Vec<JudgeView>,
    pub cases: CasesView,
    pub night: LastNight,
    pub dreaming: Dreaming,
    /// In which the owner reads times.
    pub timezone: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct LoopView {
    /// `memories`, `sources`, `skills`, `tasks`, `judges` or `dreams`.
    pub name: &'static str,
    /// The name in words.
    pub title: &'static str,
    pub goal: &'static str,
    /// The share of what went well, from 0 to 1. Nothing as long as there are too few observations.
    pub value: Option<f64>,
    pub observations: u32,
    /// The numbers behind the value, or what has to happen before there is one.
    pub measured: Vec<String>,
    /// The last thing that it did.
    pub last: Option<Acted>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct LeftOutView {
    /// `memories` or `skills`. A run is counted once for each of them that it could be left out of.
    pub name: &'static str,
    /// How often one was in a prompt.
    pub with: u32,
    pub with_well: u32,
    /// How many different runs that were.
    pub with_runs: u32,
    /// How often one was left out.
    pub without: u32,
    pub without_well: u32,
    pub without_runs: u32,
    /// By how much the share of what went well is higher with it, from -1 to 1. Nothing as long as there are too few.
    pub difference: Option<f64>,
    /// All of it in words.
    pub told: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Acted {
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    pub what: String,
    /// With the numbers that it went by.
    pub why: String,
    /// The change in the log, which can be undone. Nothing if nothing was changed.
    pub change: Option<i64>,
    /// You have undone it since.
    pub undone: bool,
    /// The name of the skill may come from a text from elsewhere.
    pub outside: bool,
    #[serde(skip)]
    pub area: Area,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct JudgeView {
    pub question: String,
    /// The question in a few words.
    pub label: String,
    /// The model.
    pub judge: String,
    /// It said yes to so many of those where yes is right. Examples can count for less than one.
    pub accepted: f64,
    pub good: f64,
    /// It said no to so many of those where no is right.
    pub caught: f64,
    pub bad: f64,
    /// Answers where it is known what is right.
    pub answers: u32,
    /// From which probability on its yes counts. Nothing if its likeliest answer does.
    pub threshold: Option<f64>,
    /// Its word counts about this question now.
    pub asked: bool,
}

#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
pub struct CasesView {
    pub count: u32,
    /// So many of them are kept apart, to measure a change by what nobody has seen who made it.
    pub sealed: u32,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct LastNight {
    /// Whether one has begun at all.
    pub begun: bool,
    /// Nothing while it goes on.
    #[serde(with = "time::serde::rfc3339::option")]
    pub ended_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub next_at: Option<OffsetDateTime>,
    /// How much was done of what. Nothing of a night before this was counted.
    pub done: Option<BTreeMap<String, u64>>,
}

impl LastNight {
    /// Such as `Messages deleted: 3`.
    pub fn lines(&self) -> Vec<String> {
        match &self.done {
            Some(done) if done.is_empty() && self.begun && self.ended_at.is_none() => Vec::new(),
            Some(done) if done.is_empty() => vec!["Nothing was old enough to be deleted.".to_owned()],
            Some(done) => done.iter().map(|(part, count)| format!("{}: {count}", in_words(part))).collect(),
            None if self.ended_at.is_some() => {
                vec!["What was deleted in the last night was not counted yet.".to_owned()]
            }
            None => Vec::new(),
        }
    }

    pub fn told(&self, timezone: &str) -> String {
        let time = |at| shown(at, timezone, "%Y-%m-%d %H:%M");
        let last = match self.ended_at {
            Some(at) => format!("The last one ended {}.", time(at)),
            None if self.begun => "The last one has begun and is not done yet.".to_owned(),
            None => "There was none yet.".to_owned(),
        };
        let next = self.next_at.map(|at| format!(" The next one begins {}.", time(at)));
        format!("{last}{}", next.unwrap_or_default())
    }
}

impl CasesView {
    pub fn told(self) -> String {
        match self {
            Self { count: 0, .. } => {
                "None yet. One is made of work that went well and that can be done again.".to_owned()
            }
            Self { count, sealed } => format!("{}, {sealed} of them sealed.", counted(count, "case")),
        }
    }
}

impl LeftOutView {
    fn of(kind: Learned, [with, without]: [Compared; 2]) -> Self {
        let (name, title, one) = match kind {
            Learned::Memories => ("memories", "Memories", "memory"),
            Learned::Skills => ("skills", "Skills", "skill"),
        };
        // Ten memories in the prompt of one run say little more than one.
        let is_enough = with.runs.min(without.runs) >= LEFT_OUT_FEWEST;
        let share = |of: Went| f64::from(of.well) / f64::from(of.all);
        let difference = is_enough.then(|| share(with.went) - share(without.went));
        let told = match difference {
            _ if with.runs + without.runs == 0 => format!("{title}: none could be left out in the last {DAYS} days."),
            None => format!(
                "{title}: too few to say, {} with a {one} and {} without one that was left out, of at least \
                 {LEFT_OUT_FEWEST} each.",
                counted(with.runs, "run"),
                counted(without.runs, "run")
            ),
            Some(difference) => {
                let points = (difference * 100.0).round();
                let better = match points {
                    0.0 => "no difference".to_owned(),
                    points if points > 0.0 => format!("{points:.0} points better with it"),
                    points => format!("{:.0} points worse with it", -points),
                };
                format!(
                    "{title}: {} of {} times that a {one} was in the prompt it went well, and {} of {} times that it was \
                     left out: {better}. These are {} and {} runs, each counted once for each {one}.",
                    with.went.well, with.went.all, without.went.well, without.went.all, with.runs, without.runs
                )
            }
        };
        let (with_runs, without_runs) = (with.runs, without.runs);
        let (with, without) = (with.went, without.went);
        Self {
            name,
            with: with.all,
            with_well: with.well,
            with_runs,
            without: without.all,
            without_well: without.well,
            without_runs,
            difference,
            told,
        }
    }
}

impl LoopView {
    /// Of a loop with a single share of what went well.
    fn of(of: Loop, went: Went, fewest: u32, what: [&str; 2], first: &str, last: Option<Acted>) -> Self {
        let Went { well, all } = went;
        let [one, well_done] = what;
        let is_enough = all >= fewest;
        let measured = match all {
            0 => format!("Nothing measured in the last {DAYS} days. {first}"),
            _ if is_enough => format!("{well} of {} {well_done}", counted(all, one)),
            _ => format!("Too few to say how good it is: {all} of at least {fewest}."),
        };
        let value = is_enough.then(|| f64::from(well) / f64::from(all));
        Self { value, observations: all, measured: vec![measured], last, ..Self::empty(of) }
    }

    fn empty(of: Loop) -> Self {
        let (name, title, goal) = match of {
            Loop::Memories => ("memories", "Memories", "Help more often than they mislead"),
            Loop::Sources => ("sources", "Sources of memories", "Save only where it makes answers better"),
            Loop::Skills => ("skills", "Skills", "Succeed more often than they fail"),
            Loop::Tasks => ("tasks", "Tasks", "Each run reaches its aim"),
            Loop::Judges => ("judges", "Judges", "Decide as you would"),
            Loop::Dreams => ("dreams", "Dreams", "Dream more of what turns out to be of use"),
        };
        Self { name, title, goal, value: None, observations: 0, measured: Vec::new(), last: None }
    }

    /// Such as `75%`.
    pub fn percent(&self) -> Option<String> {
        self.value.map(percent)
    }
}

fn percent(share: f64) -> String {
    format!("{:.0}%", share * 100.0)
}

impl JudgeView {
    /// From which probability on its yes counts.
    pub fn yes_from(&self) -> String {
        self.threshold.map_or_else(|| "–".to_owned(), percent)
    }

    /// How often it says yes where that is right, and no where that is.
    pub fn rates(&self) -> [String; 2] {
        [(self.accepted, self.good), (self.caught, self.bad)].map(|(right, all)| match all {
            0.0 => "–".to_owned(),
            all => format!("{} of {}", short(right), short(all)),
        })
    }
}

impl Service {
    /// What each loop is for, what it has measured and what it did last, with the judges, the cases and the night.
    pub async fn loops(&self, user: &User) -> Result<Loops, Error> {
        self.check_owner(user)?;
        let ServiceParts { store, settings, .. } = &*self.parts;
        let now = OffsetDateTime::now_utc();
        let since = now - Duration::days(DAYS.into());
        let memories = LoopView::of(
            Loop::Memories,
            store.uses_of_memories(since).await?,
            MEMORY_HARMS.fewest,
            ["use", "helped."],
            "It begins once an answer has relied on a memory and it is known how that went.",
            self.last_act(Loop::Memories).await?,
        );
        let skills = LoopView::of(
            Loop::Skills,
            store.runs_with_skills(since).await?,
            SKILL_FAILS.fewest,
            ["run", "with a skill went well."],
            "It begins once a run has read a skill and it is known how that went.",
            self.last_act(Loop::Skills).await?,
        );
        let tasks = LoopView::of(
            Loop::Tasks,
            store.runs_of_tasks(since).await?,
            TASK_MISSED_IN_A_ROW,
            ["run", "reached the aim."],
            "It begins once a worker of a task is done and was judged.",
            self.last_act(Loop::Tasks).await?,
        );
        let judges = LoopView::of(
            Loop::Judges,
            store.right_judges(since).await?,
            JUDGE_FEWEST,
            ["answer", "of judges were right."],
            "It begins once you rate an answer with /good or /bad, or mark a check.",
            self.last_act(Loop::Judges).await?,
        );
        let dreams = LoopView::of(
            Loop::Dreams,
            store.useful_dreams(since).await?,
            DREAM_JUDGED,
            ["dream", "turned out to be of use."],
            "It begins once two good answers at least 12 hours apart have relied on a dream, or none has for 28 days, or a prediction was checked often enough.",
            self.last_act(Loop::Dreams).await?,
        );
        let mut left_out = Vec::new();
        for kind in [Learned::Memories, Learned::Skills] {
            left_out.push(LeftOutView::of(kind, store.went_without(kind, since).await?));
        }
        let night = store.last_night().await?;
        let (count, sealed) = store.case_counts().await?;
        Ok(Loops {
            on: settings.evolution.enabled,
            days: DAYS,
            loops: vec![memories, self.sources().await?, skills, tasks, judges, dreams],
            left_out,
            judges: self.judges().await?,
            cases: CasesView { count, sealed },
            night: LastNight {
                begun: night.is_some(),
                ended_at: night.as_ref().and_then(|night| night.ended_at),
                next_at: settings.evolution.night.next(now, &settings.timezone),
                done: night.and_then(|night| night.done),
            },
            dreaming: self.dreaming(now).await?,
            timezone: settings.timezone.clone(),
        })
    }

    async fn sources(&self) -> Result<LoopView, Error> {
        let ServiceParts { store, settings, .. } = &*self.parts;
        let (mut measured, mut observations) = (Vec::new(), 0);
        for (source, name) in
            [(Source::Harvest, "Finished conversations"), (Source::Chat, "Chats"), (Source::Worker, "Workers")]
        {
            let Weighed { steps, since, with, without, .. } = store.source_since_look(source).await?;
            let [all_with, all_without] = [with, without].map(|counts| counts.good + counts.bad);
            // Whole numbers, because each run counts once.
            observations += (all_with + all_without) as u32;
            if all_with + all_without == 0.0 {
                continue;
            }
            let fewest = f64::from(SOURCE_FEWEST);
            let went = if all_with < fewest || all_without < fewest {
                format!(
                    "{name}: too few to say, {all_with} answers with something from there and {all_without} without"
                )
            } else {
                let (good, good_without) = (with.good, without.good);
                format!(
                    "{name}: {good} of {all_with} answers went well with it, {good_without} of {all_without} without"
                )
            };
            let steps = match steps {
                0 => String::new(),
                steps => format!(" It is {} stricter than at first.", counted(steps, "step")),
            };
            let when = since.map(|since| {
                let day = |at| shown(at, &settings.timezone, "%Y-%m-%d");
                format!(
                    " Counted since {}, looked at from {} on.",
                    day(since),
                    day(since + Duration::days(SOURCE_DAYS.into()))
                )
            });
            measured.push(format!("{went}.{}{steps}", when.unwrap_or_default()));
        }
        if measured.is_empty() {
            let first = if settings.decision.as_ref().is_some_and(|decision| decision.active) {
                "It begins once all from one source was left out of some answers."
            } else {
                "It needs a decision model, which app.decision in the configuration sets."
            };
            measured.push(format!("Nothing measured since the last look. {first}"));
        }
        let last = self.last_act(Loop::Sources).await?;
        Ok(LoopView { observations, measured, last, ..LoopView::empty(Loop::Sources) })
    }

    async fn last_act(&self, of: Loop) -> Result<Option<Acted>, Error> {
        let Some(row) = self.parts.store.last_act(of).await? else { return Ok(None) };
        let said = told(&row);
        Ok(Some(Acted {
            at: row.created_at,
            what: said.what,
            why: said.why,
            change: row.change,
            undone: row.is_undone,
            outside: row.is_outside,
            area: match of {
                Loop::Memories | Loop::Sources => Area::Memories,
                Loop::Skills => Area::Skills,
                Loop::Tasks => Area::Tasks,
                Loop::Judges => Area::Checks,
                // A dream that was retired is among the memories.
                Loop::Dreams if row.act == Act::Retire => Area::Memories,
                Loop::Dreams => Area::Dreams,
            },
        }))
    }

    /// Of the wordings that are asked now.
    async fn judges(&self) -> Result<Vec<JudgeView>, Error> {
        let ServiceParts { store, engine, decider, .. } = &*self.parts;
        let judging = engine.judging();
        let mut asked: BTreeMap<&str, (&str, Option<String>)> = BTreeMap::new();
        for question in Question::ALL {
            let judge = engine.judges().asked_now(question, &judging.backends).await;
            asked.insert(question.as_str(), (engine.judges().wording(question), judge));
        }
        for matter in Matter::ALL {
            asked.insert(matter.as_str(), (decider.wording(matter), decider.asked_now(matter).await));
        }
        let mut judges = Vec::new();
        for rate in store.judge_rates().await? {
            let Some((_, judge)) = asked.get(rate.question.as_str()).filter(|(wording, _)| *wording == rate.wording)
            else {
                continue;
            };
            judges.push(JudgeView {
                label: question_in_words(&rate.question).to_owned(),
                asked: judge.as_deref() == Some(&rate.judge),
                question: rate.question,
                judge: rate.judge,
                accepted: rate.good_accepted,
                good: rate.good,
                caught: rate.bad_caught,
                bad: rate.bad,
                answers: rate.answers,
                threshold: rate.threshold,
            });
        }
        judges.sort_by(|a, b| (&a.label, !a.asked, &a.judge).cmp(&(&b.label, !b.asked, &b.judge)));
        Ok(judges)
    }

    pub(super) async fn loops_command(&self, user: &User) -> Result<String, Error> {
        let loops = self.loops(user).await?;
        Ok(Listed { loops: &loops, timezone: &self.parts.settings.timezone }.to_string())
    }
}

/// As `/loops` answers.
struct Listed<'a> {
    loops: &'a Loops,
    timezone: &'a str,
}

impl fmt::Display for Listed<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { loops: Loops { on, loops, left_out, judges, cases, night, dreaming, .. }, timezone } = self;
        if !on {
            writeln!(f, "These loops are off in the configuration.")?;
        }
        for LoopView { title, goal, measured, last, .. } in loops {
            write!(f, "{title}: {goal}.\n{}\n", measured.join("\n"))?;
            if let Some(Acted { at, what, why, undone, .. }) = last {
                let undone = if *undone { " Undone since." } else { "" };
                writeln!(f, "Last, {}: {what} {why}{undone}", shown(*at, timezone, "%Y-%m-%d"))?;
            }
            f.write_char('\n')?;
        }
        writeln!(f, "Left out by chance, to compare:")?;
        for LeftOutView { told, .. } in left_out {
            writeln!(f, "{told}")?;
        }
        f.write_char('\n')?;
        let asked = judges.iter().filter(|judge| judge.asked).count();
        if asked > 0 {
            writeln!(f, "Questions with a measured judge: {asked}. The page /loops lists them.")?;
        }
        write!(f, "Cases: {}\nNight: {}", cases.told(), night.told(timezone))?;
        for line in night.lines() {
            write!(f, "\n{line}")?;
        }
        write!(f, "\n\nDreaming: {}", dreaming.told.join("\n"))
    }
}
