use std::fmt;

/// Short, user-facing failure categories. Never carry protocol dumps, credentials,
/// clipboard payloads, or stack traces.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ErrorKind {
    #[error("Invalid host or port")]
    InvalidEndpoint,
    #[error("Connection refused")]
    ConnectionRefused,
    #[error("Timed out")]
    TimedOut,
    #[error("Host unreachable")]
    Unreachable,
    #[error("Login failed")]
    LoginFailed,
    #[error("High Performance unavailable")]
    HpsUnavailable,
    #[error("Authentication not supported")]
    UnsupportedAuth,
    #[error("Connection lost")]
    ConnectionLost,
    #[error("Protocol error")]
    Protocol,
    #[error("Cancelled")]
    Cancelled,
}

#[derive(Clone, Debug, thiserror::Error)]
pub struct Error {
    kind: ErrorKind,
    detail: Option<String>,
}

impl Error {
    pub fn new(kind: ErrorKind) -> Self {
        Self { kind, detail: None }
    }

    /// Creates an error with an internal developer-only detail string.
    /// `Display` for the user interface always emits the short `ErrorKind` label.
    pub fn with_detail(kind: ErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: Some(detail.into()),
        }
    }

    pub fn kind(&self) -> &ErrorKind {
        &self.kind
    }

    pub fn label(&self) -> &'static str {
        match self.kind {
            ErrorKind::InvalidEndpoint => "Invalid host or port",
            ErrorKind::ConnectionRefused => "Connection refused",
            ErrorKind::TimedOut => "Timed out",
            ErrorKind::Unreachable => "Host unreachable",
            ErrorKind::LoginFailed => "Login failed",
            ErrorKind::HpsUnavailable => "High Performance unavailable",
            ErrorKind::UnsupportedAuth => "Authentication not supported",
            ErrorKind::ConnectionLost => "Connection lost",
            ErrorKind::Protocol => "Protocol error",
            ErrorKind::Cancelled => "Cancelled",
        }
    }

    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl From<ErrorKind> for Error {
    fn from(kind: ErrorKind) -> Self {
        Self::new(kind)
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        use std::io::ErrorKind as Io;
        let kind = match err.kind() {
            Io::ConnectionRefused => ErrorKind::ConnectionRefused,
            Io::TimedOut | Io::WouldBlock => ErrorKind::TimedOut,
            Io::HostUnreachable | Io::NetworkUnreachable | Io::AddrNotAvailable => {
                ErrorKind::Unreachable
            }
            Io::UnexpectedEof
            | Io::ConnectionReset
            | Io::ConnectionAborted
            | Io::BrokenPipe
            | Io::NotConnected => ErrorKind::ConnectionLost,
            _ => ErrorKind::ConnectionLost,
        };
        Self::with_detail(kind, err.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;
