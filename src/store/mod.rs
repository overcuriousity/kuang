//! All SQL lives here. Each change is saved before the engine acts on it.

mod clean_files;
mod messages;
mod runs;
mod settle;
mod threads;
mod turns;
mod types;
mod workers;

use sqlx::{Sqlite, SqlitePool, Transaction};

pub(crate) use messages::answer;
pub(crate) use runs::STOPPED_WHILE_RUNNING;
pub use settle::*;
pub use types::*;
pub(crate) use workers::DEEPEST;
pub use workers::*;

use crate::error::Error;

#[derive(Debug, Clone)]
pub struct Store {
    pool: SqlitePool,
}

impl Store {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// A deferred transaction that reads and then writes fails at once when another writer got in between.
    async fn write(&self) -> Result<Transaction<'static, Sqlite>, Error> {
        Ok(self.pool.begin_with("BEGIN IMMEDIATE").await?)
    }
}
