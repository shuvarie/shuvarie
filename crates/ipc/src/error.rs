//! The error type shared by the front door, the lock and the control plane.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("ipc io: {0}")]
    Io(#[from] std::io::Error),
    #[error("ipc protocol: {0}")]
    Protocol(String),
    /// The control plane is JSON, so this is a client/server version mismatch or a
    /// bug — never a payload too large for the typed channels.
    #[error("ipc codec: {0}")]
    Codec(#[from] serde_json::Error),
    #[error("no server is running")]
    NoServer,
    /// A socket exists but `connect` was refused while the lock is held: the daemon
    /// is starting (or wedged), not gone. Retrying is the right response.
    #[error("the server is starting or not accepting connections")]
    Starting,
    #[error("{0}")]
    Config(String),
}

pub type Result<T> = std::result::Result<T, IpcError>;

impl From<shuvarie_config::ConfigError> for IpcError {
    fn from(err: shuvarie_config::ConfigError) -> Self {
        IpcError::Config(err.to_string())
    }
}
