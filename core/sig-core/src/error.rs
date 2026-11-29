/// The errors the core's calls return; the app shows their text to the user.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("storage: {message}")]
    Storage { message: String },
    /// Another Hush core already has this data directory open.
    #[error("the data is already open in another window or process")]
    AlreadyOpen,
    #[error("the core has stopped")]
    Closed,
    /// The action needs a linked device.
    #[error("not linked to a phone")]
    NotLinked,
    #[error("{message}")]
    InvalidInput { message: String },
    /// The server couldn't be reached or refused.
    #[error("{message}")]
    Network { message: String },
}

impl From<sqlx::Error> for CoreError {
    fn from(e: sqlx::Error) -> Self {
        Self::Storage { message: e.to_string() }
    }
}
