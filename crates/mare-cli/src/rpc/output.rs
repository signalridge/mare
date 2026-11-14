//! Opaque recovery handles bound to the active session; peers have no default access.
use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};

pub(super) enum OutputRequest {
    Spill(proto::OutputSpillParams),
    SpillBytes(Vec<u8>, Option<String>),
    Backends,
    ReadBytes(proto::OutputReadBytesParams),
    Read(proto::OutputReadParams),
    Release(proto::OutputReleaseParams),
}
pub(super) fn parse(method: &str, params: &Option<J>) -> Result<OutputRequest, String> {
    match method {
        methods::OUTPUT_BACKENDS => {
            params_req::<proto::EmptyParams>(params)?;
            Ok(OutputRequest::Backends)
        }
        methods::OUTPUT_SPILL => params_req(params).map(OutputRequest::Spill),
        methods::OUTPUT_SPILL_BYTES => {
            let p: proto::OutputSpillBytesParams = params_req(params)?;
            if p.data.len() > proto::MAX_OUTPUT_BASE64 {
                return Err("encoded output exceeds byte ceiling".into());
            }
            let data = STANDARD.decode(&p.data).map_err(|_| "invalid standard base64 output")?;
            if data.len() > proto::MAX_OUTPUT_BYTES {
                return Err("decoded output exceeds byte ceiling".into());
            }
            if STANDARD.encode(&data) != p.data {
                return Err("output must use canonical padded base64".into());
            }
            Ok(OutputRequest::SpillBytes(data, p.backend))
        }
        methods::OUTPUT_READ_BYTES => {
            let p: proto::OutputReadBytesParams = params_req(params)?;
            if p.limit.is_some_and(|n| n == 0 || n > proto::MAX_OUTPUT_BYTES) {
                return Err("byte limit must be 1..8388608".into());
            }
            Ok(OutputRequest::ReadBytes(p))
        }
        methods::OUTPUT_READ => {
            let p: proto::OutputReadParams = params_req(params)?;
            if p.offset == Some(0) || p.limit.is_some_and(|n| n == 0 || n > 2000) {
                return Err("offset must be >= 1 and limit must be 1..2000".into());
            }
            Ok(OutputRequest::Read(p))
        }
        methods::OUTPUT_RELEASE => params_req(params).map(OutputRequest::Release),
        _ => Err("unknown output operation".into()),
    }
}
fn backend_options(lua: &mlua::Lua, backend: Option<String>) -> Result<Table> {
    let opts = lua.create_table()?;
    opts.set("backend", backend)?;
    Ok(opts)
}
async fn storage_call(host: &Host, method: &str, args: impl mlua::IntoLuaMulti) -> Result<Table> {
    let result = host.call_service("output", method, args.into_lua_multi(host.lua())?).await?;
    match result.front() {
        Some(Value::Table(table)) => Ok(table.clone()),
        _ => anyhow::bail!("output backend returned a non-table result"),
    }
}
pub(super) async fn output(conn: &Rc<Conn>, request: OutputRequest) -> Result<J> {
    let host = &conn.host;
    let info = call_service(host, "session", "info", vec![]).await?;
    let owner = info.get("id").and_then(J::as_str).ok_or_else(|| anyhow::anyhow!("no active session"))?;
    let lua = host.lua();

    let result = match request {
        OutputRequest::Backends => call_service(host, "output", "list", vec![]).await?,
        OutputRequest::Spill(p) => {
            let value = storage_call(host, "save", (owner, p.content, backend_options(lua, p.backend)?)).await?;
            json!({"handle": value.get::<String>("handle")?, "size": value.get::<u64>("size")?})
        }
        OutputRequest::SpillBytes(bytes, backend) => {
            let value =
                storage_call(host, "save_bytes", (owner, lua.create_string(bytes)?, backend_options(lua, backend)?))
                    .await?;
            json!({"handle": value.get::<String>("handle")?, "size": value.get::<u64>("size")?})
        }
        OutputRequest::ReadBytes(p) => {
            let opts = lua.create_table()?;
            opts.set("cursor", p.cursor)?;
            opts.set("limit", p.limit)?;
            let value = storage_call(host, "read_bytes", (owner, p.handle, opts)).await?;
            let bytes: mlua::LuaString = value.get("bytes")?;
            json!({"data": STANDARD.encode(bytes.as_bytes()), "more": value.get::<bool>("more")?,
                "nextByte": value.get::<u64>("next_byte")?, "size": value.get::<u64>("size")?})
        }
        OutputRequest::Read(p) => {
            let opts = lua.create_table()?;
            opts.set("offset", p.offset)?;
            opts.set("limit", p.limit)?;
            opts.set("cursor", p.cursor)?;
            let value = storage_call(host, "read", (owner, p.handle, opts)).await?;
            json!({"content": value.get::<String>("content")?, "more": value.get::<bool>("more")?, "nextByte": value.get::<u64>("next_byte")?})
        }
        OutputRequest::Release(p) => {
            host.call_service("output", "remove", mlua::IntoLuaMulti::into_lua_multi((owner, p.handle), lua)?).await?;
            ok()
        }
    };
    let after = call_service(host, "session", "info", vec![]).await?;
    if after.get("id").and_then(J::as_str) != Some(owner) || after.get("generation") != info.get("generation") {
        anyhow::bail!("session changed during output operation");
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn binary_wire_rejects_bad_encoding_and_both_size_boundaries() {
        let parse_bytes = |data: String| parse(methods::OUTPUT_SPILL_BYTES, &Some(json!({"data": data})));
        assert!(parse_bytes("AP+JUE5H".into()).is_ok());
        for data in ["!", "AA", "AA=", "AA==\n", "AB=="] {
            assert!(parse_bytes(data.into()).is_err(), "{data:?}");
        }
        // These lengths produce the same base64 length: enforce the decoded ceiling too.
        assert!(parse_bytes(STANDARD.encode(vec![0; proto::MAX_OUTPUT_BYTES])).is_ok());
        assert!(parse_bytes(STANDARD.encode(vec![0; proto::MAX_OUTPUT_BYTES + 1])).is_err());
        assert!(parse_bytes("A".repeat(proto::MAX_OUTPUT_BASE64 + 1)).is_err());
        assert!(parse(methods::OUTPUT_READ_BYTES, &Some(json!({"handle":"x", "limit":0}))).is_err());
        assert!(parse(methods::OUTPUT_READ_BYTES, &Some(json!({"handle":"x", "limit":8388609}))).is_err());
        assert!(parse(methods::OUTPUT_READ_BYTES, &Some(json!({"handle":"x", "path":"/secret"}))).is_err());
    }
}
