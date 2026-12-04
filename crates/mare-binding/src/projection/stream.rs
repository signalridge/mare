//! Independent bounded literal projection. Retain max(value UTF-8 length)-1 bytes so no
//! incomplete known value can start in the emitted prefix. Never operates on encoded JSON.
use super::{Registry, State, error, state};
use mare_shared::lua::reg;
use mare_shared::wire_projection::{WireByteStream, hook as wire_hook};
use mlua::{Lua, Table, UserData, UserDataMethods};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::io::AsyncWriteExt;

pub(super) struct ByteStream {
    registry: Arc<Mutex<Registry>>,
    has_entries: Option<Arc<AtomicBool>>,
    pending: Vec<u8>,
}

impl ByteStream {
    pub(super) fn new(registry: Arc<Mutex<Registry>>) -> Self {
        Self { registry, has_entries: None, pending: Vec::new() }
    }

    pub(super) fn with_active_flag(registry: Arc<Mutex<Registry>>, has_entries: Arc<AtomicBool>) -> Self {
        Self { registry, has_entries: Some(has_entries), pending: Vec::new() }
    }

    fn try_snapshot_if_nonempty(&self) -> Result<Option<Registry>, ()> {
        if self.has_entries.as_ref().is_some_and(|flag| !flag.load(Ordering::Acquire)) {
            return Ok(None);
        }
        let guard = self.registry.lock().map_err(|_| ())?;
        Ok((!guard.entries.is_empty()).then(|| guard.clone()))
    }

    fn try_take(&mut self, finish: bool) -> Result<Vec<u8>, ()> {
        let snapshot = match self.try_snapshot_if_nonempty() {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => return Ok(std::mem::take(&mut self.pending)),
            Err(()) => {
                self.pending.clear();
                return Err(());
            }
        };
        let longest = snapshot.entries.iter().map(|e| e.value.len()).max().unwrap_or(1);
        let raw_limit =
            if finish { self.pending.len() } else { self.pending.len().saturating_sub(longest.saturating_sub(1)) };
        let mut pos = 0usize;
        let mut consumed = 0usize;
        let mut out = Vec::new();
        for chunk in self.pending.utf8_chunks() {
            if pos >= raw_limit {
                break;
            }
            let valid = chunk.valid();
            let invalid = chunk.invalid();
            if !valid.is_empty() {
                let valid_end = pos + valid.len();
                if valid_end > raw_limit {
                    let local_cut = valid.floor_char_boundary(raw_limit - pos);
                    let (projected, used) = snapshot.project_prefix(valid, local_cut);
                    out.extend_from_slice(projected.as_bytes());
                    consumed = pos + used;
                    break;
                }
                let (projected, used) = snapshot.project_prefix(valid, valid.len());
                out.extend_from_slice(projected.as_bytes());
                consumed = pos + used;
            }
            let pos_inv = pos + valid.len();
            if !invalid.is_empty() {
                let at_end = pos_inv + invalid.len() == self.pending.len();
                let truncated_utf8 =
                    !finish && at_end && std::str::from_utf8(invalid).is_err_and(|e| e.error_len().is_none());
                if truncated_utf8 || pos_inv >= raw_limit {
                    break;
                }
                out.extend_from_slice(invalid);
                consumed = pos_inv + invalid.len();
            }
            pos = pos_inv + invalid.len();
        }
        self.pending.drain(..consumed);
        Ok(out)
    }

    pub(super) fn try_push(&mut self, chunk: &[u8]) -> Result<Vec<u8>, ()> {
        self.pending.extend_from_slice(chunk);
        self.try_take(false)
    }

    pub(super) fn try_finish(&mut self) -> Result<Vec<u8>, ()> {
        self.try_take(true)
    }
}

impl mare_shared::wire_projection::ByteStreamProjector for ByteStream {
    fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.try_push(chunk).expect("projection registry unavailable")
    }

    fn finish(&mut self) -> Vec<u8> {
        self.try_finish().expect("projection registry unavailable")
    }
}

enum SpillProjector {
    Stream(ByteStream),
    Wire(WireByteStream),
}

/// Async spill-file writer routed through streaming projection bound to the VM's registry.
/// Suppresses raw unprojected writes if projection fails.
pub(crate) struct SpillWriter {
    file: tokio::fs::File,
    projector: Option<SpillProjector>,
    failed: bool,
    io_failed: bool,
}

impl SpillWriter {
    pub(crate) fn new(lua: &Lua, file: std::fs::File) -> Self {
        let projector = if let Some(state) = lua.app_data_ref::<State>() {
            Some(SpillProjector::Stream(ByteStream::with_active_flag(Arc::clone(&state.0), Arc::clone(&state.2))))
        } else {
            wire_hook(lua).map(|h| SpillProjector::Wire(WireByteStream::new(Some(h))))
        };
        Self { file: tokio::fs::File::from_std(file), projector, failed: false, io_failed: false }
    }

    pub fn had_error(&self) -> bool {
        self.failed || self.io_failed
    }

