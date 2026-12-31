//! Exec protocol v1: methods, parameters, results, notifications and limits.
//!
//! Request parameters refuse unknown fields. An executor that ignored a field it does not know
//! would run a command without the restriction the field asked for; results and notifications
//! ignore unknown fields, so a newer executor can add to them.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The protocol major. Both sides must have the same one; a compatible addition is a new method,
/// listed in [`TargetInfo::methods`].
pub const PROTOCOL: u32 = 1;

/// The longest message, newline excluded. A longer one ends the connection.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
/// The most bytes one `fs/read` returns.
pub const MAX_READ_BYTES: u64 = 1024 * 1024;
/// The most bytes one `fs/write` chunk sends.
pub const MAX_WRITE_BYTES: usize = 1024 * 1024;
/// The largest file the client reads or writes whole unless its caller names another limit.
pub const MAX_WHOLE_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// The largest directory `fs/list` returns; a larger one fails with `too_large`.
pub const MAX_LIST_ENTRIES: usize = 50_000;

pub const INITIALIZE: &str = "initialize";
pub const FS_STAT: &str = "fs/stat";
pub const FS_LIST: &str = "fs/list";
pub const FS_READ: &str = "fs/read";
pub const FS_READ_WINDOW: &str = "fs/read_window";
pub const FS_SNIFF: &str = "fs/sniff";
pub const FS_REALPATH: &str = "fs/realpath";
pub const FS_WRITE: &str = "fs/write";
pub const FS_MKDIR: &str = "fs/mkdir";
pub const FS_REMOVE: &str = "fs/remove";
pub const FS_RENAME: &str = "fs/rename";
pub const PROC_WHICH: &str = "proc/which";
pub const PROCESS_START: &str = "process/start";
pub const PROCESS_SIGNAL: &str = "process/signal";
pub const PROCESS_OUTPUT: &str = "process/output";
pub const PROCESS_EXITED: &str = "process/exited";
pub const PROCESS_CLOSED: &str = "process/closed";

