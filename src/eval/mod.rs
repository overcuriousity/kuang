//! `kuang eval`: how good the models are at what Kuang asks of them.

pub mod checks;
pub mod tasks;

use std::path::Path;
use std::time::Duration;

use clap::Subcommand;

use crate::error::Error;

#[derive(Subcommand)]
pub enum Command {
    /// Measure how well the judges answer the questions of the checks and those about what Kuang learns, and propose
    /// thresholds for the decision model.
    ///
    /// They are asked about the examples that come with Kuang and about the checks that you have marked. Only the
    /// questions of the checks have thresholds; without one, the likeliest answer of the decision model counts. A language
    /// model wrote and labelled those examples, not a person, so a threshold also needs 20 marks of your own for its
    /// question.
    Checks(checks::Options),
    /// Let the model do twenty-two small tasks from start to end, and count how often it gets them right.
    ///
    /// Each run has a server of its own in this process, with a new data directory in /var/tmp that is removed
    /// afterwards. Your own data directory is not opened, so your prompts and thresholds are not used and no decision
    /// model is asked. The commands of the model run in the sandbox as usual, but without network and without your
    /// app.sandbox.read_paths and write_paths, and there are no web tools. As always they can write to /tmp, which all
    /// runs share with the rest of the machine and which is not cleared. A call that needs your approval is declined; no
    /// task needs one.
    ///
    /// It says before it starts how many requests it sends at most, and --limit, --task and --repeat keep that small.
    ///
    /// Nine of the tasks are about memories and skills. Each run starts with only those that its task brings along, and
    /// none are made in the background. The tasks known_fact, known_time, one_of_many, save_fact, likes_afternoon,
    /// spare_hour and likes_paper need memory and are expected to fail with --memory off. The last three can also be done
    /// after nights of dreams, see --dreaming. If app.memory.embeddings is set, it is used. If it does not answer, words
    /// alone have to do, and the result says so.
    ///
    /// The tasks missing_file and impossible are judged by the words of the answer, and nobody can list all of them. So
    /// read their failures before you compare models by them.
    Tasks(tasks::Options),
}

pub async fn run(config: Option<&Path>, command: Command) -> Result<(), Error> {
    match command {
        Command::Checks(options) => checks::run(config, &options).await,
        Command::Tasks(options) => tasks::run(config, &options).await,
    }
}

fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

/// Of an even number, the mean of the two in the middle. Zero of none.
fn median(mut values: Vec<u64>) -> u64 {
    values.sort_unstable();
    let middle = |index: usize| values.get(index).copied().unwrap_or_default();
    middle(values.len().saturating_sub(1) / 2).midpoint(middle(values.len() / 2))
}
