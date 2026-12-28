//! `kuang eval`: how good the models are at what Kuang asks of them.

pub mod checks;

use std::path::Path;

use clap::Subcommand;

use crate::error::Error;

#[derive(Subcommand)]
pub enum Command {
    /// Measure how well the judges answer the questions of the checks, and propose thresholds for the decision model.
    ///
    /// They are asked about the examples that come with Kuang and about the checks that you have marked. A language
    /// model wrote and labelled those examples, not a person, so a threshold also needs 20 marks of your own for its
    /// question.
    Checks(checks::Options),
}

pub async fn run(config: Option<&Path>, command: Command) -> Result<(), Error> {
    match command {
        Command::Checks(options) => checks::run(config, &options).await,
    }
}
