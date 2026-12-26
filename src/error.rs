use oc_kit::OcError;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Config(String),
    #[error("The database failed: {0}.")]
    Database(#[from] sqlx::Error),
    #[error("This run has already ended.")]
    RunEnded,
    #[error("A run or step cannot be changed that way.")]
    Impossible,
    #[error("{0}")]
    Kit(#[from] OcError),
}

impl From<Error> for OcError {
    fn from(e: Error) -> Self {
        match e {
            Error::Config(m) => OcError::Config(m),
            Error::Database(e) => e.into(),
            e @ Error::RunEnded => OcError::Conflict(e.to_string()),
            e @ Error::Impossible => OcError::internal(e),
            Error::Kit(e) => e,
        }
    }
}
