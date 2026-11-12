//! Durable-start gate for tool execution (SPEC §3.6 parts one, two and four): while a writable
//! session journal (`mare.store.open`) is open in this VM, a tool call enters controlled
//! execution (`mare.exec.run`) only after that journal has fsynced a record acknowledging the
//! call's start — `append(entry, { ack = call_id })`. The ack is minted by the store primitive
//! after the write *and its fsync* succeeded, never by a Lua return value, so a replaced or
//! buggy loop / listener can't run a call whose start isn't on disk (dsh
//! `session-checkpoint-policy/src/index.ts:70-75` puts the same barrier on its tool-dispatch
//! waterfall as a plugin; here it is the host's).
//!
//! - An ack is single-use: entering execution consumes it (one durable start, one run).
//! - Acks are never evicted while a journal is open, so no number of parallel calls acked
//!   before any of them runs can push a legitimate one out. A set keyed by call id: re-acking
//!   the same call (fault re-flush) adds nothing, and what is left over (calls refused after
//!   `started`) is bounded by this journal's refused calls and dropped when the last journal
//!   closes.
//! - A nested `mare.exec.run` inside a running call reuses the outer call (dsh :71).
//! - No journal open → no gate: `--no-session`, child agents, a read-only view and storage
//!   kept outside `mare.store` have nothing a resume would read, so nothing to replay from.
//!
//! Per call: a `Cell` read and a hash-set removal — no I/O (the fsync is the one the
//! session already does for `started`).

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use mlua::{Lua, Table, Value};

use mare_shared::lua::rt_err;

#[derive(Default)]
pub struct Gate {
    journals: Cell<usize>,
    acks: RefCell<HashSet<String>>,
}

/// This VM's gate (created on first use).
pub fn gate(lua: &Lua) -> Rc<Gate> {
    if let Some(g) = lua.app_data_ref::<Rc<Gate>>() {
        return g.clone();
    }
    let g = Rc::new(Gate::default());
    lua.set_app_data(g.clone());
    g
}

/// One open writable journal; released by [`JournalHold::release`] (the handle's `close()`) or
/// on drop, whichever comes first.
pub struct JournalHold {
    gate: Rc<Gate>,
    open: Cell<bool>,
}

impl JournalHold {
    pub fn new(lua: &Lua) -> Self {
        let gate = gate(lua);
        gate.journals.set(gate.journals.get() + 1);
        Self { gate, open: Cell::new(true) }
    }

    pub fn release(&self) {
        if self.open.replace(false) {
            let left = self.gate.journals.get().saturating_sub(1);
            self.gate.journals.set(left);
            if left == 0 {
                // no journal, no gate: unused acks have nothing left to admit against
                self.gate.acks.borrow_mut().clear();
            }
        }
    }

    /// Record that `call_id`'s start is durable (call only after the fsync succeeded).
    pub fn ack(&self, call_id: String) {
        self.gate.acks.borrow_mut().insert(call_id);
    }
}

impl Drop for JournalHold {
    fn drop(&mut self) {
        self.release();
    }
}

fn refuse(why: String) -> mlua::Error {
    rt_err(format!("EXEC_NOT_DURABLE: {why}"))
}

/// Admit a call entering controlled execution (no enclosing context): free when no journal is
/// open; otherwise consume the durable-start ack of `ctx.call_id`, or refuse.
pub fn admit(lua: &Lua, ctx: &Table) -> mlua::Result<()> {
    let g = gate(lua);
    if g.journals.get() == 0 {
        return Ok(());
    }
    let id = match ctx.raw_get::<Value>("call_id")? {
        Value::String(s) => s.to_string_lossy(),
        _ => return Err(refuse("a tool call needs a call_id while the session is being saved".into())),
    };
    if g.acks.borrow_mut().remove(id.as_str()) {
        return Ok(());
    }
    Err(refuse(format!(
        "call {id} has no durable start record in the session, so it may not run \
             (its `started` record must be written with ack = call id first)"
    )))
}
