use oc_kit::OcError;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Config(String),
    #[error("The database failed: {0}.")]
    Database(#[from] sqlx::Error),
    #[error("{0}")]
    Kit(#[from] OcError),
}

impl From<Error> for OcError {
    fn from(e: Error) -> Self {
        match e {
            Error::Config(m) => OcError::Config(m),
            Error::Database(e) => e.into(),
            Error::Kit(e) => e,
        }
    }
}
