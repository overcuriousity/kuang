use oc_kit::OcError;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Config(String),
    #[error("The database could not be used. Check that the data directory is writable and has free space.")]
    Database(sqlx::Error),
    #[error("This run has already ended.")]
    RunEnded,
    #[error("A run or step cannot be changed that way.")]
    Impossible,
    /// The state of a task does not allow what was asked for.
    #[error("{0}")]
    TaskState(String),
    #[error("{sentence}")]
    Sandbox {
        sentence: String,
        /// The operation may have begun, and so may have changed something.
        started: bool,
    },
    /// A server that is asked for something, such as the one for embeddings, has not given it. The whole sentence.
    #[error("{0}")]
    Endpoint(String),
    #[error("{0}")]
    Kit(#[from] OcError),
}

impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        tracing::error!(detail = %e, "database error");
        Self::Database(e)
    }
}

impl From<Error> for OcError {
    fn from(e: Error) -> Self {
        match e {
            Error::Config(m) => OcError::Config(m),
            Error::Database(e) => e.into(),
            e @ Error::RunEnded => OcError::Conflict(e.to_string()),
            Error::TaskState(m) => OcError::Conflict(m),
            e @ (Error::Impossible | Error::Sandbox { .. } | Error::Endpoint(_)) => OcError::internal(e),
            Error::Kit(e) => e,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_database_error_says_what_to_do_without_the_raw_text() {
        let error = Error::from(sqlx::Error::Protocol("disk I/O error".into()));
        let sentence = "The database could not be used. Check that the data directory is writable and has free space.";
        assert_eq!(error.to_string(), sentence);
    }
}