/// The requests an executor of this version answers after `initialize`.
pub const METHODS: [&str; 13] = [
    FS_STAT,
    FS_LIST,
    FS_READ,
    FS_READ_WINDOW,
    FS_SNIFF,
    FS_REALPATH,
    FS_WRITE,
    FS_MKDIR,
    FS_REMOVE,
    FS_RENAME,
    PROC_WHICH,
    PROCESS_START,
    PROCESS_SIGNAL,
];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitializeParams {
    pub client_version: String,
    pub protocol: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InitializeResult {
    pub executor_version: String,
    pub protocol: u32,
    pub info: TargetInfo,
}

/// What the executor's machine is, sent once in the handshake.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TargetInfo {
    /// `linux`, `macos` or `windows`.
    pub os: String,
    pub arch: String,
    pub home: String,
    pub tmp_dir: String,
    pub path_class: PathClass,
    /// The shell commands run in; absent when the machine has none.
    pub shell: Option<ShellInfo>,
    pub executor_version: String,
    pub protocol: u32,
    pub methods: Vec<String>,
    /// The executor's own sandbox, in the shape of `mare.proc.sandbox.capabilities()`.
    pub sandbox: serde_json::Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathClass {
    Posix,
    Windows,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellInfo {
    pub path: String,
    pub kind: String,
}

/// `fs/sniff` and `fs/realpath`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathParams {
    pub path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatParams {
    pub path: String,
    /// Describe a symlink's target (the default) or the link itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow: Option<bool>,
}

/// The fields of `mare.fs.stat`; times are milliseconds since the epoch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stat {
    /// `dir`, `file` or `other`.
    pub kind: String,
    pub size: u64,
    pub mtime: f64,
    pub ctime: i64,
    /// Unix permission bits; absent on Windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nlink: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListParams {
    pub path: String,
    /// Fail when the directory cannot be read, instead of returning what could be read.
    #[serde(default)]
    pub strict: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ListResult {
    /// Sorted by name.
    pub entries: Vec<ListEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListEntry {
    pub name: String,
    /// `dir`, `file` or `other`.
    pub kind: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadParams {
    pub path: String,
    #[serde(default)]
    pub offset: u64,
    /// At most [`MAX_READ_BYTES`], which is also the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
}

/// One range of a file, with the size and modification time the file had after the read, so a
/// reader of several ranges can tell that the file changed between them.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadResult {
    #[serde(with = "base64_bytes")]
    pub data: Vec<u8>,
    pub size: u64,
    pub mtime_ns: i64,
}

/// The options of `mare.fs.read_window`; `offset` is the first line, counted from 1.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadWindowParams {
    pub path: String,
    pub offset: usize,
    pub limit: usize,
    pub max_line_bytes: usize,
    pub max_output_bytes: usize,
}

/// The fields of `mare.fs.read_window`'s result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadWindowResult {
    pub lines: Vec<String>,
    pub total: usize,
    pub size: u64,
    pub hash: String,
    pub truncated: bool,
    pub truncated_lines: Vec<usize>,
    pub encoding: String,
}

/// The fields of `mare.fs.sniff`'s result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SniffResult {
    pub binary: bool,
    pub kind: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RealpathResult {
    pub path: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteMode {
    #[default]
    Truncate,
    Append,
    Exclusive,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteParams {
    pub path: String,
    /// At most [`MAX_WRITE_BYTES`].
    #[serde(with = "base64_bytes")]
    pub data: Vec<u8>,
    #[serde(default)]
    pub mode: WriteMode,
    /// Unix permission bits applied when creating or replacing the file; ignored on Windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_mode: Option<u32>,
    /// Expected SHA-256 hex digest of an existing target before non-atomic `truncate`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_hash: Option<String>,
    /// Mark this file as a staged temporary file so the executor removes it if it exits before
    /// `fs/rename` or `fs/remove` consumes it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub temp: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MkdirParams {
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoveParams {
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
    /// Refuse to remove symlinks or hard-linked regular files (checked right before unlink).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refuse_links: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenameParams {
    pub from: String,
    pub to: String,
    /// Optional SHA-256 hex digest of the existing `to` file checked right before rename.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_hash: Option<String>,
    /// Publish without clobbering an existing `to` (atomic hard-link + unlink of `from`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub create_new: bool,
    /// Refuse to overwrite a symlink (or reparse point on Windows) at `to`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_follow: bool,
    /// Refuse to overwrite a symlink or hard-linked regular file at `to` (for `/rewind`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refuse_links: bool,
    /// Optional Unix permission bits to apply to `from` before publishing onto `to`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_mode: Option<u32>,
    /// When `file_mode` is unset, copy an existing regular `to`'s mode bits to `from`, or apply
    /// the process default mode (`0o666 & !umask`) when creating a new file (for staged temps).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub preserve_mode: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WhichParams {
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WhichResult {
    pub path: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartParams {
    /// Chosen by the client; unique among the connection's processes.
    pub id: String,
    pub argv: Vec<String>,
    pub cwd: String,
    /// Added to the executor's own scrubbed environment. The client's environment is never sent.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub stdin: Stdin,
    #[serde(default)]
    pub tty: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stdin {
    /// The process reads end-of-file at once.
    #[default]
    Null,
    Pipe,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalParams {
    pub id: String,
    pub signal: Signal,
}

/// Sent to every process of the group, also after its first process exited.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Signal {
    Interrupt,
    Terminate,
    Kill,
}

/// The answer of a request that returns nothing.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct Empty {}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OutputNote {
    pub id: String,
    /// Counts this process's output notifications, both streams together, from 0.
    pub seq: u64,
    pub stream: Stream,
    /// Raw bytes: a character may be split between two notifications.
    #[serde(with = "base64_bytes")]
    pub data: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stream {
    Stdout,
    Stderr,
}

/// The process exited; what it started may still run and write.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExitedNote {
    pub id: String,
    /// Absent when a signal ended the process.
    pub code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
}

/// The process exited and both of its output streams ended: nothing more comes for this id.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClosedNote {
    pub id: String,
}

/// JSON-RPC's own codes, and one for a request the executor understood but could not carry out.
pub mod code {
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const FAILED: i64 = -32000;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<ErrorData>,
}

/// What kind of failure it was, in the vocabulary of the local API it stands for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorData {
    /// A `mare.FsErrorKind`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// A sandbox code (`SANDBOX_UNAVAILABLE`, `SANDBOX_INSUFFICIENT`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), data: None }
    }

    pub fn fs(kind: &str, message: impl Into<String>) -> Self {
        let data = ErrorData { kind: Some(kind.into()), code: None };
        Self { code: code::FAILED, message: message.into(), data: Some(data) }
    }
}

mod base64_bytes {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize as _, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(bytes))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        STANDARD.decode(String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}
