//! Registration wrappers for Rust-backed Lua callables.
//!
//! Public bindings register through [`sync_fn`], [`async_fn`], [`set_sync_fn`],
//! [`set_async_fn`], [`wrapped_async_fn`], [`sync_method`], [`async_method`],
//! [`coded_async_field_method`], etc., recording `(public_lua_name, is_async)` into the
//! runtime manifests ([`vm_manifest_kinds`], [`userdata_snapshot`], [`snapshot`]). Host
//! service methods register through [`service_async_fn`] / [`service_sync_fn`] into
//! [`service_snapshot`]. Non-public helpers, worker VM bridges, and tests use the scoped
//! `internal_*`, `worker_*`, and `test_*` wrappers so direct raw `mlua` callable
//! registrations are forbidden everywhere outside this module.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Mutex, OnceLock};

use mlua::{
    FromLuaMulti, Function, IntoLuaMulti, Lua, MaybeSend, MultiValue, Table, UserData, UserDataFields, UserDataMethods,
    Value,
};

const VM_MANIFEST_KEY: &str = "mare.lua_api.manifest";
const CLEAN_TRAMPOLINE_KEY: &str = "mare.lua_api.clean_trampoline";

fn friendly_rust_type(rust_ty: &str) -> String {
    let trimmed = rust_ty.trim();
    let short = trimmed.rsplit("::").next().unwrap_or(trimmed);
    match short {
        "String" | "LuaString" | "str" | "Cow<str>" => "string".into(),
        "bool" => "boolean".into(),
        "Table" => "table".into(),
        "Function" => "function".into(),
        "i8" | "u8" | "i16" | "u16" | "i32" | "u32" | "i64" | "u64" | "isize" | "usize" => "integer".into(),
        "f32" | "f64" => "number".into(),
        "Vec<String>" | "Vec<alloc::string::String>" => "string[]".into(),
        s if s.starts_with("Vec<") => "array".into(),
        s if s.starts_with("Option<") => {
            let inner = s.strip_prefix("Option<").and_then(|r| r.strip_suffix('>')).unwrap_or(s);
            friendly_rust_type(inner)
        }
        other => other.to_owned(),
    }
}

fn format_conversion_cause(err: &mlua::Error) -> String {
    match err {
        mlua::Error::FromLuaConversionError { from, to, message } => {
            let expected = friendly_rust_type(to);
            match message {
                Some(msg) if !msg.starts_with("expected string or number") => {
                    format!("expected {expected}, got {from} ({msg})")
                }
                _ => format!("expected {expected}, got {from}"),
            }
        }
        other => other.to_string(),
    }
}

fn format_arg_error(public_name: &str, err: mlua::Error) -> mlua::Error {
    match &err {
        mlua::Error::BadArgument { pos, cause, .. } => {
            mlua::Error::runtime(format!("{public_name}: bad argument #{pos} ({})", format_conversion_cause(cause)))
        }
        mlua::Error::FromLuaConversionError { .. } => {
            mlua::Error::runtime(format!("{public_name}: bad argument ({})", format_conversion_cause(&err)))
        }
        _ => err,
    }
}

fn parse_args<A: FromLuaMulti>(lua: &Lua, public_name: &str, args: MultiValue) -> mlua::Result<A> {
    A::from_lua_multi(args, lua).map_err(|e| format_arg_error(public_name, e))
}

fn is_uncatchable_error(err: &mlua::Error) -> bool {
    match err {
        mlua::Error::MemoryError(_) | mlua::Error::StackError | mlua::Error::SyntaxError { .. } => true,
        mlua::Error::CallbackError { cause, .. } => is_uncatchable_error(cause),
        _ => err.chain().any(|cause| {
            matches!(
                cause.downcast_ref::<mlua::Error>(),
                Some(mlua::Error::MemoryError(_) | mlua::Error::StackError | mlua::Error::SyntaxError { .. })
            )
        }),
    }
}

fn should_propagate_raw(err: &mlua::Error) -> bool {
    match err {
        mlua::Error::ExternalError(_) | mlua::Error::CallbackError { .. } => true,
        _ => err.chain().any(|cause| {
            matches!(
                cause.downcast_ref::<mlua::Error>(),
                Some(mlua::Error::ExternalError(_) | mlua::Error::CallbackError { .. })
            )
        }),
    }
}

fn clean_error_text(raw: &str) -> String {
    let mut s = raw;
    while let Some(rest) = s.strip_prefix("runtime error: ") {
        s = rest;
    }
    s.trim_end().to_owned()
}

