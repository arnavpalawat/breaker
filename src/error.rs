//! The one error type every module returns. Messages are for people and agents: say what
//! failed and, where possible, the command that fixes it.

use std::fmt;

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    /// A `git` invocation exited non-zero.
    Git {
        args: String,
        status: i32,
        stderr: String,
    },
    /// GitHub answered with a non-success status.
    Http {
        status: u16,
        message: String,
    },
    /// The network call itself failed (DNS, TLS, timeout).
    Network(String),
    Json(serde_json::Error),
    /// No usable GitHub credential; the message names the fix.
    Auth(String),
    /// A file or value didn't parse. `what` names the file or field.
    Parse {
        what: String,
        message: String,
    },
    /// Someone else got there first (claim lost, push rejected, file changed).
    Conflict(String),
    NotFound(String),
    /// Wrong command-line usage; printed with the usage line.
    Usage(String),
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Git {
                args,
                status,
                stderr,
            } => {
                write!(f, "git {args} failed ({status})")?;
                if !stderr.trim().is_empty() {
                    write!(f, ": {}", stderr.trim())?;
                }
                Ok(())
            }
            Error::Http { status, message } => write!(f, "GitHub returned {status}: {message}"),
            Error::Network(m) => write!(f, "network error: {m}"),
            Error::Json(e) => write!(f, "invalid JSON: {e}"),
            Error::Auth(m) => write!(f, "{m}"),
            Error::Parse { what, message } => write!(f, "{what}: {message}"),
            Error::Conflict(m) | Error::NotFound(m) | Error::Usage(m) | Error::Other(m) => {
                write!(f, "{m}")
            }
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Json(e)
    }
}

impl Error {
    pub fn parse(what: impl Into<String>, message: impl Into<String>) -> Self {
        Error::Parse {
            what: what.into(),
            message: message.into(),
        }
    }
}
