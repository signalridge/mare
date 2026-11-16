//! Independent bounded literal projection. Retain max(value UTF-8 length)-1 bytes so no
//! incomplete known value can start in the emitted prefix. Never operates on encoded JSON.
use super::{Registry, State, error, state};
use mlua::{Lua, Table, UserData, UserDataMethods};

struct Stream {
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
        let mut cut =
            if finish { self.pending.len() } else { self.pending.len().saturating_sub(self.longest.saturating_sub(1)) };
        while !self.pending.is_char_boundary(cut) {
            cut -= 1;
        }
        let mut consumed = 0;
        let mut out = String::new();
        while consumed < cut {
            let rest = &self.pending[consumed..];
            let found = self
                .snapshot
                .entries
                .iter()
                .rev()
                .filter(|e| rest.starts_with(&e.value))
                .max_by_key(|e| (e.value.len(), e.active));
            if let Some(entry) = found {
                out.push_str(&entry.reference);
                consumed += entry.value.len();
            } else {
                let ch = rest.chars().next().expect("nonempty prefix");
                out.push(ch);
                consumed += ch.len_utf8();
            }
        }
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
        m.add_method_mut("push", |_, this, chunk: String| this.push(chunk));
        m.add_method_mut("finish", |_, this, ()| this.finish());
        m.add_method_mut("close", |_, this, ()| {
            this.pending.clear();
            this.finished = true;
            Ok(())
        });
    }
}
pub(super) fn install(lua: &Lua, api: &Table) -> mlua::Result<()> {
    api.set("stream", lua.create_function(|lua, ()| Stream::new(state(lua)))?)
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
        let mut stream = Stream::new(state).unwrap();
        assert!(
            !stream
                .push("a harmless prefix longer than the registered maximum length ................".into())
                .unwrap()
                .is_empty()
        );
        lua.load("keep:close()").exec().unwrap();
        assert!(stream.push("later".into()).is_err());
    }
}