fn settle_to_lua_pair(lua: &Lua, res: mlua::Result<MultiValue>) -> mlua::Result<MultiValue> {
    match res {
        Ok(mut mv) => {
            mv.push_front(Value::Boolean(true));
            Ok(mv)
        }
        Err(err) => {
            if is_uncatchable_error(&err) {
                return Err(err);
            }
            if let Some(tbl) = crate::lua_error::recall_mlua_error(lua, &err) {
                return Ok(MultiValue::from_vec(vec![Value::Boolean(false), Value::Table(tbl)]));
            }
            if let Some(coded) = err.chain().find_map(|cause| cause.downcast_ref::<crate::errors::Coded>()) {
                let tbl = crate::lua_error::error_value(lua, coded.code, &coded.message, Value::Nil)?;
                return Ok(MultiValue::from_vec(vec![Value::Boolean(false), Value::Table(tbl)]));
            }
            if should_propagate_raw(&err) {
                return Err(err);
            }
            let msg = clean_error_text(&err.to_string());
            Ok(MultiValue::from_vec(vec![Value::Boolean(false), Value::String(lua.create_string(&msg)?)]))
        }
    }
}

/// A `UserData` method cannot be wrapped in the Lua trampoline [`wrap_clean`] gives functions, so
/// mlua always attaches a stack traceback to its errors. Plain errors (the ones a function reports
/// as a clean message) are nested in a traceback-free callback error: mlua then shows only the
/// innermost traceback, which is empty. Structured and uncatchable errors pass through unchanged.
fn clean_method_error(lua: &Lua, err: mlua::Error) -> mlua::Error {
    if is_uncatchable_error(&err)
        || should_propagate_raw(&err)
        || crate::lua_error::recall_mlua_error(lua, &err).is_some()
        || err.chain().any(|cause| cause.downcast_ref::<crate::errors::Coded>().is_some())
    {
        return err;
    }
    mlua::Error::CallbackError {
        traceback: String::new(),
        cause: std::sync::Arc::new(mlua::Error::external(clean_error_text(&err.to_string()))),
    }
}

