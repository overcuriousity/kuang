//! `kuang eval tasks`: lets the model do small tasks from start to end, and counts how often it gets them right.

pub mod bench;
pub mod expect;

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::Path;
use std::time::Duration;

use clap::{Args, ValueEnum};
use oc_kit::OcError;
use serde::Serialize;

use super::median;
use crate::config::{Checks, Permission, Settings};
use crate::config_file::{read, settings};
use crate::error::Error;
use crate::signals::stop_on_signal;
use bench::{Bench, Measured, Outcome};
use expect::{Spec, specs};

pub const SECONDS: u32 = 600;
/// Those that a task can need.
const TOOLS: [&str; 5] = ["execute_shell", "read_file", "write_file", "worker_delegation", "task"];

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

pub static CHECKS: Switch =
    Switch { name: "checks", set: |settings, on| settings.checks = Checks { answers: on, workers: on } };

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
    models: Vec<Model>,
    repeat: u32,
    seconds: u32,
    tasks: Vec<Done>,
    /// Why the command ended early. The results then are those until there.
    #[serde(skip_serializing_if = "Option::is_none")]
    ended_early: Option<String>,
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
    /// Of all runs together, as the next one.
    corrections: u32,
    declined: u32,
    runs: Vec<Single>,
}

#[derive(Debug, Serialize)]
struct Single {
    passed: bool,
    ms: u64,
    tokens: u64,
    corrections: u32,
    declined: u32,
    failures: Vec<String>,
}