    pub(crate) async fn write(&mut self, chunk: &[u8]) {
        if self.failed || self.io_failed || chunk.is_empty() {
            return;
        }
        let projected = match &mut self.projector {
            Some(SpillProjector::Stream(stream)) => match stream.try_push(chunk) {
                Ok(bytes) => bytes,
                Err(()) => {
                    self.failed = true;
                    return;
                }
            },
            Some(SpillProjector::Wire(wire)) => wire.push(chunk),
            None => chunk.to_vec(),
        };
        if !projected.is_empty() && self.file.write_all(&projected).await.is_err() {
            self.io_failed = true;
        }
    }

    pub(crate) async fn finish(&mut self) {
        if !self.failed
            && !self.io_failed
            && let Some(projector) = &mut self.projector
        {
            let tail = match projector {
                SpillProjector::Stream(stream) => match stream.try_finish() {
                    Ok(bytes) => bytes,
                    Err(()) => {
                        self.failed = true;
                        Vec::new()
                    }
                },
                SpillProjector::Wire(wire) => wire.finish(),
            };
            if !self.failed && !tail.is_empty() && self.file.write_all(&tail).await.is_err() {
                self.io_failed = true;
            }
        }
        if self.file.flush().await.is_err() {
            self.io_failed = true;
        }
    }
}

