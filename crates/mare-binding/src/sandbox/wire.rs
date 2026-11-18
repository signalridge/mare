//! Bounded, versioned JSON protocol shared only by the trusted runtime processes.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Capability {
    Function { id: usize },
    Table { entries: Vec<(String, Self)> },
    Value { value: Value },
}
#[derive(Serialize, Deserialize)]
pub(super) struct Start {
    pub version: u32,
    pub generation: u64,
    pub persistent: bool,
    pub code: String,
    pub timeout_ms: Option<u64>,
    pub memory_bytes: usize,
    pub max_bytes: usize,
    pub max_message_bytes: usize,
    pub max_output_bytes: usize,
    pub max_pending_calls: usize,
    pub max_instructions: u64,
    pub expose: Capability,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Response {
    Output {
        text: String,
    },
    Call {
        generation: u64,
        call_id: u64,
        id: usize,
        args: Vec<Value>,
    },
    Done {
        value: Option<Value>,
        error: Option<String>,
        #[serde(default)]
        terminated: bool,
    },
}
#[derive(Serialize, Deserialize)]
pub(super) struct Reply {
    pub call_id: u64,
    pub complete: bool,
    pub values: Vec<Value>,
    pub error: Option<String>,
}

pub(super) async fn write<T: Serialize>(
    out: &mut (impl AsyncWrite + Unpin),
    value: &T,
    max: usize,
) -> std::io::Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    if bytes.len() > max {
        return Err(std::io::Error::other("sandbox protocol byte limit exceeded"));
    }
    bytes.push(b'\n');
    out.write_all(&bytes).await?;
    out.flush().await
}
pub(super) async fn read<T: for<'de> Deserialize<'de>>(
    input: &mut (impl AsyncBufRead + Unpin),
    max: usize,
) -> std::io::Result<T> {
    let mut line = Vec::new();
    input.take((max + 1) as u64).read_until(b'\n', &mut line).await?;
    if line.len() > max || line.last() != Some(&b'\n') {
        return Err(std::io::Error::other("sandbox protocol EOF or byte limit exceeded"));
    }
    Ok(serde_json::from_slice(&line)?)
}

pub(super) fn output(text: &str, max: usize) -> mlua::Result<()> {
    use std::io::Write;
    let mut data = serde_json::to_vec(&Response::Output { text: text.to_string() }).map_err(mlua::Error::external)?;
    if data.len() > max {
        return Err(mlua::Error::runtime("sandbox output frame limit exceeded"));
    }
    data.push(b'\n');
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(&data).map_err(mlua::Error::external)?;
    stdout.flush().map_err(mlua::Error::external)
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum HostFrame {
    Start { request: Start },
    Reply { reply: Reply },
}
