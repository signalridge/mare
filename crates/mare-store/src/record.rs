//! The fields of session records interpreted by the host. Unknown fields are retained.

use mare_protocol::session_records::Message;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The closed set of record types interpreted by the host. Other types are opaque.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreRecordType {
    Session,
    Message,
    ToolState,
    State,
    Name,
    Label,
    Archive,
    Compaction,
    Custom,
}

impl CoreRecordType {
    pub fn of(value: &Value) -> Option<Self> {
        match value.get("type")?.as_str()? {
            "session" => Some(Self::Session),
            "message" => Some(Self::Message),
            "tool_state" => Some(Self::ToolState),
            "state" => Some(Self::State),
            "name" => Some(Self::Name),
            "label" => Some(Self::Label),
            "archive" => Some(Self::Archive),
            "compaction" => Some(Self::Compaction),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

macro_rules! record {
    ($name:ident { $($field:ident: $ty:ty),* $(,)? }) => {
        #[derive(Clone, Debug, Default, Serialize, Deserialize)]
        pub struct $name {
            $(#[serde(default, skip_serializing_if = "Option::is_none")]
            pub $field: Option<$ty>,)*
            #[serde(flatten)]
            pub extra: Map<String, Value>,
        }
    };
}

record!(SessionHeader {
    id: Value,
    version: i64,
    cwd: String,
    created: Value,
    parent_session: String,
    run_id: String,
    label: String,
});
record!(MessageRecord { id: Value, timestamp: Value, message: Message });
record!(ToolState { state: String, call_id: String });
record!(State { state: String });
record!(Name { name: String });
record!(Label { target: Value, label: String });
record!(Archive { archived: bool, timestamp: Value });
record!(Compaction { id: String, first_kept: String });
record!(Custom { kind: String, data: Value });
record!(RunEndData { session_id: String, run_id: String, leaf: String });

impl ToolState {
    pub fn is_started_for(&self, id: &str) -> bool {
        self.state.as_deref() == Some("started") && self.call_id.as_deref() == Some(id)
    }
}

impl State {
    pub fn is_closed(&self) -> bool {
        self.state.as_deref() == Some("closed")
    }
}

impl Custom {
    pub fn is_run_end(&self) -> bool {
        self.kind.as_deref() == Some("agent/run-end")
    }
}

/// An ID may be carried by an open record type as well as by a core record.
pub fn entry_id(value: &Value) -> Option<&str> {
    #[derive(Deserialize)]
    struct Id<'a> {
        id: Option<&'a str>,
    }
    Id::deserialize(value).ok()?.id
}

/// Tagged records used by readers. The original JSON values remain the persistence format.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Record {
    Session(SessionHeader),
    Message(Box<MessageRecord>),
    ToolState(ToolState),
    State(State),
    Name(Name),
    Label(Label),
    Archive(Archive),
    Compaction(Compaction),
    Custom(Custom),
}

/// Enabled always in debug/test builds, and in release when `MARE_VALIDATE_RECORDS=1`
/// (measured ~32–35% overhead on a 1 MiB message append, above the 5% always-on threshold).
pub(crate) fn validation_enabled() -> bool {
    cfg!(any(debug_assertions, test)) || std::env::var_os("MARE_VALIDATE_RECORDS").is_some_and(|v| v == "1")
}

/// Parse the same fields used by readers before any bytes in a batch are written.
pub(crate) fn validate(value: &Value) -> Result<(), String> {
    fn fields<'a, T: Deserialize<'a>>(value: &'a Value) -> Result<(), String> {
        serde_path_to_error::deserialize::<_, T>(value)
            .map(|_| ())
            .map_err(|error| format!("{}: {}", error.path(), error.inner()))
    }

    let Some(kind) = CoreRecordType::of(value) else { return Ok(()) };
    match kind {
        CoreRecordType::Session => fields::<SessionHeader>(value),
        CoreRecordType::Message => fields::<MessageRecord>(value),
        CoreRecordType::ToolState => fields::<ToolState>(value),
        CoreRecordType::State => fields::<State>(value),
        CoreRecordType::Name => fields::<Name>(value),
        CoreRecordType::Label => fields::<Label>(value),
        CoreRecordType::Archive => fields::<Archive>(value),
        CoreRecordType::Compaction => fields::<Compaction>(value),
        // All other custom record kinds are owned by plugins and stay opaque.
        CoreRecordType::Custom if value.get("kind").and_then(Value::as_str) == Some("agent/run-end") => {
            let data = value.get("data").ok_or_else(|| "data: missing field".to_string())?;
            fields::<RunEndData>(data).map_err(|error| format!("data.{error}"))
        }
        CoreRecordType::Custom => Ok(()),
    }
}
