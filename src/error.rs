//! The ways a command can fail, each with its own exit status and message.

use std::fmt;

#[derive(Debug)]
pub enum Error {
    /// A problem with the options or the files given: shown as is, exit status 2.
    Usage(String),
    /// The server refused the request (`status` is its HTTP status) or couldn't be reached (`status` 0).
    Api {
        status: u16,
        message: String,
        retry_after: Option<u64>,
    },
    /// Anything else that stops the command (unreadable config, a file that vanished): exit status 1.
    Fatal(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn usage(message: impl Into<String>) -> Self {
        Error::Usage(message.into())
    }

    /// A network failure, or a wait that ran out: reported with `"kind": "network"`.
    pub fn network(message: impl Into<String>) -> Self {
        Error::Api {
            status: 0,
            message: message.into(),
            retry_after: None,
        }
    }

    pub fn fatal(message: impl Into<String>) -> Self {
        Error::Fatal(message.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Usage(m) | Error::Fatal(m) => f.write_str(m),
            Error::Api { message, .. } => f.write_str(message),
        }
    }
}
