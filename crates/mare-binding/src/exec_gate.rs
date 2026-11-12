//! Durable-start gate for tool execution (SPEC §3.6): while a writable session journal is
//! active in this VM, a tool call enters controlled execution only after that journal fsyncs its
//! start. Acknowledgements belong to the journal that wrote them, never to the whole VM.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use mlua::{Lua, Table, Value};

use mare_shared::lua::rt_err;

#[derive(Default)]
struct State {
    next: u64,
    active: Option<u64>,
    journals: HashMap<u64, HashSet<String>>,
}

#[derive(Default)]
pub struct Gate {
    state: RefCell<State>,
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

/// One open journal, or an auxiliary file which must not arm the execution gate.
pub struct JournalHold {
    gate: Rc<Gate>,
    id: Option<u64>,
    open: Cell<bool>,
}

impl JournalHold {
    pub fn new(lua: &Lua, auxiliary: bool, defer_activation: bool) -> mlua::Result<Self> {
        let gate = gate(lua);
        let id = if auxiliary {
            None
        } else {
            let mut state = gate.state.borrow_mut();
            let id = state.next.checked_add(1).ok_or_else(|| rt_err("too many session journal handles"))?;
            state.next = id;
            // A single journal keeps the existing plugin API: it becomes active on open. When
            // another is already open, the session owner explicitly selects it after switching.
            if state.journals.is_empty() && !defer_activation {
                state.active = Some(id);
            }
            state.journals.insert(id, HashSet::new());
            Some(id)
        };
        Ok(Self { gate, id, open: Cell::new(true) })
    }

    /// Select the journal used by this session; stale acks from the former session cannot cross.
    pub fn activate(&self) -> mlua::Result<()> {
        let id = self
            .id
            .filter(|_| self.open.get())
            .ok_or_else(|| rt_err("cannot activate an auxiliary or closed journal"))?;
        let mut state = self.gate.state.borrow_mut();
        if !state.journals.contains_key(&id) {
            return Err(rt_err("cannot activate a closed journal"));
        }
        if state.active != Some(id) {
            if let Some(old) = state.active
                && let Some(acks) = state.journals.get_mut(&old)
            {
                acks.clear();
            }
            state.active = Some(id);
        }
        Ok(())
    }

    /// Check before writing an acknowledgement: another file cannot vouch for this session.
    pub fn check_ack(&self) -> mlua::Result<()> {
        let id = self
            .id
            .filter(|_| self.open.get())
            .ok_or_else(|| rt_err("an auxiliary or closed journal cannot acknowledge a tool call"))?;
        if self.gate.state.borrow().active != Some(id) {
            return Err(rt_err("only the active session journal can acknowledge a tool call"));
        }
        Ok(())
    }

    /// Called only after the active journal's append and fsync both succeeded.
    pub fn ack(&self, call_id: String) -> mlua::Result<()> {
        self.check_ack()?;
        let id = self.id.expect("check_ack accepted a tracked journal");
        let mut state = self.gate.state.borrow_mut();
        state
            .journals
            .get_mut(&id)
            .ok_or_else(|| rt_err("session journal closed before acknowledgement"))?
            .insert(call_id);
        Ok(())
    }

    pub fn release(&self) {
        if !self.open.replace(false) {
            return;
        }
        if let Some(id) = self.id {
            let mut state = self.gate.state.borrow_mut();
            state.journals.remove(&id);
            if state.active == Some(id) {
                state.active = None;
            }
        }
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

/// Admit a call once against the selected session, or fail closed during a journal switch.
pub fn admit(lua: &Lua, ctx: &Table) -> mlua::Result<()> {
    let gate = gate(lua);
    let mut state = gate.state.borrow_mut();
    if state.journals.is_empty() {
        return Ok(());
    }
    let active = state.active.ok_or_else(|| refuse("no active session journal during a session switch".into()))?;
    let id = match ctx.raw_get::<Value>("call_id")? {
        Value::String(s) => s.to_string_lossy(),
        _ => return Err(refuse("a tool call needs a call_id while the session is being saved".into())),
    };
    if state.journals.get_mut(&active).is_some_and(|acks| acks.remove(id.as_str())) {
        return Ok(());
    }
    Err(refuse(format!(
        "call {id} has no durable start record in the session, so it may not run \
         (its `started` record must be written with ack = call id first)"
    )))
}
