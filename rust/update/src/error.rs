//! Error type shared by the update subsystem.

/// A user-facing update failure. Messages never contain secrets, profile
/// contents or signing-key material.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct UpdateError(pub String);

impl UpdateError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl From<std::io::Error> for UpdateError {
    fn from(err: std::io::Error) -> Self {
        Self(format!("I/O error: {err}"))
    }
}

pub type Result<T> = std::result::Result<T, UpdateError>;