fn wrap_clean(lua: &Lua, inner: Function) -> mlua::Result<Function> {
    let trampoline = if let Ok(f) = lua.named_registry_value::<Function>(CLEAN_TRAMPOLINE_KEY) {
        f
    } else {
        let f: Function = lua
            .load(
                "local function check(ok, ...) if not ok then error(..., 0) end return ... end\n\
                 return function(f) return function(...) return check(f(...)) end end",
            )
            .set_name("@core/reg_clean")
            .eval()?;
        lua.set_named_registry_value(CLEAN_TRAMPOLINE_KEY, &f)?;
        f
    };
    trampoline.call(inner)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallableKind {
    Sync,
    Async,
    Conflict,
}

impl CallableKind {
    fn from_is_async(is_async: bool) -> Self {
        if is_async { Self::Async } else { Self::Sync }
    }

    fn code(self) -> i64 {
        match self {
            Self::Sync => 0,
            Self::Async => 1,
            Self::Conflict => 2,
        }
    }

    fn from_code(code: i64) -> Option<Self> {
        match code {
            0 => Some(Self::Sync),
            1 => Some(Self::Async),
            2 => Some(Self::Conflict),
            _ => None,
        }
    }
}

static MANIFEST: OnceLock<Mutex<BTreeMap<String, CallableKind>>> = OnceLock::new();
static USERDATA_MANIFEST: OnceLock<Mutex<BTreeMap<String, CallableKind>>> = OnceLock::new();
static SERVICE_MANIFEST: OnceLock<Mutex<BTreeMap<(String, String), CallableKind>>> = OnceLock::new();

fn manifest_map() -> &'static Mutex<BTreeMap<String, CallableKind>> {
    MANIFEST.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn userdata_map() -> &'static Mutex<BTreeMap<String, CallableKind>> {
    USERDATA_MANIFEST.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn service_map() -> &'static Mutex<BTreeMap<(String, String), CallableKind>> {
    SERVICE_MANIFEST.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn insert_kind<K: Ord + Clone>(map: &mut BTreeMap<K, CallableKind>, key: K, kind: CallableKind) {
    match map.get(&key).copied() {
        Some(prev) if prev != kind => {
            map.insert(key, CallableKind::Conflict);
        }
        Some(_) => {}
        None => {
            map.insert(key, kind);
        }
    }
}

fn ensure_vm_manifest(lua: &Lua) -> mlua::Result<Table> {
    if let Ok(tbl) = lua.named_registry_value::<Table>(VM_MANIFEST_KEY) {
        return Ok(tbl);
    }
    let tbl = lua.create_table()?;
    lua.set_named_registry_value(VM_MANIFEST_KEY, tbl.clone())?;
    Ok(tbl)
}

fn record_public(lua: Option<&Lua>, public_name: &str, is_async: bool) {
    let kind = CallableKind::from_is_async(is_async);
    {
        let mut map = manifest_map().lock().expect("lua api manifest lock");
        insert_kind(&mut map, public_name.to_owned(), kind);
    }
    if let Some(lua) = lua {
        if let Ok(tbl) = ensure_vm_manifest(lua) {
            let next = match tbl.raw_get::<Option<i64>>(public_name).ok().flatten().and_then(CallableKind::from_code) {
                Some(prev) if prev != kind => CallableKind::Conflict,
                _ => kind,
            };
            let _ = tbl.raw_set(public_name, next.code());
        }
    } else {
        let mut map = userdata_map().lock().expect("lua userdata manifest lock");
        insert_kind(&mut map, public_name.to_owned(), kind);
    }
}

fn record_service(service: &str, method: &str, is_async: bool) {
    let kind = CallableKind::from_is_async(is_async);
    let mut map = service_map().lock().expect("lua service manifest lock");
    insert_kind(&mut map, (service.to_owned(), method.to_owned()), kind);
}

/// Snapshot of all public Rust-backed Lua callables registered in this process.
pub fn snapshot() -> BTreeMap<String, CallableKind> {
    manifest_map().lock().expect("lua api manifest lock").clone()
}

/// Snapshot of all public `UserData` methods and callable fields registered in this process.
pub fn userdata_snapshot() -> BTreeMap<String, CallableKind> {
    userdata_map().lock().expect("lua userdata manifest lock").clone()
}

/// Snapshot of all Rust-backed `mare.Service` method registrations `(service, method)`.
pub fn service_snapshot() -> BTreeMap<(String, String), CallableKind> {
    service_map().lock().expect("lua service manifest lock").clone()
}

/// Snapshot of per-VM public Rust-backed Lua callables (detecting single-VM sync/async conflicts).
pub fn vm_manifest_kinds(lua: &Lua) -> BTreeMap<String, CallableKind> {
    let mut out = BTreeMap::new();
    if let Ok(tbl) = lua.named_registry_value::<Table>(VM_MANIFEST_KEY) {
        for (k, code) in tbl.pairs::<String, i64>().flatten() {
            if let Some(kind) = CallableKind::from_code(code) {
                out.insert(k, kind);
            }
        }
    }
    out
}

/// Snapshot of public Rust-backed Lua callables registered into `lua` via function wrappers.
#[cfg(any(test, feature = "test-support"))]
pub fn vm_manifest(lua: &Lua) -> BTreeMap<String, bool> {
    vm_manifest_kinds(lua)
        .into_iter()
        .map(|(k, kind)| (k, matches!(kind, CallableKind::Async | CallableKind::Conflict)))
        .collect()
}

/// Merge manifests across multiple independent frontends plus shared `UserData` registrations.
/// Within a single frontend VM or `UserData` type, sync+async remains [`CallableKind::Conflict`].
/// Across distinct frontends, if **any** frontend implements `name` asynchronously, the merged
/// required signature is [`CallableKind::Async`].
#[cfg(any(test, feature = "test-support"))]
pub fn merge_frontend_manifests<'a>(
    frontends: impl IntoIterator<Item = &'a BTreeMap<String, CallableKind>>,
    userdata: &BTreeMap<String, CallableKind>,
) -> BTreeMap<String, CallableKind> {
    let mut merged = BTreeMap::new();
    let mut merge_entry = |name: &str, kind: CallableKind| match (merged.get(name).copied(), kind) {
        (Some(CallableKind::Conflict), _) | (_, CallableKind::Conflict) => {
            merged.insert(name.to_owned(), CallableKind::Conflict);
        }
        (Some(CallableKind::Async), _) | (_, CallableKind::Async) => {
            merged.insert(name.to_owned(), CallableKind::Async);
        }
        (Some(CallableKind::Sync), CallableKind::Sync) | (None, CallableKind::Sync) => {
            merged.insert(name.to_owned(), CallableKind::Sync);
        }
    };
    for vm in frontends {
        for (name, &kind) in vm {
            merge_entry(name, kind);
        }
    }
    for (name, &kind) in userdata {
        merge_entry(name, kind);
    }
    merged
}

