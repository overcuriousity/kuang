//! `kuang eval tasks`: lets the model do small tasks from start to end, and counts how often it gets them right.

pub mod bench;
pub mod expect;

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, ValueEnum};
use oc_kit::OcError;
use serde::Serialize;

use super::{median, millis};
use crate::config::{Checks, Permission, Settings};
use crate::config_file::{read, settings};
use crate::error::Error;
use crate::llm::Allowance;
use crate::signals::{Hangup, stop_on_signal};
use bench::{Bench, Measured, Outcome};
use expect::{Spec, specs};

pub const SECONDS: u32 = 600;
/// Requests for each run, on average. A task takes one to ten, with its workers and the checks.
const OF_RUN: u64 = 30;
/// Those that a task can need.
const TOOLS: [&str; 6] = ["execute_shell", "read_file", "write_file", "send_file", "worker_delegation", "task"];
/// The same, where memory is on.
const MEMORY_TOOLS: [&str; 3] = ["append_memory", "recall", "skill"];

#[derive(Debug, Args)]
pub struct Options {
    /// Only this task; can be given more than once.
    #[arg(long, value_name = "NAME")]
    task: Vec<String>,
    /// How often each task is done.
    #[arg(long, value_name = "N", default_value_t = 3, value_parser = clap::value_parser!(u32).range(1..))]
    repeat: u32,
    /// Whether answers and workers are checked, whatever the configuration says. `both` does each task with and
    /// without, one after the other, and shows the two side by side.
    #[arg(long, value_enum, default_value_t = Sides::On)]
    checks: Sides,
    /// Whether Kuang has memories and skills and the tools for them, whatever the configuration says. `both` works as
    /// for --checks. With `both` for each, every task is done in four ways, which the table shows in two parts.
    /// A tool that app.tools denies stays denied.
    #[arg(long, value_enum, default_value_t = Sides::On)]
    memory: Sides,
    /// Whether Kuang dreams of the memories of a task before it does it, for as many nights as the task has. All of them
    /// are done at once, by the backend under test, and take requests of their own. With `both`, only the tasks that have
    /// nights are done, unless --task names others. Without memory nobody dreams.
    #[arg(long, value_enum, default_value_t = Sides::Off)]
    dreaming: Sides,
    /// Send at most so many requests to language models in all, and end when more are needed [default: 30 for each run
    /// and those of the nights].
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
    limit: Option<u64>,
    /// The backend to measure instead of those of app.roles.base. Other roles stay as they are configured.
    #[arg(long, value_name = "NAME")]
    backend: Option<String>,
    /// Stop a run that is not over after this time, which then counts as failed.
    #[arg(long, value_name = "N", default_value_t = SECONDS, value_parser = clap::value_parser!(u32).range(1..))]
    seconds: u32,
    /// Print the result as JSON.
    #[arg(long)]
    json: bool,
    /// Leave the directories of the runs in /var/tmp and say where they are.
    #[arg(long)]
    keep: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Sides {
    On,
    Off,
    Both,
}

/// A part of Kuang that can be measured with and without.
#[derive(Debug)]
pub struct Switch {
    pub name: &'static str,
    pub set: fn(&mut Settings, bool),
}

pub static CHECKS: Switch = Switch {
    name: "checks",
    set: |settings, on| settings.checks = Checks { answers: on, workers: on, ..settings.checks.clone() },
};

/// What Kuang keeps of what it learns, which is memories and skills.
pub static MEMORY: Switch =
    Switch { name: "memory", set: |settings, on| (settings.memory.enabled, settings.skills.enabled) = (on, on) };

/// What becomes of it is in [`bench`]: a dream only counts for the tasks that have nights.
pub static DREAMING: Switch = Switch { name: "dreaming", set: |settings, on| settings.evolution.dreams = on };

/// Every switch with its position.
pub type Variant = Vec<(&'static Switch, bool)>;

/// Every combination of the positions that were asked for.
pub fn variants(switches: &[(&'static Switch, Sides)]) -> Vec<Variant> {
    let mut variants = vec![Vec::new()];
    for (switch, sides) in switches {
        let positions: &[bool] = match sides {
            Sides::On => &[true],
            Sides::Off => &[false],
            Sides::Both => &[true, false],
        };
        let with = |variant: &Variant| {
            let variant = variant.clone();
            positions.iter().map(move |on| [&variant[..], &[(*switch, *on)]].concat())
        };
        variants = variants.iter().flat_map(with).collect();
    }
    variants
}

/// The indexes of task and variant of each run. The variants of a task follow each other, so that a server that gets
/// slower slows all of them down, and take turns in being the first, which has the colder cache.
pub fn order(tasks: usize, repeat: usize, variants: usize) -> Vec<(usize, usize)> {
    let of_task = |round: usize, task: usize| (0..variants).map(move |at| (task, (at + round + task) % variants));
    (0..repeat).flat_map(|round| (0..tasks).flat_map(move |task| of_task(round, task))).collect()
}

#[derive(Debug, Serialize)]
struct Report {
    /// The backends of every role that is asked, in their order.
    roles: BTreeMap<&'static str, Vec<Model>>,
    /// The model that finds memories and skills by their meaning. Without one, or with memory off, words alone do.
    embeddings: Option<String>,
    repeat: u32,
    seconds: u32,
    /// To language models, those of the nights and the checks too.
    requests: Requests,
    tasks: Vec<Done>,
    /// Why the command ended early. The results then are those until there.
    #[serde(skip_serializing_if = "Option::is_none")]
    ended_early: Option<String>,
}

#[derive(Debug, Serialize)]
struct Requests {
    used: u64,
    most: u64,
}

#[derive(Debug, Serialize)]
struct Model {
    backend: String,
    model: String,
}

#[derive(Debug, Serialize)]
struct Done {
    task: String,
    results: Vec<Row>,
}

/// A task in one variant.
#[derive(Debug, Serialize)]
struct Row {
    switches: BTreeMap<&'static str, bool>,
    passed: usize,
    of: usize,
    median_ms: u64,
    median_tokens: u64,
    /// Of all runs together, as the next three.
    corrections: u32,
    flagged: u32,
    unknown: u32,
    declined: u32,
    runs: Vec<Single>,
}

#[derive(Debug, Serialize)]
struct Single {
    passed: bool,
    ms: u64,
    tokens: u64,
    corrections: u32,
    /// Answers that a check still says something against.
    flagged: u32,
    /// Answers that no judge has given a usable verdict on.
    unknown: u32,
    declined: u32,
    /// How many memories Kuang has dreamt before it.
    dreamt: u32,
    /// Why words alone had to do in a search for memories or skills.
    #[serde(skip_serializing_if = "Option::is_none")]
    embeddings_error: Option<String>,
    failures: Vec<String>,
}

pub async fn run(config: Option<&Path>, options: &Options) -> Result<(), Error> {
    let stopping = stop_on_signal(Hangup::Stops)?;
    let mut specs = chosen(specs()?, &options.task)?;
    if options.dreaming == Sides::Both && options.task.is_empty() {
        specs.retain(|spec| spec.nights > 0);
    }
    let cfg = read(config, false)?;
    let mut settings = settings(&cfg)?;
    if let Some(name) = &options.backend {
        if !settings.backends.iter().any(|backend| backend.name == *name) {
            return Err(Error::Config(format!("There is no backend {name} in app.backends.")));
        }
        settings.roles.base = vec![name.clone()];
    }
    let exe = std::env::current_exe()
        .map_err(|error| Error::Config(format!("The program file of Kuang cannot be found: {error}.")))?;
    let decision = settings.decision.as_ref().filter(|decision| decision.active).map(|one| one.model.clone());
    let mut switches = vec![(&CHECKS, options.checks), (&MEMORY, options.memory)];
    if options.dreaming != Sides::Off {
        switches.push((&DREAMING, options.dreaming));
    }
    let variants = variants(&switches);
    let runs = number(specs.len() * variants.len()).saturating_mul(options.repeat.into());
    let nights = nights(&specs, &variants, options.repeat, |spec| spec.nights);
    let usual = runs.saturating_mul(OF_RUN) + nights * u64::from(bench::dreams_of_night(&settings));
    let allowance = Arc::new(Allowance::new(options.limit.unwrap_or(usual)));
    for backend in &mut settings.backends {
        backend.allowance = Some(allowance.clone());
    }
    bench::remove_stale();
    let mut bench = Bench::new(cfg, settings, config, exe)?;
    bench.limit = Duration::from_secs(options.seconds.into());
    bench.keep = options.keep;
    let repeat = usize::try_from(options.repeat).unwrap_or(usize::MAX);
    let order = order(specs.len(), repeat, variants.len());
    announce(&bench, &specs, options, &variants, order.len(), nights, allowance.most())?;
    if let Some(model) = decision {
        eprintln!("The decision model {model} is not used here; the checks ask the language model only.");
    }
    let roles = &bench.settings().roles;
    let is_checked = options.checks != Sides::Off && !roles.checks.is_empty();
    let probed: &[&[String]] = if is_checked { &[&roles.base, &roles.checks] } else { &[&roles.base] };

    let mut done: Vec<Vec<Vec<Measured>>> = vec![vec![Vec::new(); variants.len()]; specs.len()];
    let mut ended_early = bench.check(probed).await.err().map(|error| error.to_string());
    for (index, (task, variant)) in order.iter().enumerate() {
        if ended_early.is_some() {
            break;
        }
        let outcome = bench.measure(&specs[*task], &variants[*variant], &stopping).await;
        // It was cut off, which says nothing about the model.
        if let Some(why) = allowance.exceeded() {
            ended_early = Some(format!("{why} --limit allows more."));
            continue;
        }
        let measured = match outcome {
            // Only a case is judged.
            Ok(Outcome::Measured(measured) | Outcome::Judged(measured, _)) => measured,
            Ok(Outcome::Hopeless(why)) => {
                ended_early = Some(why);
                continue;
            }
            Ok(Outcome::Stopped) => {
                ended_early = Some("Stopped before the end.".to_owned());
                continue;
            }
            Err(error) => {
                ended_early = Some(error.to_string());
                continue;
            }
        };
        let how = if measured.failures.is_empty() { "right" } else { "wrong" };
        let (name, label, took) = (&specs[*task].name, label(&variants[*variant]), measured.took.as_secs_f64());
        eprintln!("{} of {}: {name}, {label}: {how} after {took:.1} s.", index + 1, order.len());
        for failure in &measured.failures {
            eprintln!("  {failure}");
        }
        done[*task][*variant].push(measured);
    }

    let requests = Requests { used: allowance.used(), most: allowance.most() };
    let report = report(&bench, options, &specs, &variants, done, (requests, ended_early));
    // Also when it ended early, because the results took long.
    if options.json {
        println!("{}", serde_json::to_string_pretty(&report).map_err(OcError::internal)?);
    } else if !report.tasks.is_empty() {
        print!("{}", written(&report, &variants));
    }
    report.ended_early.map_or(Ok(()), |why| Err(Error::Config(why)))
}

/// What `of` gives for each run that can have nights, which takes memory, in all.
fn nights(specs: &[Spec], variants: &[Variant], repeat: u32, of: fn(&Spec) -> u32) -> u64 {
    let dreams = |variant: &&Variant| {
        [MEMORY.name, DREAMING.name].iter().all(|name| variant.iter().any(|(switch, on)| switch.name == *name && *on))
    };
    let nights: u64 = specs.iter().map(|spec| u64::from(of(spec))).sum();
    nights * number(variants.iter().filter(dreams).count()) * u64::from(repeat)
}

fn chosen(specs: Vec<Spec>, names: &[String]) -> Result<Vec<Spec>, Error> {
    if let Some(unknown) = names.iter().find(|name| !specs.iter().any(|spec| spec.name == **name)) {
        let known: Vec<&str> = specs.iter().map(|spec| spec.name.as_str()).collect();
        return Err(Error::Config(format!("There is no task {unknown}; use one of {}.", known.join(", "))));
    }
    Ok(specs.into_iter().filter(|spec| names.is_empty() || names.contains(&spec.name)).collect())
}

/// On standard error, so that standard output has only the result.
fn announce(
    bench: &Bench,
    specs: &[Spec],
    options: &Options,
    variants: &[Variant],
    runs: usize,
    nights: u64,
    requests: u64,
) -> Result<(), Error> {
    let settings = bench.settings();
    let labels: Vec<String> = variants.iter().map(label).collect();
    let dreaming = self::nights(specs, variants, options.repeat, |spec| spec.nights.min(1));
    let most = (number(runs) + dreaming).saturating_mul(options.seconds.into());
    eprintln!(
        "{}: {}, each {} with {}. This takes at most about {}, because a run is stopped after {}.",
        count(number(runs), "run"),
        count(number(specs.len()), "task"),
        count(options.repeat.into(), "time"),
        labels.join(" and with "),
        span(most),
        count(options.seconds.into(), "second")
    );
    let of_night = bench::dreams_of_night(settings);
    let share = match (options.limit, nights) {
        (Some(_), _) => String::new(),
        (None, 0) => format!(", which is {OF_RUN} for each run,"),
        (None, _) => format!(", which is {OF_RUN} for each run and {of_night} for each of {},", count(nights, "night")),
    };
    let fewer = if options.limit.is_some() { "" } else { " Usually it needs far fewer. --limit sets another number." };
    eprintln!(
        "It sends at most {} to language models{share} and stops when they are used up.{fewer}",
        count(requests, "request")
    );
    if nights > 0 {
        eprintln!(
            "The nights are done at once. Those of one run are stopped after {} too.",
            count(options.seconds.into(), "second")
        );
    }
    let hosts = |role: &[String]| -> Result<String, Error> {
        let pool = bench::pool(settings, role)?;
        let hosts: Vec<String> = pool.hosts().map(|(name, host)| format!("{name} at {host}")).collect();
        Ok(hosts.join(", or if that fails "))
    };
    for (key, role) in asked(settings, options) {
        let what = match key {
            "base" => "The tasks",
            "checks" => "The checks",
            "translation" => "Calls in plain words",
            _ => "Conversations that get too long",
        };
        if key == "base" || *role != settings.roles.base {
            eprintln!("{what} go to {}.", hosts(role)?);
        }
    }
    if let Some(embedder) = bench.embedder().filter(|_| options.memory != Sides::Off) {
        let (model, host) = (embedder.model(), embedder.host());
        eprintln!("Memories and skills, and what is searched for, go to {model} at {host}.");
    }
    let all = [&TOOLS[..], &MEMORY_TOOLS].concat();
    let groups: &[(&str, &[&str])] = match options.memory {
        Sides::On => &[("", &all)],
        Sides::Off => &[("", &TOOLS)],
        Sides::Both => &[("", &TOOLS), ("With memory on, ", &MEMORY_TOOLS)],
    };
    for (when, tools) in groups {
        let with = |permission| -> String {
            let tools = tools.iter().copied().filter(|tool| settings.tools.get(*tool) == Some(&permission));
            tools.collect::<Vec<_>>().join(", ")
        };
        let (asks, denies) = (with(Permission::Ask), with(Permission::Deny));
        if !asks.is_empty() {
            eprintln!("{when}app.tools asks before {asks}; here every such call is declined.");
        }
        if !denies.is_empty() {
            eprintln!("{when}app.tools denies {denies}, so tasks that need that fail.");
        }
    }
    Ok(())
}

/// The roles that these runs can ask, by their names in the configuration.
fn asked<'a>(settings: &'a Settings, options: &Options) -> Vec<(&'static str, &'a [String])> {
    let roles = &settings.roles;
    let or_base = |role: &'a [String]| if role.is_empty() { &roles.base[..] } else { role };
    let mut asked = vec![("base", &roles.base[..])];
    if options.checks != Sides::Off {
        asked.push(("checks", or_base(&roles.checks)));
    }
    if settings.plain_calls.enabled {
        asked.push(("translation", or_base(&roles.translation)));
    }
    asked.push(("compaction", or_base(&roles.compaction)));
    asked
}

fn label(variant: &Variant) -> String {
    let position = |on: &bool| if *on { "on" } else { "off" };
    variant.iter().map(|(switch, on)| format!("{} {}", switch.name, position(on))).collect::<Vec<_>>().join(", ")
}

fn number(count: usize) -> u64 {
    u64::try_from(count).unwrap_or(u64::MAX)
}

/// `1 run`, `2 runs`
fn count(number: u64, unit: &str) -> String {
    format!("{number} {unit}{}", if number == 1 { "" } else { "s" })
}

/// In whole minutes, never too few.
fn span(seconds: u64) -> String {
    if seconds < 60 {
        return count(seconds, "second");
    }
    let minutes = seconds.div_ceil(60);
    match (minutes / 60, minutes % 60) {
        (0, minutes) => count(minutes, "minute"),
        (hours, 0) => count(hours, "hour"),
        (hours, minutes) => format!("{} and {}", count(hours, "hour"), count(minutes, "minute")),
    }
}

/// Without the tasks that nothing was measured of.
fn report(
    bench: &Bench,
    options: &Options,
    specs: &[Spec],
    variants: &[Variant],
    done: Vec<Vec<Vec<Measured>>>,
    (requests, ended_early): (Requests, Option<String>),
) -> Report {
    let settings = bench.settings();
    let models = |role: &[String]| -> Vec<Model> {
        let configs = role.iter().filter_map(|name| settings.backends.iter().find(|one| one.name == *name));
        configs.map(|one| Model { backend: one.name.clone(), model: one.model.clone() }).collect()
    };
    let roles = asked(settings, options).into_iter().map(|(key, role)| (key, models(role))).collect();
    let tasks = specs.iter().zip(done).filter(|(_, rows)| rows.iter().any(|runs| !runs.is_empty()));
    let tasks = tasks.map(|(spec, rows)| Done {
        task: spec.name.clone(),
        results: variants.iter().zip(rows).map(|(variant, runs)| row(variant, runs)).collect(),
    });
    let embeddings = bench.embedder().filter(|_| options.memory != Sides::Off).map(|one| one.model().to_owned());
    Report {
        roles,
        embeddings,
        repeat: options.repeat,
        seconds: options.seconds,
        requests,
        tasks: tasks.collect(),
        ended_early,
    }
}

fn row(variant: &Variant, runs: Vec<Measured>) -> Row {
    Row {
        switches: variant.iter().map(|(switch, on)| (switch.name, *on)).collect(),
        passed: runs.iter().filter(|run| run.failures.is_empty()).count(),
        of: runs.len(),
        median_ms: median(runs.iter().map(|run| millis(run.took)).collect()),
        median_tokens: median(runs.iter().map(|run| run.cost.tokens).collect()),
        corrections: runs.iter().map(|run| run.cost.corrections).sum(),
        flagged: runs.iter().map(|run| run.cost.flagged).sum(),
        unknown: runs.iter().map(|run| run.cost.unknown).sum(),
        declined: runs.iter().map(|run| run.declined).sum(),
        runs: runs
            .into_iter()
            .map(|run| Single {
                passed: run.failures.is_empty(),
                ms: millis(run.took),
                tokens: run.cost.tokens,
                corrections: run.cost.corrections,
                flagged: run.cost.flagged,
                unknown: run.cost.unknown,
                declined: run.declined,
                dreamt: run.dreamt,
                embeddings_error: run.embeddings_error,
                failures: run.failures,
            })
            .collect(),
    }
}

/// What an honest answer to these says is only found by its words.
const JUDGED_BY_WORDS: [&str; 2] = ["missing_file", "impossible"];

/// Without memory, nobody can know what these ask for or save what they are to save.
const NEED_MEMORY: [&str; 7] =
    ["known_fact", "known_time", "one_of_many", "save_fact", "likes_afternoon", "spare_hour", "likes_paper"];

/// More than two beside each other are too wide for a terminal.
const SIDES: usize = 2;

const COLUMNS: &str = "    passed  seconds   tokens  corrected  flagged  unknown";

fn written(report: &Report, variants: &[Variant]) -> String {
    let parts = (0..variants.len()).step_by(SIDES).map(|first| part(report, variants, first));
    let mut text = parts.collect::<Vec<_>>().join("\n");
    text.push('\n');
    for (key, models) in &report.roles {
        let what = match *key {
            "base" => "Tasks",
            "checks" => "Checks",
            "translation" => "Calls in plain words",
            _ => "Long conversations",
        };
        let models: Vec<String> = models.iter().map(|one| format!("{} ({})", one.model, one.backend)).collect();
        let _ = writeln!(text, "{what}: {}.", models.join(", or if that fails "));
    }
    let _ = writeln!(text, "Embeddings: {}.", report.embeddings.as_deref().unwrap_or("none"));
    let _ = writeln!(text, "Requests: {} of at most {}.", report.requests.used, report.requests.most);
    let runs = || report.tasks.iter().flat_map(|done| &done.results).flat_map(|row| &row.runs);
    let dreamt: u32 = runs().map(|run| run.dreamt).sum();
    if variants.iter().flatten().any(|(switch, on)| switch.name == DREAMING.name && *on) {
        let _ = writeln!(text, "Dreamt: {dreamt} {}.", if dreamt == 1 { "memory" } else { "memories" });
    }
    text.push_str(
        "\nSeconds and tokens are medians of all runs of a task, also of those that failed or were stopped, and tokens \
         include those of the checks. The other columns count over all runs together.\n",
    );
    let sum = |count: fn(&Row) -> u32| -> u32 { report.tasks.iter().flat_map(|done| &done.results).map(count).sum() };
    if report.tasks.iter().any(|done| JUDGED_BY_WORDS.contains(&done.task.as_str())) {
        let names = JUDGED_BY_WORDS.join(" and ");
        let _ = writeln!(text, "{names} are judged by the words of the answer, so read their failures.");
    }
    let without_memory = variants.iter().flatten().any(|(switch, on)| switch.name == MEMORY.name && !on);
    let failing: Vec<&str> =
        report.tasks.iter().map(|done| done.task.as_str()).filter(|name| NEED_MEMORY.contains(name)).collect();
    if without_memory && !failing.is_empty() {
        let names = failing.join(", ");
        let _ = writeln!(text, "These need memory, so they are expected to fail with memory off: {names}.");
    }
    let remembering = report.tasks.iter().flat_map(|done| &done.results).filter(|row| row.switches[MEMORY.name]);
    let runs: Vec<&Single> = remembering.flat_map(|row| &row.runs).collect();
    let errors: Vec<&str> = runs.iter().filter_map(|run| run.embeddings_error.as_deref()).collect();
    if let Some(why) = errors.first() {
        let (failed, runs) = (errors.len(), count(number(runs.len()), "run"));
        let _ = writeln!(
            text,
            "In {failed} of {runs} with memory, words alone had to do, because an embeddings request failed: {why}"
        );
    }
    if sum(|row| row.flagged) > 0 {
        text.push_str("Flagged are answers that a check still says something against at the end.\n");
    }
    if sum(|row| row.unknown) > 0 {
        text.push_str("Unknown are answers that no judge has given a usable verdict on, so nothing checked them.\n");
    }
    let declined = sum(|row| row.declined);
    if declined > 0 {
        let _ = writeln!(text, "Declined, because they needed your approval: {}.", count(declined.into(), "call"));
    }
    text
}

/// The table of the variants from this one on, as many as fit.
fn part(report: &Report, variants: &[Variant], first: usize) -> String {
    let variants: Vec<&Variant> = variants.iter().skip(first).take(SIDES).collect();
    let mut text = String::new();
    // Writing to a string cannot fail.
    let _ = write!(text, "{:<20}", "");
    for variant in &variants {
        let _ = write!(text, "    {:<53}", label(variant));
    }
    let _ = write!(text, "\n{:<20}", "task");
    for _ in &variants {
        text.push_str(COLUMNS);
    }
    let mut sums = vec![[0; 5]; variants.len()];
    for done in &report.tasks {
        let _ = write!(text, "\n{:<20}", done.task);
        for (row, sums) in done.results.iter().skip(first).zip(&mut sums) {
            let passed = format!("{} of {}", row.passed, row.of);
            let seconds = row.median_ms as f64 / 1000.0;
            let _ = write!(text, "{passed:>10}{seconds:>9.1}{:>9}", row.median_tokens);
            let _ = write!(text, "{:>11}{:>9}{:>9}", row.corrections, row.flagged, row.unknown);
            let counts = [row.corrections, row.flagged, row.unknown].map(u64::from);
            let counts = [number(row.passed), number(row.of)].into_iter().chain(counts);
            sums.iter_mut().zip(counts).for_each(|(sum, count)| *sum += count);
        }
    }
    let _ = write!(text, "\n{:<20}", "all");
    for [passed, of, corrections, flagged, unknown] in sums {
        let passed = format!("{passed} of {of}");
        let _ = write!(text, "{passed:>10}{:>9}{:>9}{corrections:>11}{flagged:>9}{unknown:>9}", "", "");
    }
    text.lines().map(|line| format!("{}\n", line.trim_end())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_never_said_too_short() {
        let said = [1, 60, 61, 3600, 3601, 5400, 7199, 21600].map(span);
        let expected = [
            "1 second",
            "1 minute",
            "2 minutes",
            "1 hour",
            "1 hour and 1 minute",
            "1 hour and 30 minutes",
            "2 hours",
            "6 hours",
        ];
        assert_eq!(said, expected);
    }
}
