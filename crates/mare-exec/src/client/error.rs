//! Why a call to an executor failed.

use crate::protocol::RpcError;

/// Failures of the environment itself, as opposed to the operation asked of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvCode {
    /// The launcher failed, or what it started did not complete the handshake.
    Offline,
    /// The launcher ran, but there is no mare to start on the other side (exit code 126 or 127).
    ExecutorMissing,
    /// The executor speaks another protocol major.
    ExecutorVersion,
    /// The connection dropped. A call that was in flight may or may not have taken effect.
    Lost,
    /// The handle was closed.
    Closed,
    /// The executor does not support the requested method (older executor).
    Unsupported,
}

impl EnvCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "ENV_OFFLINE",
            Self::ExecutorMissing => "ENV_EXECUTOR_MISSING",
            Self::ExecutorVersion => "ENV_EXECUTOR_VERSION",
            Self::Lost => "ENV_LOST",
            Self::Closed => "ENV_CLOSED",
            Self::Unsupported => "ENV_UNSUPPORTED",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ExecError {
    #[error("{message}")]
    Env { code: EnvCode, message: String },
    /// A file operation failed the way the local one does; `kind` is a `mare.FsErrorKind`.
    #[error("{message}")]
    Fs { kind: String, message: String },
    /// The executor refused or could not carry out the request. `code` is a sandbox code, if any.
    #[error("{message}")]
    Refused { code: Option<String>, message: String },
}

impl ExecError {
    pub(super) fn env(code: EnvCode, message: impl Into<String>) -> Self {
        Self::Env { code, message: message.into() }
    }

    pub(super) fn fs(kind: &str, message: impl Into<String>) -> Self {
        Self::Fs { kind: kind.into(), message: message.into() }
    }

    pub(super) fn refused(message: impl Into<String>) -> Self {
        Self::Refused { code: None, message: message.into() }
    }

    /// The machine-readable code: `ENV_*`, or the executor's sandbox code.
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Env { code, .. } => Some(code.as_str()),
            Self::Fs { .. } => None,
            Self::Refused { code, .. } => code.as_deref(),
        }
    }

    /// The `mare.FsErrorKind` of a failed file operation.
    pub fn kind(&self) -> Option<&str> {
        match self {
            Self::Fs { kind, .. } => Some(kind),
            _ => None,
        }
    }
}

impl From<RpcError> for ExecError {
    fn from(error: RpcError) -> Self {
        let RpcError { message, data, .. } = error;
        let data = data.unwrap_or_default();
        match data.kind {
            Some(kind) => Self::Fs { kind, message },
            None => Self::Refused { code: data.code, message },
        }
    }
}