/// Register a public synchronous Lua function under `public_name`.
pub fn sync_fn<F, A, R>(lua: &Lua, public_name: &str, func: F) -> mlua::Result<Function>
where
    F: Fn(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
    A: FromLuaMulti,
    R: IntoLuaMulti,
{
    record_public(Some(lua), public_name, false);
    let name = public_name.to_owned();
    let inner = lua.create_function(move |lua, args: MultiValue| {
        let res =
            parse_args::<A>(lua, &name, args).and_then(|parsed| func(lua, parsed).and_then(|r| r.into_lua_multi(lua)));
        settle_to_lua_pair(lua, res)
    })?;
    wrap_clean(lua, inner)
}

/// Register a public mutable synchronous Lua function under `public_name`.
pub fn sync_fn_mut<F, A, R>(lua: &Lua, public_name: &str, mut func: F) -> mlua::Result<Function>
where
    F: FnMut(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
    A: FromLuaMulti,
    R: IntoLuaMulti,
{
    record_public(Some(lua), public_name, false);
    let name = public_name.to_owned();
    let inner = lua.create_function_mut(move |lua, args: MultiValue| {
        let res =
            parse_args::<A>(lua, &name, args).and_then(|parsed| func(lua, parsed).and_then(|r| r.into_lua_multi(lua)));
        settle_to_lua_pair(lua, res)
    })?;
    wrap_clean(lua, inner)
}

/// Register a public asynchronous Lua function under `public_name`.
pub fn async_fn<F, A, FR, R>(lua: &Lua, public_name: &str, func: F) -> mlua::Result<Function>
where
    F: Fn(Lua, A) -> FR + MaybeSend + 'static,
    A: FromLuaMulti,
    FR: Future<Output = mlua::Result<R>> + MaybeSend + 'static,
    R: IntoLuaMulti,
{
    record_public(Some(lua), public_name, true);
    let name = public_name.to_owned();
    let inner = lua.create_async_function(move |lua, args: MultiValue| {
        let parsed = parse_args::<A>(&lua, &name, args);
        let fut = parsed.map(|p| func(lua.clone(), p));
        async move {
            let res = match fut {
                Ok(f) => f.await.and_then(|r| r.into_lua_multi(&lua)),
                Err(e) => Err(e),
            };
            settle_to_lua_pair(&lua, res)
        }
    })?;
    wrap_clean(lua, inner)
}

/// Opaque inner callable handed to [`wrapped_async_fn`] / [`wrapped_sync_fn`] builders so a thin
/// Lua adapter can only reference the rust-backed core created by this module.
pub struct WrappedCore(Function);

impl mlua::IntoLua for WrappedCore {
    fn into_lua(self, lua: &Lua) -> mlua::Result<mlua::Value> {
        self.0.into_lua(lua)
    }
}

fn verify_wrapped_binds_core(lua: &Lua, outer: &Function, inner: &Function) -> mlua::Result<()> {
    let inner_ptr = inner.to_pointer() as usize;
    if outer.to_pointer() as usize == inner_ptr {
        return Ok(());
    }
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec![outer.clone()];
    while let Some(func) = stack.pop() {
        let ptr = func.to_pointer() as usize;
        if ptr == inner_ptr {
            return Ok(());
        }
        if !seen.insert(ptr) {
            continue;
        }
        let mut idx = 1usize;
        loop {
            let (val, name) = super::config::config_upvalue(lua, &func, idx)?;
            if name.is_empty() && matches!(val, mlua::Value::Nil) {
                break;
            }
            if let mlua::Value::Function(up_fn) = val {
                if up_fn.to_pointer() as usize == inner_ptr {
                    return Ok(());
                }
                stack.push(up_fn);
            }
            idx += 1;
        }
    }
    Err(mlua::Error::runtime("wrapped Lua callable must bind the registered core function in its upvalues"))
}

/// Register a public asynchronous Lua function wrapped by a thin Lua adapter (`build_wrapper`).
/// The inner yieldable `Function` is constructed inside `reg` and verified to be bound inside the
/// returned outer callable, coupling the manifest async flag directly to the real `create_async_function`.
pub fn wrapped_async_fn<F, A, FR, R, W>(
    lua: &Lua,
    public_name: &str,
    async_core: F,
    build_wrapper: W,
) -> mlua::Result<Function>
where
    F: Fn(Lua, A) -> FR + MaybeSend + 'static,
    A: FromLuaMulti,
    FR: Future<Output = mlua::Result<R>> + MaybeSend + 'static,
    R: IntoLuaMulti,
    W: FnOnce(&Lua, WrappedCore) -> mlua::Result<Function>,
{
    let inner = lua.create_async_function(async_core)?;
    let outer = build_wrapper(lua, WrappedCore(inner.clone()))?;
    verify_wrapped_binds_core(lua, &outer, &inner)?;
    record_public(Some(lua), public_name, true);
    Ok(outer)
}

/// Register a public synchronous Lua function wrapped by a thin Lua adapter (`build_wrapper`).
/// Verifies both that the outer callable binds the sync core and that it is not an async C fn.
pub fn wrapped_sync_fn<F, A, R, W>(
    lua: &Lua,
    public_name: &str,
    sync_core: F,
    build_wrapper: W,
) -> mlua::Result<Function>
where
    F: Fn(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
    A: FromLuaMulti,
    R: IntoLuaMulti,
    W: FnOnce(&Lua, WrappedCore) -> mlua::Result<Function>,
{
    let inner = lua.create_function(sync_core)?;
    let outer = build_wrapper(lua, WrappedCore(inner.clone()))?;
    verify_wrapped_binds_core(lua, &outer, &inner)?;
    record_public(Some(lua), public_name, false);
    Ok(outer)
}

/// Register a public synchronous Lua function on `table` as `"{namespace}.{name}"`.
pub fn set_sync_fn<F, A, R>(lua: &Lua, table: &Table, namespace: &str, name: &str, func: F) -> mlua::Result<()>
where
    F: Fn(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
    A: FromLuaMulti,
    R: IntoLuaMulti,
{
    let full = format!("{namespace}.{name}");
    let f = sync_fn(lua, &full, func)?;
    table.set(name, f)
}

/// Register a public mutable synchronous Lua function on `table` as `"{namespace}.{name}"`.
pub fn set_sync_fn_mut<F, A, R>(lua: &Lua, table: &Table, namespace: &str, name: &str, func: F) -> mlua::Result<()>
where
    F: FnMut(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
    A: FromLuaMulti,
    R: IntoLuaMulti,
{
    let full = format!("{namespace}.{name}");
    let f = sync_fn_mut(lua, &full, func)?;
    table.set(name, f)
}

/// Register a public asynchronous Lua function on `table` as `"{namespace}.{name}"`.
pub fn set_async_fn<F, A, FR, R>(lua: &Lua, table: &Table, namespace: &str, name: &str, func: F) -> mlua::Result<()>
where
    F: Fn(Lua, A) -> FR + MaybeSend + 'static,
    A: FromLuaMulti,
    FR: Future<Output = mlua::Result<R>> + MaybeSend + 'static,
    R: IntoLuaMulti,
{
    let full = format!("{namespace}.{name}");
    let f = async_fn(lua, &full, func)?;
    table.set(name, f)
}

/// The receiver of a method call: a wrong one (e.g. `obj.method(x)` instead of `obj:method(x)`)
/// is reported like a bad argument instead of as mlua's own conversion error.
fn method_receiver<U: mlua::FromLua>(
    lua: &Lua,
    full: &str,
    class_name: &str,
    args: &mut MultiValue,
) -> mlua::Result<U> {
    let this = args.pop_front().unwrap_or(Value::Nil);
    let got = this.type_name();
    U::from_lua(this, lua).map_err(|err| match err {
        mlua::Error::UserDataBorrowError | mlua::Error::UserDataBorrowMutError => err,
        _ => mlua::Error::runtime(format!("{full}: bad self (expected {class_name}, got {got}; call it with `:`)")),
    })
}

/// Register a public synchronous `UserData` method under `"{class_name}:{name}"`.
pub fn sync_method<T: 'static, UDM, M, A, R>(methods: &mut UDM, class_name: &str, name: &str, method: M)
where
    UDM: UserDataMethods<T>,
    M: Fn(&Lua, &T, A) -> mlua::Result<R> + MaybeSend + 'static,
    A: FromLuaMulti,
    R: IntoLuaMulti,
{
    let full = format!("{class_name}:{name}");
    let class = class_name.to_owned();
    record_public(None, &full, false);
    methods.add_function(name, move |lua, mut args: MultiValue| {
        method_receiver::<mlua::UserDataRef<T>>(lua, &full, &class, &mut args)
            .and_then(|this| parse_args::<A>(lua, &full, args).and_then(|parsed| method(lua, &this, parsed)))
            .map_err(|err| clean_method_error(lua, err))
    });
}

/// Register a public mutable synchronous `UserData` method under `"{class_name}:{name}"`.
pub fn sync_method_mut<T: 'static, UDM, M, A, R>(methods: &mut UDM, class_name: &str, name: &str, mut method: M)
where
    UDM: UserDataMethods<T>,
    M: FnMut(&Lua, &mut T, A) -> mlua::Result<R> + MaybeSend + 'static,
    A: FromLuaMulti,
    R: IntoLuaMulti,
{
    let full = format!("{class_name}:{name}");
    let class = class_name.to_owned();
    record_public(None, &full, false);
    methods.add_function_mut(name, move |lua, mut args: MultiValue| {
        method_receiver::<mlua::UserDataRefMut<T>>(lua, &full, &class, &mut args)
            .and_then(|mut this| parse_args::<A>(lua, &full, args).and_then(|parsed| method(lua, &mut this, parsed)))
            .map_err(|err| clean_method_error(lua, err))
    });
}

/// Register a public asynchronous `UserData` method under `"{class_name}:{name}"`.
pub fn async_method<T: 'static, UDM, M, A, MR, R>(methods: &mut UDM, class_name: &str, name: &str, method: M)
where
    UDM: UserDataMethods<T>,
    M: Fn(Lua, mlua::UserDataRef<T>, A) -> MR + MaybeSend + 'static,
    A: FromLuaMulti,
    MR: Future<Output = mlua::Result<R>> + MaybeSend + 'static,
    R: IntoLuaMulti,
{
    let full = format!("{class_name}:{name}");
    let class = class_name.to_owned();
    record_public(None, &full, true);
    methods.add_async_function(name, move |lua, mut args: MultiValue| {
        let fut = method_receiver::<mlua::UserDataRef<T>>(&lua, &full, &class, &mut args)
            .and_then(|this| parse_args::<A>(&lua, &full, args).map(|p| method(lua.clone(), this, p)));
        async move {
            match fut {
                Ok(fut) => fut.await,
                Err(err) => Err(err),
            }
            .map_err(|err| clean_method_error(&lua, err))
        }
    });
}

/// Register a public mutable asynchronous `UserData` method under `"{class_name}:{name}"`.
pub fn async_method_mut<T: 'static, UDM, M, A, MR, R>(methods: &mut UDM, class_name: &str, name: &str, method: M)
where
    UDM: UserDataMethods<T>,
    M: Fn(Lua, mlua::UserDataRefMut<T>, A) -> MR + MaybeSend + 'static,
    A: FromLuaMulti,
    MR: Future<Output = mlua::Result<R>> + MaybeSend + 'static,
    R: IntoLuaMulti,
{
    let full = format!("{class_name}:{name}");
    let class = class_name.to_owned();
    record_public(None, &full, true);
    methods.add_async_function(name, move |lua, mut args: MultiValue| {
        let fut = method_receiver::<mlua::UserDataRefMut<T>>(&lua, &full, &class, &mut args)
            .and_then(|this| parse_args::<A>(&lua, &full, args).map(|p| method(lua.clone(), this, p)));
        async move {
            match fut {
                Ok(fut) => fut.await,
                Err(err) => Err(err),
            }
            .map_err(|err| clean_method_error(&lua, err))
        }
    });
}

/// Register a public `UserData` field getter that constructs and caches a `wrap_coded` async
/// Lua method directly from the given async Rust callback. The manifest async bit is bound to
/// `create_async_function` inside this helper rather than supplied independently by the caller.
pub fn coded_async_field_method<T, UDF, F, A, FR, R>(
    fields: &mut UDF,
    class_name: &str,
    name: &str,
    registry_key: &'static str,
    chunk_name: &'static str,
    func: F,
) where
    UDF: UserDataFields<T>,
    F: Fn(Lua, A) -> FR + Clone + MaybeSend + 'static,
    A: FromLuaMulti,
    FR: Future<Output = mlua::Result<R>> + MaybeSend + 'static,
    R: IntoLuaMulti,
{
    let full = format!("{class_name}:{name}");
    record_public(None, &full, true);
    fields.add_field_method_get(name, move |lua, _| {
        if let Ok(cached) = lua.named_registry_value::<Function>(registry_key) {
            return Ok(cached);
        }
        let inner = lua.create_async_function(func.clone())?;
        let wrapped = crate::lua_error::wrap_coded(lua, chunk_name, inner)?;
        lua.set_named_registry_value(registry_key, &wrapped)?;
        Ok(wrapped)
    });
}

/// Synchronous counterpart to [`coded_async_field_method`].
#[cfg(any(test, feature = "test-support"))]
pub fn coded_sync_field_method<T, UDF, F, A, R>(
    fields: &mut UDF,
    class_name: &str,
    name: &str,
    registry_key: &'static str,
    chunk_name: &'static str,
    func: F,
) where
    UDF: UserDataFields<T>,
    F: Fn(&Lua, A) -> mlua::Result<R> + Clone + MaybeSend + 'static,
    A: FromLuaMulti,
    R: IntoLuaMulti,
{
    let full = format!("{class_name}:{name}");
    record_public(None, &full, false);
    fields.add_field_method_get(name, move |lua, _| {
        if let Ok(cached) = lua.named_registry_value::<Function>(registry_key) {
            return Ok(cached);
        }
        let inner = lua.create_function(func.clone())?;
        let wrapped = crate::lua_error::wrap_coded(lua, chunk_name, inner)?;
        lua.set_named_registry_value(registry_key, &wrapped)?;
        Ok(wrapped)
    });
}

/// Register a Rust-backed `mare.Service` asynchronous handler for `(service, method)` against the
/// service contract manifest ([`service_snapshot`]).
pub fn service_async_fn<F, A, FR, R>(lua: &Lua, service: &str, method: &str, func: F) -> mlua::Result<Function>
where
    F: Fn(Lua, A) -> FR + MaybeSend + 'static,
    A: FromLuaMulti,
    FR: Future<Output = mlua::Result<R>> + MaybeSend + 'static,
    R: IntoLuaMulti,
{
    record_service(service, method, true);
    let label = format!("{service}.{method}");
    lua.create_async_function(move |lua, args: MultiValue| {
        let parsed = parse_args::<A>(&lua, &label, args);
        let fut = parsed.map(|p| func(lua, p));
        async move { fut?.await }
    })
}

/// Synchronous counterpart to [`service_async_fn`].
pub fn service_sync_fn<F, A, R>(lua: &Lua, service: &str, method: &str, func: F) -> mlua::Result<Function>
where
    F: Fn(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
    A: FromLuaMulti,
    R: IntoLuaMulti,
{
    record_service(service, method, false);
    let label = format!("{service}.{method}");
    lua.create_function(move |lua, args: MultiValue| {
        let parsed = parse_args::<A>(lua, &label, args)?;
        func(lua, parsed)
    })
}

/// Create a non-public synchronous Lua function (internal/private/bridge helper).
pub fn internal_sync_fn<F, A, R>(lua: &Lua, func: F) -> mlua::Result<Function>
where
    F: Fn(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
    A: FromLuaMulti,
    R: IntoLuaMulti,
{
    lua.create_function(func)
}

/// Create a non-public mutable synchronous Lua function (internal/private/bridge helper).
pub fn internal_sync_fn_mut<F, A, R>(lua: &Lua, func: F) -> mlua::Result<Function>
where
    F: FnMut(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
    A: FromLuaMulti,
    R: IntoLuaMulti,
{
    lua.create_function_mut(func)
}

/// Create a non-public asynchronous Lua function (internal/private/bridge helper).
pub fn internal_async_fn<F, A, FR, R>(lua: &Lua, func: F) -> mlua::Result<Function>
where
    F: Fn(Lua, A) -> FR + MaybeSend + 'static,
    A: FromLuaMulti,
    FR: Future<Output = mlua::Result<R>> + MaybeSend + 'static,
    R: IntoLuaMulti,
{
    lua.create_async_function(func)
}

/// Create a sandbox-worker-VM synchronous Lua function.
pub fn worker_sync_fn<F, A, R>(lua: &Lua, func: F) -> mlua::Result<Function>
where
    F: Fn(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
    A: FromLuaMulti,
    R: IntoLuaMulti,
{
    lua.create_function(func)
}

/// Create a sandbox-worker-VM asynchronous Lua function.
pub fn worker_async_fn<F, A, FR, R>(lua: &Lua, func: F) -> mlua::Result<Function>
where
    F: Fn(Lua, A) -> FR + MaybeSend + 'static,
    A: FromLuaMulti,
    FR: Future<Output = mlua::Result<R>> + MaybeSend + 'static,
    R: IntoLuaMulti,
{
    lua.create_async_function(func)
}

/// Create a test-only synchronous Lua function.
#[cfg(any(test, feature = "test-support"))]
pub fn test_sync_fn<F, A, R>(lua: &Lua, func: F) -> mlua::Result<Function>
where
    F: Fn(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
    A: FromLuaMulti,
    R: IntoLuaMulti,
{
    lua.create_function(func)
}

/// Create a test-only mutable synchronous Lua function.
#[cfg(any(test, feature = "test-support"))]
pub fn test_sync_fn_mut<F, A, R>(lua: &Lua, func: F) -> mlua::Result<Function>
where
    F: FnMut(&Lua, A) -> mlua::Result<R> + MaybeSend + 'static,
    A: FromLuaMulti,
    R: IntoLuaMulti,
{
    lua.create_function_mut(func)
}

/// Create a test-only asynchronous Lua function.
#[cfg(any(test, feature = "test-support"))]
pub fn test_async_fn<F, A, FR, R>(lua: &Lua, func: F) -> mlua::Result<Function>
where
    F: Fn(Lua, A) -> FR + MaybeSend + 'static,
    A: FromLuaMulti,
    FR: Future<Output = mlua::Result<R>> + MaybeSend + 'static,
    R: IntoLuaMulti,
{
    lua.create_async_function(func)
}

/// Register a non-public synchronous `UserData` method.
pub fn internal_method<T, UDM, M, A, R>(methods: &mut UDM, name: &str, method: M)
where
    UDM: UserDataMethods<T>,
    M: Fn(&Lua, &T, A) -> mlua::Result<R> + MaybeSend + 'static,
    A: FromLuaMulti,
    R: IntoLuaMulti,
{
    methods.add_method(name, method);
}

/// Register a non-public mutable synchronous `UserData` method.
pub fn internal_method_mut<T, UDM, M, A, R>(methods: &mut UDM, name: &str, method: M)
where
    UDM: UserDataMethods<T>,
    M: FnMut(&Lua, &mut T, A) -> mlua::Result<R> + MaybeSend + 'static,
    A: FromLuaMulti,
    R: IntoLuaMulti,
{
    methods.add_method_mut(name, method);
}

/// Register a non-public asynchronous `UserData` method.
pub fn internal_async_method<T: 'static, UDM, M, A, MR, R>(methods: &mut UDM, name: &str, method: M)
where
    UDM: UserDataMethods<T>,
    M: Fn(Lua, mlua::UserDataRef<T>, A) -> MR + MaybeSend + 'static,
    A: FromLuaMulti,
    MR: Future<Output = mlua::Result<R>> + MaybeSend + 'static,
    R: IntoLuaMulti,
{
    methods.add_async_method(name, method);
}

/// Register a `UserData` metamethod.
pub fn meta_method<T, UDM, M, A, R>(methods: &mut UDM, name: impl Into<String>, method: M)
where
    UDM: UserDataMethods<T>,
    M: Fn(&Lua, &T, A) -> mlua::Result<R> + MaybeSend + 'static,
    A: FromLuaMulti,
    R: IntoLuaMulti,
{
    methods.add_meta_method(name, method);
}

/// Register a mutable `UserData` metamethod.
pub fn meta_method_mut<T, UDM, M, A, R>(methods: &mut UDM, name: impl Into<String>, method: M)
where
    UDM: UserDataMethods<T>,
    M: FnMut(&Lua, &mut T, A) -> mlua::Result<R> + MaybeSend + 'static,
    A: FromLuaMulti,
    R: IntoLuaMulti,
{
    methods.add_meta_method_mut(name, method);
}

/// Eagerly trigger `T::register` on `lua` so `UserData` method registrations are recorded
/// without constructing an instance of `T`.
pub fn register_userdata<T: UserData + 'static>(lua: &Lua) -> mlua::Result<()> {
    lua.register_userdata_type::<T>(<T as UserData>::register)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Probe;
    impl mlua::UserData for Probe {
        fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
            sync_method(methods, "mare.Probe", "check", |_, _, s: String| Ok(s));
            sync_method(methods, "mare.Probe", "fail", |_, _, ()| -> mlua::Result<()> {
                Err(mlua::Error::runtime("mare.Probe:fail: nope"))
            });
            async_method(methods, "mare.Probe", "later", |_, _, s: String| async move { Ok(s) });
        }
    }

    /// #855: errors from `UserData` methods read like the ones from functions, without the mlua
    /// stack traceback.
    #[tokio::test]
    async fn userdata_method_errors_carry_no_stack_traceback() {
        let lua = Lua::new();
        lua.globals().set("P", Probe).unwrap();
        let errs: Vec<String> = lua
            .load(
                r#"
                local out = {}
                for _, f in ipairs({
                    function() return P:check() end,
                    function() return P:fail() end,
                    function() return P:later({}) end,
                    function() return P.check(nil, "x") end,
                    function() return P.later(nil, "x") end,
                }) do
                    local ok, e = pcall(f)
                    assert(not ok)
                    out[#out + 1] = tostring(e)
                end
                return out
                "#,
            )
            .call_async(())
            .await
            .unwrap();
        for e in &errs {
            assert!(!e.contains("stack traceback") && !e.contains("runtime error"), "{e}");
        }
        assert!(errs[0].trim_end().starts_with("mare.Probe:check: bad argument"), "{}", errs[0]);
        assert_eq!(errs[1].trim_end(), "mare.Probe:fail: nope");
        assert!(errs[2].trim_end().starts_with("mare.Probe:later: bad argument"), "{}", errs[2]);
        assert_eq!(errs[3].trim_end(), "mare.Probe:check: bad self (expected mare.Probe, got nil; call it with `:`)");
        assert!(errs[4].trim_end().starts_with("mare.Probe:later: bad self"), "{}", errs[4]);
    }

    #[test]
    fn public_and_scoped_registrations_populate_manifest_without_leaking_internals() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        set_sync_fn(&lua, &tbl, "mare.reg_test", "sync_op", |_, ()| Ok(true)).unwrap();
        set_async_fn(&lua, &tbl, "mare.reg_test", "async_op", |_, ()| async { Ok(true) }).unwrap();
        let _priv = internal_async_fn(&lua, |_, ()| async { Ok(()) }).unwrap();
        let _worker = worker_async_fn(&lua, |_, ()| async { Ok(()) }).unwrap();
        let _tst = test_async_fn(&lua, |_, ()| async { Ok(()) }).unwrap();
        let _svc = service_async_fn(&lua, "reg_svc", "get", |_, ()| async { Ok(()) }).unwrap();

        let vm = vm_manifest_kinds(&lua);
        assert_eq!(vm.get("mare.reg_test.sync_op"), Some(&CallableKind::Sync));
        assert_eq!(vm.get("mare.reg_test.async_op"), Some(&CallableKind::Async));
        assert_eq!(vm.len(), 2);

        let proc_snap = snapshot();
        assert_eq!(proc_snap.get("mare.reg_test.sync_op"), Some(&CallableKind::Sync));
        assert_eq!(proc_snap.get("mare.reg_test.async_op"), Some(&CallableKind::Async));
        assert_eq!(service_snapshot().get(&("reg_svc".to_string(), "get".to_string())), Some(&CallableKind::Async));

        // Same-VM conflicting sync + async registration on the same public name marks Conflict.
        let _ = sync_fn(&lua, "mare.reg_test.conflict", |_, ()| Ok(())).unwrap();
        let _ = async_fn(&lua, "mare.reg_test.conflict", |_, ()| async { Ok(()) }).unwrap();
        assert_eq!(vm_manifest_kinds(&lua).get("mare.reg_test.conflict"), Some(&CallableKind::Conflict));
        assert_eq!(snapshot().get("mare.reg_test.conflict"), Some(&CallableKind::Conflict));

        // Across distinct frontends, any async implementation upgrades the merged surface to Async.
        let vm_a = BTreeMap::from([("ui.shared".to_string(), CallableKind::Sync)]);
        let vm_b = BTreeMap::from([("ui.shared".to_string(), CallableKind::Async)]);
        let merged = merge_frontend_manifests([&vm_a, &vm_b], &BTreeMap::new());
        assert_eq!(merged.get("ui.shared"), Some(&CallableKind::Async));

        // wrapped_async_fn rejects wrappers that discard the registered async core.
        let rejected = wrapped_async_fn(
            &lua,
            "mare.reg_test.bad_wrap",
            |_, ()| async { Ok(()) },
            |lua, _core| lua.load("return function() end").eval(),
        );
        assert!(rejected.is_err(), "uncoupled wrapper must be refused");
        assert!(!vm_manifest_kinds(&lua).contains_key("mare.reg_test.bad_wrap"));
    }
}