pub async fn run(config: Option<&Path>, options: &Options) -> Result<(), Error> {
    let stopping = stop_on_signal()?;
    let specs = chosen(specs()?, &options.task)?;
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
    let mut bench = Bench::new(cfg, settings, config, exe)?;
    bench.limit = Duration::from_secs(options.seconds.into());
    bench.keep = options.keep;
    let variants = variants(&[(&CHECKS, options.checks)]);
    let repeat = usize::try_from(options.repeat).unwrap_or(usize::MAX);
    let order = order(specs.len(), repeat, variants.len());
    announce(&bench, &specs, options, &variants, order.len())?;
    let roles = &bench.settings().roles;
    let is_checked = options.checks != Sides::Off && !roles.checks.is_empty();
    let asked: &[&[String]] = if is_checked { &[&roles.base, &roles.checks] } else { &[&roles.base] };
    bench.check(asked).await?;

    let mut done: Vec<Vec<Vec<Measured>>> = vec![vec![Vec::new(); variants.len()]; specs.len()];
    let mut ended_early = None;
    for (index, (task, variant)) in order.iter().enumerate() {
        let measured = match bench.measure(&specs[*task], &variants[*variant], &stopping).await {
            Ok(Outcome::Measured(measured)) => measured,
            Ok(Outcome::Hopeless(why)) => {
                ended_early = Some(why);
                break;
            }
            Ok(Outcome::Stopped) => {
                ended_early = Some("Stopped before the end.".to_owned());
                break;
            }
            Err(error) => {
                ended_early = Some(error.to_string());
                break;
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

    let report = report(&bench, options, &specs, &variants, done, ended_early);
    // Also when it ended early, because the results took long.
    if !report.tasks.is_empty() {
        if options.json {
            println!("{}", serde_json::to_string_pretty(&report).map_err(OcError::internal)?);
        } else {
            print!("{}", written(&report, &variants));
        }
    }
    report.ended_early.map_or(Ok(()), |why| Err(Error::Config(why)))
}

fn chosen(specs: Vec<Spec>, names: &[String]) -> Result<Vec<Spec>, Error> {
    if let Some(unknown) = names.iter().find(|name| !specs.iter().any(|spec| spec.name == **name)) {
        let known: Vec<&str> = specs.iter().map(|spec| spec.name.as_str()).collect();
        return Err(Error::Config(format!("There is no task {unknown}; use one of {}.", known.join(", "))));
    }
    Ok(specs.into_iter().filter(|spec| names.is_empty() || names.contains(&spec.name)).collect())
}

/// On standard error, so that standard output has only the result.
fn announce(bench: &Bench, specs: &[Spec], options: &Options, variants: &[Variant], runs: usize) -> Result<(), Error> {
    let settings = bench.settings();
    let labels: Vec<String> = variants.iter().map(label).collect();
    let number = |count: usize| u64::try_from(count).unwrap_or(u64::MAX);
    let most = number(runs).saturating_mul(options.seconds.into());
    eprintln!(
        "{}: {}, each {} with {}. This takes at most {}, because a run is stopped after {}.",
        count(number(runs), "run"),
        count(number(specs.len()), "task"),
        count(options.repeat.into(), "time"),
        labels.join(" and with "),
        span(most),
        count(options.seconds.into(), "second")
    );
    let hosts = |role: &[String]| -> Result<String, Error> {
        let pool = bench::pool(settings, role)?;
        let hosts: Vec<String> = pool.hosts().map(|(name, host)| format!("{name} at {host}")).collect();
        Ok(hosts.join(", or if that fails "))
    };
    let roles = &settings.roles;
    eprintln!("The tasks go to {}.", hosts(&roles.base)?);
    let plain = settings.plain_calls.enabled;
    for (what, role, is_used) in [
        ("The checks", &roles.checks, options.checks != Sides::Off),
        ("Calls in plain words", &roles.translation, plain),
        ("Conversations that get too long", &roles.compaction, true),
    ] {
        if is_used && !role.is_empty() {
            eprintln!("{what} go to {}.", hosts(role)?);
        }
    }
    let with = |permission| -> Vec<&str> {
        TOOLS.into_iter().filter(|tool| settings.tools.get(*tool) == Some(&permission)).collect()
    };
    let (asks, denies) = (with(Permission::Ask), with(Permission::Deny));
    if !asks.is_empty() {
        eprintln!("app.tools asks before {}; here every such call is declined.", asks.join(", "));
    }
    if !denies.is_empty() {
        eprintln!("app.tools denies {}, so tasks that need that fail.", denies.join(", "));
    }
    Ok(())
}

fn label(variant: &Variant) -> String {
    let position = |on: &bool| if *on { "on" } else { "off" };
    variant.iter().map(|(switch, on)| format!("{} {}", switch.name, position(on))).collect::<Vec<_>>().join(", ")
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
    ended_early: Option<String>,
) -> Report {
    let settings = bench.settings();
    let models = settings.roles.base.iter().filter_map(|name| settings.backends.iter().find(|one| one.name == *name));
    let models = models.map(|one| Model { backend: one.name.clone(), model: one.model.clone() }).collect();
    let tasks = specs.iter().zip(done).filter(|(_, rows)| rows.iter().any(|runs| !runs.is_empty()));
    let tasks = tasks.map(|(spec, rows)| Done {
        task: spec.name.clone(),
        results: variants.iter().zip(rows).map(|(variant, runs)| row(variant, runs)).collect(),
    });
    Report { models, repeat: options.repeat, seconds: options.seconds, tasks: tasks.collect(), ended_early }
}

fn row(variant: &Variant, runs: Vec<Measured>) -> Row {
    let ms = |time: Duration| u64::try_from(time.as_millis()).unwrap_or(u64::MAX);
    Row {
        switches: variant.iter().map(|(switch, on)| (switch.name, *on)).collect(),
        passed: runs.iter().filter(|run| run.failures.is_empty()).count(),
        of: runs.len(),
        median_ms: median(runs.iter().map(|run| ms(run.took)).collect()),
        median_tokens: median(runs.iter().map(|run| run.cost.tokens).collect()),
        corrections: runs.iter().map(|run| run.cost.corrections).sum(),
        declined: runs.iter().map(|run| run.declined).sum(),
        runs: runs
            .into_iter()
            .map(|run| Single {
                passed: run.failures.is_empty(),
                ms: ms(run.took),
                tokens: run.cost.tokens,
                corrections: run.cost.corrections,
                declined: run.declined,
                failures: run.failures,
            })
            .collect(),
    }
}

const COLUMNS: &str = "    passed  seconds   tokens  corrected";

fn written(report: &Report, variants: &[Variant]) -> String {
    let mut text = String::new();
    // Writing to a string cannot fail.
    let _ = write!(text, "{:<20}", "");
    for variant in variants {
        let _ = write!(text, "    {:<35}", label(variant));
    }
    let _ = write!(text, "\n{:<20}", "task");
    for _ in variants {
        text.push_str(COLUMNS);
    }
    let mut sums = vec![(0, 0, 0); variants.len()];
    for done in &report.tasks {
        let _ = write!(text, "\n{:<20}", done.task);
        for (row, sum) in done.results.iter().zip(&mut sums) {
            let passed = format!("{} of {}", row.passed, row.of);
            let seconds = row.median_ms as f64 / 1000.0;
            let _ = write!(text, "{passed:>10}{seconds:>9.1}{:>9}{:>11}", row.median_tokens, row.corrections);
            *sum = (sum.0 + row.passed, sum.1 + row.of, sum.2 + row.corrections);
        }
    }
    let _ = write!(text, "\n{:<20}", "all");
    for (passed, of, corrections) in sums {
        let _ = write!(text, "{:>10}{:>9}{:>9}{corrections:>11}", format!("{passed} of {of}"), "", "");
    }
    let lines: String = text.lines().map(|line| format!("{}\n", line.trim_end())).collect();
    let mut text = lines;
    text.push_str("\nSeconds and tokens are the median of a task's runs, corrections those of all runs together.\n");
    let declined: u32 = report.tasks.iter().flat_map(|done| &done.results).map(|row| row.declined).sum();
    if declined > 0 {
        let _ = writeln!(text, "Declined, because they needed your approval: {}.", count(declined.into(), "call"));
    }
    text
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
