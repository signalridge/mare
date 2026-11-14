//! Configuration provenance belongs to the coroutine evaluating that layer, not a mutable
//! global seen by unrelated runtime work while init.lua yields.

use std::path::Path;

use mlua::{Lua, Table, Thread, Value};

#[derive(Clone)]
struct Origin {
    thread: usize,
    layer: String,
    file: String,
}

pub(crate) struct Scope {
    lua: Lua,
    mare: Table,
    previous: Option<Origin>,
    previous_thread: Value,
}

impl Scope {
    pub(crate) fn enter(lua: &Lua, mare: &Table, thread: &Thread, layer: &str, file: &Path) -> mlua::Result<Self> {
        let previous_thread = mare.raw_get("_config_coroutine")?;
        mare.raw_set("_config_coroutine", thread.clone())?;
        let previous = lua.set_app_data(Origin {
            thread: thread.to_pointer() as usize,
            layer: layer.to_owned(),
            file: file.to_string_lossy().into_owned(),
        });
        Ok(Self { lua: lua.clone(), mare: mare.clone(), previous, previous_thread })
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        self.lua.remove_app_data::<Origin>();
        if let Some(previous) = self.previous.take() {
            self.lua.set_app_data(previous);
        }
        let _ = self.mare.raw_set("_config_coroutine", self.previous_thread.clone());
    }
}

pub(crate) fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    mare.set(
        "config_origin",
        lua.create_function(|lua, ()| {
            let origin = lua
                .app_data_ref::<Origin>()
                .filter(|origin| origin.thread == lua.current_thread().to_pointer() as usize)
                .map(|origin| origin.clone());
            let out = lua.create_table()?;
            out.set("layer", origin.as_ref().map_or("runtime", |origin| origin.layer.as_str()))?;
            if let Some(origin) = origin {
                out.set("file", origin.file)?;
            }
            Ok(out)
        })?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provenance_is_scoped_to_the_config_coroutine_and_restored_on_drop() {
        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        lua.globals().set("mare", mare.clone()).unwrap();
        install(&lua, &mare).unwrap();
        let read: mlua::Function = lua.load("return function() return mare.config_origin() end").eval().unwrap();
        let config = lua.create_thread(read.clone()).unwrap();
        let runtime = lua.create_thread(read.clone()).unwrap();
        {
            let _scope = Scope::enter(&lua, &mare, &config, "project", Path::new(".mare/init.lua")).unwrap();
            // A forged legacy global cannot change host-owned provenance.
            mare.set("_layer", "user").unwrap();
            let unrelated: Table = runtime.resume(()).unwrap();
            assert_eq!(unrelated.get::<String>("layer").unwrap(), "runtime");
            assert!(unrelated.get::<Value>("file").unwrap().is_nil());
            let current: Table = config.resume(()).unwrap();
            assert_eq!(current.get::<String>("layer").unwrap(), "project");
            assert_eq!(current.get::<String>("file").unwrap(), ".mare/init.lua");
        }
        assert!(mare.get::<Value>("_config_coroutine").unwrap().is_nil());
        assert!(lua.app_data_ref::<Origin>().is_none());
        let after: Table = read.call(()).unwrap();
        assert_eq!(after.get::<String>("layer").unwrap(), "runtime");
    }
}
