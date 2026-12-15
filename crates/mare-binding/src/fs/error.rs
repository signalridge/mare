//! Typed filesystem failure kinds propagated from error origin.

use std::fmt;
use std::io;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FsErrorKind {
    Denied,
    TooLarge,
    NotFound,
    AlreadyExists,
    NotText,
    Stale,
    IoFailed,
}

impl FsErrorKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Denied => "denied",
            Self::TooLarge => "too_large",
            Self::NotFound => "not_found",
            Self::AlreadyExists => "already_exists",
            Self::NotText => "not_text",
            Self::Stale => "stale",
            Self::IoFailed => "io_failed",
        }
    }
}

#[derive(Debug)]
pub struct FsFailure {
    pub kind: FsErrorKind,
    pub message: String,
    pub source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

pub type FsResult<T> = Result<T, FsFailure>;

impl FsFailure {
    pub fn new(kind: FsErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into(), source: None }
    }

    pub fn denied(message: impl Into<String>) -> Self {
        Self::new(FsErrorKind::Denied, message)
    }

    pub fn too_large(message: impl Into<String>) -> Self {
        Self::new(FsErrorKind::TooLarge, message)
    }

    pub fn not_text(message: impl Into<String>) -> Self {
        Self::new(FsErrorKind::NotText, message)
    }

    pub fn stale(message: impl Into<String>) -> Self {
        Self::new(FsErrorKind::Stale, message)
    }

    pub fn io_failed(message: impl Into<String>) -> Self {
        Self::new(FsErrorKind::IoFailed, message)
    }

    /// Attach operation and path context to OS filesystem failures (without `(os error N)` suffixes)
    /// while leaving sandbox denial and already-contextualized messages untouched.
    pub fn with_context(self, op: &str, path: &str) -> Self {
        if self.kind == FsErrorKind::Denied || self.message.starts_with("cannot ") {
            return self;
        }
        let clean = match self.message.rfind(" (os error ") {
            Some(idx) if self.message.ends_with(')') => &self.message[..idx],
            _ => &self.message,
        };
        let label = if path.is_empty() { "\"\"" } else { path };
        Self { kind: self.kind, message: format!("cannot {op} {label}: {clean}"), source: self.source }
    }

    /// Recover a typed `FsFailure` embedded in an `std::io::Error`, or classify the native OS
    /// error (`NotFound`, `AlreadyExists`, otherwise `IoFailed`; native `PermissionDenied` stays
    /// `IoFailed`).
    pub fn from_io(err: io::Error) -> Self {
        if err.get_ref().is_some_and(|inner| inner.is::<Self>()) {
            return *err
                .into_inner()
                .expect("checked inner FsFailure")
                .downcast::<Self>()
                .expect("checked FsFailure downcast");
        }
        if err.get_ref().is_some_and(|inner| inner.is::<mare_shared::errors::Coded>()) {
            let coded = err
                .into_inner()
                .expect("checked inner Coded")
                .downcast::<mare_shared::errors::Coded>()
                .expect("checked Coded downcast");
            let kind = if coded.code == "denied" { FsErrorKind::Denied } else { FsErrorKind::IoFailed };
            let message = coded.message.clone();
            return Self { kind, message, source: Some(coded) };
        }
        let kind = match err.kind() {
            io::ErrorKind::NotFound => FsErrorKind::NotFound,
            io::ErrorKind::AlreadyExists => FsErrorKind::AlreadyExists,
            _ => FsErrorKind::IoFailed,
        };
        let message = err.to_string();
        Self { kind, message, source: Some(Box::new(err)) }
    }

    /// Convert back to `std::io::Error` for `io::Result`-typed API boundaries while preserving
    /// either the original OS error or the typed `FsFailure` inner payload.
    pub fn into_io_error(mut self) -> io::Error {
        if matches!(self.kind, FsErrorKind::NotFound | FsErrorKind::AlreadyExists | FsErrorKind::IoFailed)
            && let Some(source) = self.source.take()
            && let Ok(io_err) = source.downcast::<io::Error>()
        {
            return *io_err;
        }
        let io_kind = match self.kind {
            FsErrorKind::Denied => io::ErrorKind::PermissionDenied,
            FsErrorKind::NotFound => io::ErrorKind::NotFound,
            FsErrorKind::AlreadyExists => io::ErrorKind::AlreadyExists,
            FsErrorKind::NotText => io::ErrorKind::InvalidData,
            FsErrorKind::Stale | FsErrorKind::TooLarge | FsErrorKind::IoFailed => io::ErrorKind::Other,
        };
        io::Error::new(io_kind, self)
    }
}

impl fmt::Display for FsFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for FsFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_deref().map(|e| e as &(dyn std::error::Error + 'static))
    }
}

impl From<io::Error> for FsFailure {
    fn from(err: io::Error) -> Self {
        Self::from_io(err)
    }
}
