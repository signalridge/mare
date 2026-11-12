//! `mare.sandbox`: a whitelist Lua VM for codemode. A separate VM with only table/string/math/
//! utf8/coroutine loaded; code runs in an environment holding safe base functions plus whatever
//! the caller exposes — no `load`, `require`, `io`, `os` or `debug`.
//! Values cross the boundary as JSON; exposed parent functions may be async.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mlua::{
    Function, HookTriggers, Lua, LuaOptions, MultiValue, StdLib, Table, UserData, UserDataMethods, Value, VmState,
};

use mare_shared::lua::{json_to_lua, lua_to_json, nil_err};

pub struct Sandbox {
    vm: Lua,
    env: Table,
    output: Arc<Mutex<String>>,
    timeout: Duration,
}

/// Host functions exposed to the code-mode VM run in the execution context of whoever created
/// the sandbox (a tool call stays confined through its code-mode callbacks — SPEC §3.6).
fn bridge(parent: &Lua, child: &Lua, f: Function) -> mlua::Result<Function> {
    let ectx = mare_shared::exec_ctx::current(parent);
    let parent = parent.clone();
    child.create_async_function(move |child, args: MultiValue| {
        let f = f.clone();
        let parent = parent.clone();
        let ectx = ectx.clone();
        async move {
            let mut pargs = MultiValue::new();
            for a in args {
                let j = lua_to_json(&child, a)?;
                pargs.push_back(json_to_lua(&parent, &j)?);
            }
            let res = mare_shared::exec_ctx::call_in::<MultiValue>(&parent, ectx, f, pargs).await?;
            let mut out = MultiValue::new();
            for r in res {
                let j = lua_to_json(&parent, r)?;
                out.push_back(json_to_lua(&child, &j)?);
            }
            Ok(out)
        }
    })
}

fn expose_table(parent: &Lua, child: &Lua, src: &Table) -> mlua::Result<Table> {
    let dst = child.create_table()?;
    for p in src.pairs::<String, Value>() {
        let (k, v) = p?;
        match v {
            Value::Function(f) => dst.set(k, bridge(parent, child, f)?)?,
            Value::Table(t) => dst.set(k, expose_table(parent, child, &t)?)?,
            v => {
                let j = lua_to_json(parent, v)?;
                dst.set(k, json_to_lua(child, &j)?)?;
            }
        }
    }
    Ok(dst)
}

impl Sandbox {
    fn new(parent: &Lua, opts: Option<Table>) -> mlua::Result<Self> {
        let vm = Lua::new_with(
            StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8 | StdLib::COROUTINE,
            LuaOptions::new(),
        )?;
        let g = vm.globals();
        let env = vm.create_table()?;
        for name in [
            "assert",
            "error",
            "ipairs",
            "next",
            "pairs",
            "pcall",
            "xpcall",
            "select",
            "tonumber",
            "tostring",
            "type",
            "rawequal",
            "rawget",
            "rawset",
            "rawlen",
            "setmetatable",
            "getmetatable",
        ] {
            env.set(name, g.get::<Value>(name)?)?;
        }
        for lib in ["table", "string", "math", "utf8", "coroutine"] {
            env.set(lib, g.get::<Value>(lib)?)?;
        }
        env.set("_VERSION", g.get::<Value>("_VERSION")?)?;
        let output = Arc::new(Mutex::new(String::new()));
        let out2 = output.clone();
        env.set(
            "print",
            vm.create_function(move |_, args: mlua::Variadic<Value>| {
                let mut o = out2.lock().unwrap();
                let parts: Vec<String> = args.iter().map(|v| v.to_string().unwrap_or_default()).collect();
                o.push_str(&parts.join("\t"));
                o.push('\n');
                Ok(())
            })?,
        )?;
        // minimal json helpers inside the sandbox
        let json = vm.create_table()?;
        json.set(
            "encode",
            vm.create_function(|lua, v: Value| {
                serde_json::to_string(&lua_to_json(lua, v)?).map_err(mlua::Error::external)
            })?,
        )?;
        json.set(
            "decode",
            vm.create_function(|lua, s: String| {
                let v: serde_json::Value = serde_json::from_str(&s).map_err(mlua::Error::external)?;
                json_to_lua(lua, &v)
            })?,
        )?;
        env.set("json", json)?;
        let mut timeout = Duration::from_secs(60);
        if let Some(o) = &opts {
            if let Some(exp) = o.get::<Option<Table>>("expose")? {
                for p in exp.pairs::<String, Value>() {
                    let (k, v) = p?;
                    match v {
                        Value::Function(f) => env.set(k, bridge(parent, &vm, f)?)?,
                        Value::Table(t) => env.set(k, expose_table(parent, &vm, &t)?)?,
                        v => {
                            let j = lua_to_json(parent, v)?;
                            env.set(k, json_to_lua(&vm, &j)?)?;
                        }
                    }
                }
            }
            if let Some(ms) = o.get::<Option<f64>>("timeout_ms")? {
                timeout = Duration::from_millis(ms as u64);
            }
        }
        env.set("_G", env.clone())?;
        Ok(Self { vm, env, output, timeout })
    }
}

impl UserData for Sandbox {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // run(code) -> {result=json-ish, output=printed text} | nil, err
        m.add_async_method("run", |lua, this, code: String| async move {
            this.output.lock().unwrap().clear();
            let deadline = Instant::now() + this.timeout;
            this.vm.set_global_hook(HookTriggers::new().every_nth_instruction(10_000), move |_, _| {
                if Instant::now() > deadline {
                    Err(mlua::Error::runtime("sandbox: time limit exceeded"))
                } else {
                    Ok(VmState::Continue)
                }
            })?;
            let f = match this
                .vm
                .load(&code)
                .set_mode(mlua::chunk::ChunkMode::Text)
                .set_name("=codemode")
                .set_environment(this.env.clone())
                .into_function()
            {
                Ok(f) => f,
                Err(e) => return nil_err(&lua, e),
            };
            let r = tokio::time::timeout(this.timeout, f.call_async::<MultiValue>(())).await;
            this.vm.remove_hook();
            let output = this.output.lock().unwrap().clone();
            match r {
                Ok(Ok(vals)) => {
                    let t = lua.create_table()?;
                    let mut results = vec![];
                    for v in vals {
                        results.push(lua_to_json(&this.vm, v)?);
                    }
                    let res = match results.len() {
                        0 => serde_json::Value::Null,
                        1 => results.remove(0),
                        _ => serde_json::Value::Array(results),
                    };
                    t.set("result", json_to_lua(&lua, &res)?)?;
                    t.set("output", output)?;
                    Ok(MultiValue::from_vec(vec![Value::Table(t)]))
                }
                Ok(Err(e)) => nil_err(&lua, format!("{e}\n{output}")),
                Err(_) => nil_err(&lua, "sandbox: time limit exceeded"),
            }
        });
    }
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let t = lua.create_table()?;
    t.set("new", lua.create_function(|lua, opts: Option<Table>| Sandbox::new(lua, opts))?)?;
    mare.set("sandbox", t)?;
    Ok(())
}