pub(super) struct Stream {
    state: State,
    snapshot: Registry,
    pending: String,
    longest: usize,
    finished: bool,
}
impl Stream {
    fn new(state: State) -> mlua::Result<Self> {
        let snapshot = state.0.lock().map_err(|_| error("projection registry unavailable"))?.clone();
        let longest = snapshot.entries.iter().map(|e| e.value.len()).max().unwrap_or(1);
        Ok(Self { state, snapshot, pending: String::new(), longest, finished: false })
    }
    fn take(&mut self, finish: bool) -> mlua::Result<String> {
        if self.state.0.lock().map_err(|_| error("projection registry unavailable"))?.revision != self.snapshot.revision
        {
            self.pending.clear();
            self.finished = true;
            return Err(error("PROJECTION_CHANGED: registrations changed during streaming"));
        }
        let cut = self.pending.floor_char_boundary(if finish {
            self.pending.len()
        } else {
            self.pending.len().saturating_sub(self.longest.saturating_sub(1))
        });
        let (out, consumed) = self.snapshot.project_prefix(&self.pending, cut);
        self.pending.drain(..consumed);
        Ok(out)
    }
    fn push(&mut self, chunk: String) -> mlua::Result<String> {
        if self.finished {
            return Err(error("PROJECTION_CLOSED: stream already closed"));
        }
        self.pending.push_str(&chunk);
        self.take(false)
    }
    fn finish(&mut self) -> mlua::Result<String> {
        if self.finished {
            return Ok(String::new());
        }
        let out = self.take(true)?;
        self.finished = true;
        Ok(out)
    }
}
impl UserData for Stream {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        reg::sync_method_mut(m, "mare.ProjectionStream", "push", |_, this, chunk: String| this.push(chunk));
        reg::sync_method_mut(m, "mare.ProjectionStream", "finish", |_, this, ()| this.finish());
        reg::sync_method_mut(m, "mare.ProjectionStream", "close", |_, this, ()| {
            this.pending.clear();
            this.finished = true;
            Ok(())
        });
    }
}
pub(super) fn install(lua: &Lua, api: &Table) -> mlua::Result<()> {
    reg::set_sync_fn(lua, api, "mare.projection", "stream", |lua, ()| Stream::new(state(lua)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_utf8_boundary_matches_whole_projection_and_stays_bounded() {
        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        super::super::install(&lua, &mare).unwrap();
        lua.globals().set("mare", mare).unwrap();
        lua.load(
            "keep=mare.projection.register('FAKE_秘密_secret');other=mare.projection.register('FAKE_秘密_secret_long')",
        )
        .exec()
        .unwrap();
        let state = state(&lua);
        let input = "long harmless prefix FAKE_秘密_secret_long / FAKE_秘密_secret / trailing text";
        let expected = state.0.lock().unwrap().project(input);
        for split in input.char_indices().map(|(i, _)| i).chain(std::iter::once(input.len())) {
            let mut stream = Stream::new(state.clone()).unwrap();
            let mut out = stream.push(input[..split].into()).unwrap();
            assert!(stream.pending.len() <= stream.longest + 3);
            out.push_str(&stream.push(input[split..].into()).unwrap());
            assert!(stream.pending.len() <= stream.longest + 3);
            out.push_str(&stream.finish().unwrap());
            assert_eq!(out, expected, "split={split}");
            assert!(stream.finish().unwrap().is_empty());
            assert!(stream.push("late".into()).is_err());
        }
        let mut stream = Stream::new(state.clone()).unwrap();
        assert!(
            !stream
                .push("a harmless prefix longer than the registered maximum length ................".into())
                .unwrap()
                .is_empty()
        );
        lua.load("keep:close()").exec().unwrap();
        assert!(stream.push("later".into()).is_err());

        // Exercise `UserData::close` and its closed state.
        let ud = lua.create_userdata(Stream::new(state).unwrap()).unwrap();
        lua.globals().set("s_ud", ud).unwrap();
        let closed_ok: bool = lua.load("s_ud:close(); return s_ud:finish() == ''").eval().unwrap();
        assert!(closed_ok);
    }

    #[test]
    fn byte_stream_projects_across_chunks_and_handles_invalid_utf8() {
        use mare_shared::wire_projection::ByteStreamProjector;
        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        super::super::install(&lua, &mare).unwrap();
        lua.globals().set("mare", mare).unwrap();
        let state = state(&lua);

        let mut bs = ByteStream::new(state.0.clone());
        assert_eq!(bs.push(b"plain "), b"plain ");
        assert_eq!(bs.finish(), b"");

        lua.load("_keep=mare.projection.register('FAKE_SECRET_VAL')").exec().unwrap();
        // Exercise invalid UTF-8 in the middle, truncated UTF-8 across chunks, split secret,
        // and `raw_limit` landing inside a multi-byte UTF-8 sequence (`local_cut` backtrack).
        for pad in ["a", "ab", "abc", "abcd"] {
            let mut out = Vec::new();
            let mut bs = ByteStream::new(state.0.clone());
            out.extend(bs.push(b"head \xff\xe4\xb8\xad\xe4\xb8"));
            let mid = [b"\xad".as_slice(), pad.as_bytes(), b"0123456789\xe4\xb8\xadFAKE_SEC"].concat();
            out.extend(bs.push(&mid));
            out.extend(bs.push(b"RET_VAL tail"));
            out.extend(bs.finish());
            let text = String::from_utf8_lossy(&out);
            assert!(!text.contains("FAKE_SECRET_VAL"), "pad={pad}: {text}");
            assert!(out.contains(&0xff));
        }
        // `raw_limit` inside a multi-byte char immediately followed by a shorter chunk.
        let mut out = Vec::new();
        out.extend(bs.push(b"prefix_ok_\xe4\xb8\xad\xe4\xb8\xadFAKE_SECRET_V"));
        out.extend(bs.push(b"AL"));
        out.extend(bs.finish());
        assert!(!String::from_utf8_lossy(&out).contains("FAKE_SECRET_VAL"));
    }

    #[tokio::test]
    async fn spill_writer_projects_split_secrets_and_suppresses_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let spill_path = dir.path().join("spill.log");

        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        super::super::install(&lua, &mare).unwrap();
        lua.globals().set("mare", mare).unwrap();
        let ref_val: String = lua
            .load("_keep = mare.projection.register('SPILL_SPLIT_SECRET_99'); return _keep.reference")
            .eval()
            .unwrap();

        let file = std::fs::File::create(&spill_path).unwrap();
        let mut writer = SpillWriter::new(&lua, file);
        writer.write(b"head SPILL_SPLIT_").await;
        writer.write(b"SECRET_99 tail").await;
        writer.finish().await;

        let body = std::fs::read_to_string(&spill_path).unwrap();
        assert!(!writer.had_error());
        assert!(!body.contains("SPILL_SPLIT_SECRET_99"), "spill leaked raw secret: {body}");
        assert!(body.contains(&ref_val), "spill missing projected reference {ref_val}: {body}");

        // Poison the projection registry mutex and confirm SpillWriter suppresses raw writes.
        let fail_path = dir.path().join("spill-fail.log");
        let fail_file = std::fs::File::create(&fail_path).unwrap();
        let mut fail_writer = {
            let fail_lua = Lua::new();
            let mare = fail_lua.create_table().unwrap();
            super::super::install(&fail_lua, &mare).unwrap();
            fail_lua.globals().set("mare", mare).unwrap();
            fail_lua.load("_keep = mare.projection.register('SPILL_SPLIT_SECRET_99')").exec().unwrap();
            let reg = Arc::clone(&state(&fail_lua).0);
            let writer = SpillWriter::new(&fail_lua, fail_file);
            drop(fail_lua);
            let _ = std::thread::spawn(move || {
                let _guard = reg.lock().unwrap();
                panic!("poison projection registry");
            })
            .join();
            writer
        };
        fail_writer.write(b"RAW_SHOULD_NOT_BE_WRITTEN_SPILL_SPLIT_SECRET_99").await;
        fail_writer.finish().await;
        assert!(fail_writer.had_error());
        let fail_body = std::fs::read_to_string(&fail_path).unwrap();
        assert!(fail_body.is_empty(), "failed projection must suppress raw spill write: {fail_body:?}");

        // Read-only file handle causes write_all I/O error -> had_error() must report true.
        let ro_file = std::fs::File::open(&spill_path).unwrap();
        let mut ro_writer = SpillWriter::new(&lua, ro_file);
        ro_writer.write(b"cannot write to read-only file").await;
        ro_writer.finish().await;
        assert!(ro_writer.had_error(), "I/O write failure must set had_error()");
    }
}
