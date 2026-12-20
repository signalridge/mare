//! Public recovery storage with owned local backends and best-effort age maintenance.
pub(crate) mod local;

use mare_shared::lua::rt_err;
mod bytes;
use mlua::{Lua, Table};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Duration,
};

fn digest(bytes: &[u8]) -> String {
    crate::hash::sha256_hex(bytes)
}
fn owner_key(owner: &str) -> String {
    digest(owner.as_bytes())
}
fn current_session_owner(lua: &Lua) -> Option<String> {
    if let Some(ctx) = mare_shared::exec_ctx::current(lua)
        && let mlua::Value::String(s) = mare_shared::exec_ctx::field(&ctx, "session_id")
        && let Ok(sid) = s.to_str()
        && !sid.is_empty()
    {
        return Some(sid.to_owned());
    }
    crate::peers::session_cell(lua).get().filter(|s| !s.is_empty())
}
pub(super) fn resolve_read_or_delete_owner(lua: &Lua, opts: Option<&Table>) -> Result<String, (&'static str, String)> {
    let in_exec_ctx = mare_shared::exec_ctx::current(lua).is_some();
    let active_owner = current_session_owner(lua);
    if let Some(o) = opts {
        match o.get::<mlua::Value>("session_id") {
            Ok(mlua::Value::Nil) => {}
            Ok(mlua::Value::String(s)) => {
                let sid = s.to_str().map_err(|e| ("invalid_arguments", e.to_string()))?;
                if sid.is_empty() {
                    return Err(("invalid_arguments", "spill session_id must be non-empty".into()));
                }
                if in_exec_ctx && active_owner.as_deref() != Some(sid.as_ref()) {
                    return Err(("denied", "spill session_id override is not allowed inside a confined call".into()));
                }
                return Ok(sid.to_owned());
            }
            Ok(_) => return Err(("invalid_arguments", "spill session_id must be a string".into())),
            Err(e) => return Err(("invalid_arguments", e.to_string())),
        }
    }
    active_owner.ok_or_else(|| ("spill.unknown_spill", "spill requires an active session".into()))
}
pub(super) fn parse_spill_args(
    args: mlua::MultiValue,
    what: &str,
    allow_opts: bool,
) -> Result<(String, Option<Table>), (&'static str, String)> {
    let mut iter = args.into_iter();
    let Some(mlua::Value::String(first)) = iter.next() else {
        return Err(("invalid_arguments", format!("{what} requires a spill_id string")));
    };
    let spill_id = first.to_str().map_err(|e| ("invalid_arguments", e.to_string()))?.to_owned();
    let opts = match iter.next() {
        None | Some(mlua::Value::Nil) => None,
        Some(mlua::Value::Table(t)) if allow_opts => Some(t),
        Some(_) => {
            return Err((
                "invalid_arguments",
                if allow_opts { format!("{what} takes (spill_id, opts?)") } else { format!("{what} takes (spill_id)") },
            ));
        }
    };
    if iter.next().is_some() {
        return Err(("invalid_arguments", format!("{what}: too many positional arguments")));
    }
    Ok((spill_id, opts))
}
pub(super) fn opt_nonneg_u64(opts: Option<&Table>, key: &str) -> Result<Option<u64>, (&'static str, String)> {
    let Some(o) = opts else {
        return Ok(None);
    };
    match o.get::<mlua::Value>(key).map_err(|e| ("invalid_arguments", e.to_string()))? {
        mlua::Value::Nil => Ok(None),
        mlua::Value::Integer(n) if n >= 0 => Ok(Some(n as u64)),
        _ => Err(("invalid_arguments", format!("spill option `{key}` must be a non-negative integer"))),
    }
}
pub(super) fn opt_nonneg_usize(opts: Option<&Table>, key: &str) -> Result<Option<usize>, (&'static str, String)> {
    match opt_nonneg_u64(opts, key)? {
        None => Ok(None),
        Some(n) => usize::try_from(n)
            .map(Some)
            .map_err(|_| ("invalid_arguments", format!("spill option `{key}` is out of range"))),
    }
}
pub(super) fn coded_result(lua: &Lua, code: &str, message: &str) -> mlua::Result<(bool, mlua::Value)> {
    let err = mare_shared::lua_error::error_value(lua, code, message, mlua::Value::Nil)?;
    Ok((false, mlua::Value::Table(err)))
}
fn encode_segment(raw: &str) -> String {
    if raw.is_empty() {
        return "~".to_owned();
    }
    if raw == "." {
        return "~002E".to_owned();
    }
    if raw == ".." {
        return "~002E~002E".to_owned();
    }
    let mut out = String::new();
    for unit in raw.encode_utf16() {
        let token = match u8::try_from(unit) {
            Ok(b) if b != b'~' && (b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) => {
                String::from(b as char)
            }
            _ => format!("~{unit:04X}"),
        };
        if out.len() + token.len() > 120 {
            break;
        }
        out.push_str(&token);
    }
    if out.is_empty() { "~".to_owned() } else { out }
}
pub(super) fn valid_stem(stem: &str) -> bool {
    if uuid::Uuid::parse_str(stem).is_ok_and(|value| value.to_string() == stem) {
        return true;
    }
    if stem.len() <= 37 || !stem.is_char_boundary(36) || stem.as_bytes()[36] != b'-' {
        return false;
    }
    let uuid_part = &stem[..36];
    let seg = &stem[37..];
    uuid::Uuid::parse_str(uuid_part).is_ok_and(|value| value.to_string() == uuid_part)
        && !seg.is_empty()
        && seg.len() <= 160
        && seg != "."
        && seg != ".."
        && seg.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'~'))
}
fn stem_for(suggested_name: Option<&str>) -> String {
    let id = uuid::Uuid::new_v4();
    let Some(raw) = suggested_name else {
        return id.to_string();
    };
    let base = raw.strip_suffix(".txt").unwrap_or(raw);
    format!("{id}-{}", encode_segment(base))
}
fn parse_spill_id(base: &Path, spill_id: &str) -> Result<(String, String, PathBuf), (&'static str, String)> {
    let (key, id) = spill_id.split_once(':').ok_or_else(|| ("invalid_arguments", "invalid spill_id".into()))?;
    if !valid_stem(id) || key.len() != 64 || !key.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(("invalid_arguments", "invalid spill_id".into()));
    }
    Ok((key.to_owned(), id.to_owned(), base.join(key).join(format!("{id}.txt"))))
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct OwnershipState {
    #[serde(default)]
    parents: HashMap<String, String>,
    #[serde(default)]
    revoked: HashMap<String, HashSet<String>>,
    #[serde(default)]
    deleted_sessions: HashSet<String>,
}

impl OwnershipState {
    fn state_path(base: &Path) -> PathBuf {
        base.join(".ownership.json")
    }

    fn lock_path(base: &Path) -> PathBuf {
        base.join(".ownership.lock")
    }

    /// Load the ownership state; a missing file is the empty state. Unreadable or malformed state
    /// is an error so mutations never overwrite it with an empty state.
    fn load_if_exists(base: &Path) -> Result<Self, (&'static str, String)> {
        let bytes = match fs::read(Self::state_path(base)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(("io", format!("spill ownership state unreadable: {e}"))),
        };
        serde_json::from_slice(&bytes).map_err(|e| ("corrupt", format!("spill ownership state is malformed: {e}")))
    }

    fn save(&self, base: &Path) -> mlua::Result<()> {
        plain_dir(base).map_err(rt_err)?;
        let data = serde_json::to_vec(self).map_err(rt_err)?;
        let tmp = base.join(format!(".ownership.tmp.{}", uuid::Uuid::new_v4()));
        let mut f = mare_shared::private::create_new(&tmp).map_err(rt_err)?;
        if let Err(e) = f.write_all(&data).and_then(|()| f.sync_all()) {
            let _ = fs::remove_file(&tmp);
            return Err(rt_err(e));
        }
        drop(f);
        if let Err(e) = mare_shared::paths::replace_durable(&tmp, &Self::state_path(base)) {
            let _ = fs::remove_file(&tmp);
            return Err(rt_err(e));
        }
        Ok(())
    }
}

fn lock_ownership(base: &Path) -> mlua::Result<mare_shared::private::LockGuard> {
    plain_dir(base).map_err(rt_err)?;
    mare_shared::private::lock_file_blocking(
        &OwnershipState::lock_path(base),
        Some(Duration::from_secs(10)),
        Duration::from_millis(5),
        true,
        None,
    )
    .map_err(|e| rt_err(format!("spill ownership lock failed: {e:?}")))
}

fn coded_err((code, message): (&'static str, String)) -> mlua::Error {
    mlua::Error::external(mare_shared::errors::Coded { code, message })
}

fn open_sessions_index() -> Option<mare_store::index::Shared> {
    let dir = mare_shared::paths::sessions_dir();
    if !dir.join("index.sqlite").exists() {
        return None;
    }
    mare_store::index::shared(&dir).ok()
}

fn resolve_ancestor_keys(
    owner: &str,
    ownership: &OwnershipState,
    index: Option<&mare_store::index::Shared>,
) -> HashSet<String> {
    let me = owner_key(owner);
    let mut ancestors = HashSet::new();
    let mut visited = HashSet::from([me.clone()]);
    let mut key_queue = VecDeque::from([me]);
    let mut sid_queue = VecDeque::from([owner.to_owned()]);

    let mut steps = 0usize;
    while (!sid_queue.is_empty() || !key_queue.is_empty()) && steps < 1000 {
        while let Some(sid) = sid_queue.pop_front() {
            steps += 1;
            if steps >= 1000 {
                break;
            }
            if let Some(idx) = index
                && let Ok(rows) = idx.lock().unwrap_or_else(|e| e.into_inner()).rows_by_keys(&[sid.as_str()], &[])
                && let Some(parent_sid) = rows.first().and_then(|r| r.parent_session_id.as_deref())
            {
                let pk = owner_key(parent_sid);
                if visited.insert(pk.clone()) {
                    ancestors.insert(pk.clone());
                    key_queue.push_back(pk);
                    sid_queue.push_back(parent_sid.to_owned());
                }
            }
        }
        while let Some(k) = key_queue.pop_front() {
            steps += 1;
            if steps >= 1000 {
                break;
            }
            if let Some(pk) = ownership.parents.get(&k)
                && visited.insert(pk.clone())
            {
                ancestors.insert(pk.clone());
                key_queue.push_back(pk.clone());
            }
        }
    }
    ancestors
}

fn build_children_map(
    ownership: &OwnershipState,
    index: Option<&mare_store::index::Shared>,
) -> HashMap<String, Vec<String>> {
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    for (child_k, parent_k) in &ownership.parents {
        children.entry(parent_k.clone()).or_default().push(child_k.clone());
    }
    if let Some(idx) = index
        && let Ok(links) = idx.lock().unwrap_or_else(|e| e.into_inner()).parent_links(100_000)
    {
        for (session_id, parent_sid) in links {
            children.entry(owner_key(&parent_sid)).or_default().push(owner_key(&session_id));
        }
    }
    children
}

fn has_surviving_other_owners_with_children(
    target_key: &str,
    spill_id: &str,
    exclude_key: &str,
    ownership: &OwnershipState,
    children: &HashMap<String, Vec<String>>,
) -> bool {
    let revoked = ownership.revoked.get(spill_id);
    let mut seen = HashSet::from([target_key.to_owned()]);
    let mut queue = VecDeque::from([target_key.to_owned()]);
    while let Some(k) = queue.pop_front() {
        if k != exclude_key && !ownership.deleted_sessions.contains(&k) && !revoked.is_some_and(|r| r.contains(&k)) {
            return true;
        }
        if let Some(kids) = children.get(&k) {
            for kid in kids {
                if seen.insert(kid.clone()) {
                    queue.push_back(kid.clone());
                }
            }
        }
    }
    false
}

fn has_surviving_other_owners(
    target_key: &str,
    spill_id: &str,
    exclude_key: &str,
    ownership: &OwnershipState,
    index: Option<&mare_store::index::Shared>,
) -> bool {
    let children = build_children_map(ownership, index);
    has_surviving_other_owners_with_children(target_key, spill_id, exclude_key, ownership, &children)
}

pub(super) fn resolve_read_path(base: &Path, owner: &str, spill_id: &str) -> Result<PathBuf, (&'static str, String)> {
    let (target_key, _stem, path) = parse_spill_id(base, spill_id)?;
    let me = owner_key(owner);
    let ownership = OwnershipState::load_if_exists(base)?;
    if ownership.revoked.get(spill_id).is_some_and(|s| s.contains(&me)) {
        return Err(("spill.unknown_spill", "spill object not found".into()));
    }
    if target_key == me
        || resolve_ancestor_keys(owner, &ownership, open_sessions_index().as_ref()).contains(&target_key)
    {
        return Ok(path);
    }
    Err(("spill.unknown_spill", "spill object does not belong to this session".into()))
}

#[cfg(test)]
fn path_for_spill_id(base: &Path, owner: &str, spill_id: &str) -> Result<PathBuf, (&'static str, String)> {
    resolve_read_path(base, owner, spill_id)
}

fn share_ownership(base: &Path, source_id: &str, fork_id: &str) -> mlua::Result<()> {
    if source_id.is_empty() || fork_id.is_empty() || source_id == fork_id {
        return Ok(());
    }
    let _guard = lock_ownership(base)?;
    let mut ownership = OwnershipState::load_if_exists(base).map_err(coded_err)?;
    let src_key = owner_key(source_id);
    let fork_key = owner_key(fork_id);
    ownership.parents.insert(fork_key.clone(), src_key.clone());
    ownership.deleted_sessions.remove(&fork_key);
    for revoked_owners in ownership.revoked.values_mut() {
        if revoked_owners.contains(&src_key) {
            revoked_owners.insert(fork_key.clone());
        }
    }
    ownership.save(base)
}

fn release_session_ownership(base: &Path, session_id: &str) -> mlua::Result<()> {
    if session_id.is_empty() {
        return Ok(());
    }
    if !OwnershipState::state_path(base).exists() {
        return Ok(());
    }
    let _guard = lock_ownership(base)?;
    let mut ownership = OwnershipState::load_if_exists(base).map_err(coded_err)?;
    let me = owner_key(session_id);
    ownership.deleted_sessions.insert(me.clone());
    let children = build_children_map(&ownership, open_sessions_index().as_ref());
    let candidate_ids: Vec<String> = ownership.revoked.keys().cloned().collect();
    for spill_id in candidate_ids {
        match parse_spill_id(base, &spill_id) {
            Ok((target_key, _stem, path)) => {
                if fs::symlink_metadata(&path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                    ownership.revoked.remove(&spill_id);
                } else if !has_surviving_other_owners_with_children(&target_key, &spill_id, &me, &ownership, &children)
                {
                    let _ = fs::remove_file(&path);
                    ownership.revoked.remove(&spill_id);
                }
            }
            Err(_) => {
                ownership.revoked.remove(&spill_id);
            }
        }
    }
    ownership.save(base)
}

fn delete_spill_for_owner(base: &Path, owner: &str, spill_id: &str) -> Result<(), (&'static str, String)> {
    let (target_key, _stem, path) = parse_spill_id(base, spill_id)?;
    let me = owner_key(owner);
    let ownership_exists = OwnershipState::state_path(base).exists();
    let _guard = lock_ownership(base).map_err(|e| ("spill.unknown_spill", e.to_string()))?;
    let mut ownership = OwnershipState::load_if_exists(base)?;
    if ownership.revoked.get(spill_id).is_some_and(|s| s.contains(&me)) {
        return Err(("spill.unknown_spill", "spill object not found".into()));
    }
    let index = open_sessions_index();
    if target_key != me && !resolve_ancestor_keys(owner, &ownership, index.as_ref()).contains(&target_key) {
        return Err(("spill.unknown_spill", "spill object does not belong to this session".into()));
    }
    validate(base, &path).map_err(unknown_spill_err)?;
    if has_surviving_other_owners(&target_key, spill_id, &me, &ownership, index.as_ref()) {
        ownership.revoked.entry(spill_id.to_owned()).or_default().insert(me);
        ownership.save(base).map_err(|e| ("spill.unknown_spill", e.to_string()))?;
        return Ok(());
    }
    fs::remove_file(&path).map_err(unknown_spill_err)?;
    if ownership_exists && ownership.revoked.remove(spill_id).is_some() {
        ownership.save(base).map_err(|e| ("spill.unknown_spill", e.to_string()))?;
    }
    Ok(())
}
fn root() -> PathBuf {
    mare_shared::paths::state_dir().join("spill-results")
}
fn plain_dir(path: &Path) -> std::io::Result<()> {
    mare_shared::private::create_dir_all(path)?;
    if fs::symlink_metadata(path)?.file_type().is_symlink() || !fs::metadata(path)?.is_dir() {
        return Err(std::io::Error::other("spill directory is not a plain directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let metadata = fs::metadata(path)?;
        // Refuse an existing public/unowned directory instead of exposing recovery text.
        // SAFETY: geteuid takes no pointers and has no preconditions.
        let uid = unsafe { libc::geteuid() };
        if metadata.permissions().mode() & 0o077 != 0 || metadata.uid() != uid {
            return Err(std::io::Error::other("spill directory must be private and owned by this user"));
        }
    }
    #[cfg(windows)]
    mare_shared::private::check(path).map_err(std::io::Error::other)?;
    Ok(())
}
#[cfg(test)]
type BlockingHook = Box<dyn FnOnce() + Send>;
#[cfg(test)]
type ScopedHookSlot = std::sync::Mutex<Vec<(PathBuf, BlockingHook)>>;
#[cfg(test)]
static BLOCKING_IO_HOOK: ScopedHookSlot = std::sync::Mutex::new(Vec::new());
#[cfg(test)]
static PENDING_DROP_HOOK: ScopedHookSlot = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
struct HookGuard {
    slot: &'static ScopedHookSlot,
    root: PathBuf,
}
#[cfg(test)]
impl Drop for HookGuard {
    fn drop(&mut self) {
        self.slot.lock().unwrap_or_else(|e| e.into_inner()).retain(|(root, _)| root != &self.root);
    }
}

#[cfg(test)]
fn install_test_hook(slot: &'static ScopedHookSlot, root: PathBuf, hook: BlockingHook) -> HookGuard {
    slot.lock().unwrap_or_else(|e| e.into_inner()).push((root.clone(), hook));
    HookGuard { slot, root }
}

#[cfg(test)]
fn fire_test_hook(slot: &ScopedHookSlot, matches: impl Fn(&Path) -> bool) {
    let hook = {
        let mut hooks = slot.lock().unwrap_or_else(|e| e.into_inner());
        hooks.iter().position(|(root, _)| matches(root)).map(|idx| hooks.swap_remove(idx).1)
    };
    if let Some(hook) = hook {
        hook();
    }
}

fn validate(base: &Path, path: &Path) -> mlua::Result<()> {
    #[cfg(test)]
    fire_test_hook(&BLOCKING_IO_HOOK, |root| root == base);
    let parent = path.parent().ok_or_else(|| rt_err("invalid spill path"))?;
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let owner = parent.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if parent.parent() != Some(base)
        || owner.len() != 64
        || !owner.bytes().all(|c| c.is_ascii_hexdigit())
        || !name.ends_with(".txt")
        || !valid_stem(name.trim_end_matches(".txt"))
    {
        return Err(rt_err("not a managed spill path"));
    }
    local::trusted_root(base).map_err(rt_err)?;
    local::trusted_directory(parent, true).map_err(rt_err)?;
    for p in [base, parent, path] {
        if fs::symlink_metadata(p).map_err(rt_err)?.file_type().is_symlink() {
            return Err(rt_err("spill symlinks are refused"));
        }
    }
    let metadata = fs::metadata(path).map_err(rt_err)?;
    if !metadata.is_file() {
        return Err(rt_err("spill must be a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // SAFETY: geteuid has no preconditions.
        if metadata.nlink() != 1
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.permissions().mode() & 0o077 != 0
        {
            return Err(rt_err("spill files must be private, user owned and have one link"));
        }
    }
    Ok(())
}
fn check(lua: &Lua, path: &Path, read: bool) -> mlua::Result<()> {
    let active = crate::exec_ctx::active(lua)?;
    if read && let Some(a) = &active {
        return crate::exec_ctx::check_with(lua, a, "read", &path.to_string_lossy());
    }
    let policy =
        active.map(|a| a.policy).or_else(|| crate::ossandbox::enforce_ceiling(lua, crate::ossandbox::current(lua)));
    if let Some(p) = policy {
        let allowed = if read { p.can_read(path) } else { p.can_write_deny_read(path) };
        if !allowed {
            return Err(rt_err("sandbox: spill access denied"));
        }
    }
    Ok(())
}
#[cfg(test)]
fn save(base: &Path, owner: &str, text: &[u8]) -> mlua::Result<PathBuf> {
    save_with_name(base, owner, text, None)
}
fn save_with_name(base: &Path, owner: &str, text: &[u8], suggested_name: Option<&str>) -> mlua::Result<PathBuf> {
    #[cfg(test)]
    fire_test_hook(&BLOCKING_IO_HOOK, |root| root == base);
    if owner.is_empty() {
        return Err(rt_err("spill requires a session id"));
    }
    plain_dir(base).map_err(rt_err)?;
    local::trusted_root(base).map_err(rt_err)?;
    let dir = base.join(owner_key(owner));
    plain_dir(&dir).map_err(rt_err)?;
    let path = dir.join(format!("{}.txt", stem_for(suggested_name)));
    let mut file = mare_shared::private::create_new(&path).map_err(rt_err)?;
    let written = file.write_all(text).and_then(|()| file.sync_all());
    #[cfg(unix)]
    let written = written.and_then(|()| fs::File::open(&dir)?.sync_all());
    if let Err(e) = written {
        let _ = fs::remove_file(&path);
        return Err(rt_err(e));
    }
    Ok(path)
}
fn open_read(path: &Path) -> mlua::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = opts.open(path).map_err(rt_err)?;
    let metadata = file.metadata().map_err(rt_err)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(rt_err("spill must be a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(rt_err("spill hardlinks are refused"));
        }
    }
    Ok(file)
}
fn unknown_spill_err<E: std::fmt::Display>(err: E) -> (&'static str, String) {
    let raw = err.to_string();
    let trimmed = raw.strip_prefix("runtime error: ").unwrap_or(&raw);
    let clean = match trimmed.rfind(" (os error ") {
        Some(idx) if trimmed.ends_with(')') => &trimmed[..idx],
        _ => trimmed,
    };
    let msg = if clean.contains("No such file") || clean.contains("not found") || clean.contains("cannot find") {
        "spill object not found".to_string()
    } else {
        clean.to_string()
    };
    ("spill.unknown_spill", msg)
}

fn page(path: &Path, offset: usize, limit: usize, cursor: u64) -> Result<(String, bool, u64), (&'static str, String)> {
    if offset == 0 || limit == 0 || limit > 2000 {
        return Err(("invalid_arguments", "spill read requires offset >= 1 and limit 1..2000".into()));
    }
    let file = open_read(path).map_err(unknown_spill_err)?;
    let mut reader = BufReader::new(file);
    reader.seek(SeekFrom::Start(cursor)).map_err(unknown_spill_err)?;
    let mut position = cursor;
    let mut out = Vec::new();
    let mut line = 1;
    // Scan with bounded buffers even when the file contains a single very long line.
    loop {
        let chunk = reader.fill_buf().map_err(unknown_spill_err)?;
        if chunk.is_empty() {
            let text = String::from_utf8(out).map_err(|e| ("invalid_arguments", e.to_string()))?;
            return Ok((text, false, position));
        }
        let mut used = 0;
        for &b in chunk {
            if line >= offset {
                if line >= offset.saturating_add(limit) || out.len() >= 50 * 1024 {
                    let valid = match std::str::from_utf8(&out) {
                        Ok(_) => out.len(),
                        Err(e) if e.error_len().is_none() => e.valid_up_to(),
                        Err(_) => return Err(("invalid_arguments", "spill cursor must be a UTF-8 boundary".into())),
                    };
                    let next = position + used as u64 - (out.len() - valid) as u64;
                    out.truncate(valid);
                    return Ok((String::from_utf8_lossy(&out).into_owned(), true, next));
                }
                out.push(b);
            }
            used += 1;
            if b == b'\n' {
                line += 1;
            }
        }
        reader.consume(used);
        position += used as u64;
    }
}
/// A canceled save must not leak an unadvertised file after its blocking worker finishes.
struct PendingFile(Option<PathBuf>);
impl Drop for PendingFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            #[cfg(test)]
            fire_test_hook(&PENDING_DROP_HOOK, |root| path.starts_with(root));
            let _ = fs::remove_file(path);
        }
    }
}
fn current_scope(lua: &Lua, opts: &Option<Table>) -> mlua::Result<local::Scope> {
    let policy = crate::exec_ctx::active(lua)?
        .map(|a| a.policy)
        .or_else(|| crate::ossandbox::enforce_ceiling(lua, crate::ossandbox::current(lua)));
    let context = mare_shared::exec_ctx::current(lua);
    if let Some(opts) = opts
        && !opts.get::<mlua::Value>("cancel")?.is_nil()
        && crate::task::opt_token(&Some(opts.clone())).is_none()
    {
        return Err(rt_err("spill cancel must be a cancellation token"));
    }
    let cancel = crate::task::opt_token(opts).or_else(|| crate::task::opt_token(&context));
    Ok(local::Scope { policy, cancel })
}

#[derive(Clone, Debug, Default)]
pub(super) struct SaveOpts {
    pub suggested_name: Option<String>,
    pub source: Option<SaveSource>,
    pub max_bytes: Option<u64>,
}

#[derive(Clone, Debug)]
pub(super) enum SaveSource {
    Tool { tool_name: String, tool_call_id: String, label: String },
    SessionReference { session_id: String, label: String },
}

fn non_empty_string(tbl: &Table, key: &str, what: &str) -> mlua::Result<String> {
    let val = tbl.get::<Option<String>>(key)?.ok_or_else(|| rt_err(format!("{what}: missing {key}")))?;
    if val.is_empty() {
        return Err(rt_err(format!("{what}: empty {key}")));
    }
    Ok(val)
}

fn parse_source(tbl: &Table) -> mlua::Result<SaveSource> {
    let kind = non_empty_string(tbl, "kind", "invalid spill source")?;
    match kind.as_str() {
        "tool" => {
            for item in tbl.clone().pairs::<String, mlua::Value>() {
                let (k, _) = item?;
                if !matches!(k.as_str(), "kind" | "tool_name" | "tool_call_id" | "label") {
                    return Err(rt_err(format!("unknown spill tool source field: {k}")));
                }
            }
            let tool_name = non_empty_string(tbl, "tool_name", "invalid spill tool source")?;
            let tool_call_id = non_empty_string(tbl, "tool_call_id", "invalid spill tool source")?;
            let label = match tbl.get::<Option<String>>("label")? {
                Some(s) if s.is_empty() => return Err(rt_err("invalid spill tool source: empty label")),
                Some(s) => s,
                None => "result".to_owned(),
            };
            Ok(SaveSource::Tool { tool_name, tool_call_id, label })
        }
        "session-reference" => {
            for item in tbl.clone().pairs::<String, mlua::Value>() {
                let (k, _) = item?;
                if !matches!(k.as_str(), "kind" | "session_id" | "label") {
                    return Err(rt_err(format!("unknown spill session-reference source field: {k}")));
                }
            }
            let session_id = non_empty_string(tbl, "session_id", "invalid spill session-reference source")?;
            let label = non_empty_string(tbl, "label", "invalid spill session-reference source")?;
            Ok(SaveSource::SessionReference { session_id, label })
        }
        _ => Err(rt_err(format!("invalid spill source kind: {kind}"))),
    }
}

pub(super) fn parse_save_opts_ex(opts: Option<&Table>, allow_max_bytes: bool) -> mlua::Result<SaveOpts> {
    let Some(opts) = opts else {
        return Ok(SaveOpts::default());
    };
    for item in opts.clone().pairs::<String, mlua::Value>() {
        let (key, _) = item?;
        if !matches!(key.as_str(), "suggested_name" | "source" | "backend") && !(allow_max_bytes && key == "max_bytes")
        {
            return Err(rt_err(format!("unknown spill save option: {key}")));
        }
    }
    let suggested_name = opts.get::<Option<String>>("suggested_name")?;
    let source = match opts.get::<mlua::Value>("source")? {
        mlua::Value::Nil => None,
        mlua::Value::Table(t) => Some(parse_source(&t)?),
        _ => return Err(rt_err("spill source must be a table")),
    };
    let max_bytes =
        if allow_max_bytes { opt_nonneg_u64(Some(opts), "max_bytes").map_err(|(_, m)| rt_err(m))? } else { None };
    Ok(SaveOpts { suggested_name, source, max_bytes })
}

pub(super) fn parse_save_opts(opts: Option<&Table>) -> mlua::Result<SaveOpts> {
    parse_save_opts_ex(opts, false)
}

const fn utf8_char_width(b: u8) -> usize {
    if b < 0x80 {
        1
    } else if b & 0xE0 == 0xC0 {
        2
    } else if b & 0xF0 == 0xE0 {
        3
    } else if b & 0xF8 == 0xF0 {
        4
    } else {
        0
    }
}

fn validate_utf8_chunk(carry: &mut [u8; 4], carry_len: &mut usize, chunk: &[u8]) -> Result<(), ()> {
    let mut rest = chunk;
    if *carry_len > 0 {
        let need = utf8_char_width(carry[0]);
        if need == 0 {
            return Err(());
        }
        let take = (need - *carry_len).min(rest.len());
        carry[*carry_len..*carry_len + take].copy_from_slice(&rest[..take]);
        *carry_len += take;
        rest = &rest[take..];
        if *carry_len < need {
            return match std::str::from_utf8(&carry[..*carry_len]) {
                Ok(_) => {
                    *carry_len = 0;
                    Ok(())
                }
                Err(e) if e.error_len().is_none() => Ok(()),
                Err(_) => Err(()),
            };
        }
        if std::str::from_utf8(&carry[..*carry_len]).is_err() {
            return Err(());
        }
        *carry_len = 0;
    }
    match std::str::from_utf8(rest) {
        Ok(_) => Ok(()),
        Err(e) if e.error_len().is_none() => {
            let rem = &rest[e.valid_up_to()..];
            carry[..rem.len()].copy_from_slice(rem);
            *carry_len = rem.len();
            Ok(())
        }
        Err(_) => Err(()),
    }
}

fn save_from_file(
    base: &Path,
    owner: &str,
    src_path: &Path,
    suggested_name: Option<&str>,
    max_bytes: Option<u64>,
) -> Result<(PathBuf, u64), (&'static str, String)> {
    #[cfg(test)]
    fire_test_hook(&BLOCKING_IO_HOOK, |root| root == base);
    if owner.is_empty() {
        return Err(("invalid_arguments", "spill requires a session id".into()));
    }
    let mut src = open_read(src_path).map_err(|e| ("invalid_arguments", e.to_string()))?;
    let meta = src.metadata().map_err(|e| ("invalid_arguments", e.to_string()))?;
    if let Some(limit) = max_bytes
        && meta.len() > limit
    {
        return Err(("invalid_arguments", format!("spill file exceeds {limit}-byte limit")));
    }
    plain_dir(base).map_err(|e| ("io_failed", e.to_string()))?;
    local::trusted_root(base).map_err(|e| ("io_failed", e.to_string()))?;
    let dir = base.join(owner_key(owner));
    plain_dir(&dir).map_err(|e| ("io_failed", e.to_string()))?;
    let dest_path = dir.join(format!("{}.txt", stem_for(suggested_name)));
    let mut dest = mare_shared::private::create_new(&dest_path).map_err(|e| ("io_failed", e.to_string()))?;
    let mut pending = PendingFile(Some(dest_path.clone()));
    let mut buf = [0u8; 64 * 1024];
    let mut carry = [0u8; 4];
    let mut carry_len = 0usize;
    let mut total = 0u64;
    loop {
        let n = src.read(&mut buf).map_err(|e| ("io_failed", e.to_string()))?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if let Some(limit) = max_bytes
            && total > limit
        {
            return Err(("invalid_arguments", format!("spill file exceeds {limit}-byte limit")));
        }
        if validate_utf8_chunk(&mut carry, &mut carry_len, &buf[..n]).is_err() {
            return Err(("invalid_arguments", "stream did not contain valid UTF-8".into()));
        }
        dest.write_all(&buf[..n]).map_err(|e| ("io_failed", e.to_string()))?;
    }
    if carry_len != 0 {
        return Err(("invalid_arguments", "stream did not contain valid UTF-8".into()));
    }
    dest.sync_all().map_err(|e| ("io_failed", e.to_string()))?;
    #[cfg(unix)]
    fs::File::open(&dir).and_then(|d| d.sync_all()).map_err(|e| ("io_failed", e.to_string()))?;
    pending.0.take();
    Ok((dest_path, total))
}

struct LeasedPendingFile {
    // Field drop order is significant: clean up the unadvertised file before releasing the store lease.
    pending: PendingFile,
    _lease: tokio::sync::OwnedRwLockReadGuard<()>,
}

fn build_save_result(
    lua: &Lua,
    key: &str,
    path: &Path,
    size: u64,
    source: Option<SaveSource>,
) -> mlua::Result<(bool, mlua::Value)> {
    let path_str = path.to_string_lossy();
    let result = lua.create_table()?;
    result.set("path", path_str.as_ref())?;
    result.set("size", size)?;
    result.set("spill_id", format!("{}:{}", key, path.file_stem().unwrap_or_default().to_string_lossy()))?;
    result.set(
        "retrieval_hint",
        format!("Use read_spill with offset/limit, or read (offset/limit) / grep at {path_str}."),
    )?;
    if let Some(src) = source {
        let s = lua.create_table()?;
        match src {
            SaveSource::Tool { tool_name, tool_call_id, label } => {
                s.set("kind", "tool")?;
                s.set("tool_name", tool_name)?;
                s.set("tool_call_id", tool_call_id)?;
                s.set("label", label)?;
            }
            SaveSource::SessionReference { session_id, label } => {
                s.set("kind", "session-reference")?;
                s.set("session_id", session_id)?;
                s.set("label", label)?;
            }
        }
        result.set("source", s)?;
    }
    Ok((true, mlua::Value::Table(result)))
}

async fn save_value(
    lua: &Lua,
    store: &local::Store,
    owner: String,
    bytes: Vec<u8>,
    opts: SaveOpts,
) -> mlua::Result<(bool, mlua::Value)> {
    let lease = store.lease().await?;
    let scope = current_scope(lua, &None)?;
    if scope.cancel.as_ref().is_some_and(|token| token.is_cancelled()) {
        return Err(rt_err("spill owner was canceled"));
    }
    let base = store.config.root.clone();
    if let Err(e) = check(lua, &base, false) {
        return coded_result(lua, "denied", &e.to_string());
    }
    // A saved spill_id is only advertised when the current policy can retrieve it.
    let policy = crate::exec_ctx::active(lua)?
        .map(|a| a.policy)
        .or_else(|| crate::ossandbox::enforce_ceiling(lua, crate::ossandbox::current(lua)));
    if policy.is_some_and(|p| !p.can_read(&base)) {
        return coded_result(lua, "denied", "sandbox: recovery storage is not readable under the current policy");
    }
    store.start(scope.clone()).await;
    let size = bytes.len();
    let key = owner_key(&owner);
    let suggested_name = opts.suggested_name.clone();
    let mut pending = tokio::task::spawn_blocking(move || {
        let path = save_with_name(&base, &owner, &bytes, suggested_name.as_deref()).map_err(|e| e.to_string())?;
        Ok::<_, String>(LeasedPendingFile { pending: PendingFile(Some(path)), _lease: lease })
    })
    .await
    .map_err(rt_err)?
    .map_err(rt_err)?;
    if scope.cancel.as_ref().is_some_and(|token| token.is_cancelled()) {
        return Err(rt_err("spill owner was canceled"));
    }
    let path = pending.pending.0.as_ref().ok_or_else(|| rt_err("spill write did not produce a file"))?.clone();
    let res = build_save_result(lua, &key, &path, size as u64, opts.source)?;
    pending.pending.0.take();
    Ok(res)
}
fn store_api(lua: &Lua, store: std::sync::Arc<local::Store>, prefix: &str, with_dispose: bool) -> mlua::Result<Table> {
    use mare_shared::lua::reg;
    let api = lua.create_table()?;
    api.set("identity", digest(store.config.root.as_os_str().as_encoded_bytes()))?;
    let save_store = store.clone();
    let save_raw = reg::async_fn(
        lua,
        &format!("{prefix}.save"),
        move |lua, (owner, text, opts): (String, mlua::LuaString, Option<Table>)| {
            let store = save_store.clone();
            async move {
                let bytes = text.as_bytes().to_vec();
                if let Err(e) = std::str::from_utf8(&bytes) {
                    return coded_result(&lua, "invalid_arguments", &e.to_string());
                }
                let save_opts = match parse_save_opts(opts.as_ref()) {
                    Ok(v) => v,
                    Err(e) => return coded_result(&lua, "invalid_arguments", &e.to_string()),
                };
                save_value(&lua, &store, owner, bytes, save_opts).await
            }
        },
    )?;
    api.set("save", mare_shared::lua_error::wrap_coded(lua, "@spill/wrap", save_raw)?)?;
    let read_store = store.clone();
    let read_raw = reg::async_fn(lua, &format!("{prefix}.read"), move |lua, args: mlua::MultiValue| {
        let store = read_store.clone();
        async move {
            let (spill_id, opts) = match parse_spill_args(args, "mare.spill.read", true) {
                Ok(v) => v,
                Err((code, msg)) => return coded_result(&lua, code, &msg),
            };
            if let Some(o) = &opts {
                for item in o.clone().pairs::<String, mlua::Value>() {
                    let (key, _) = item?;
                    if !matches!(key.as_str(), "offset" | "limit" | "cursor" | "session_id") {
                        return coded_result(&lua, "invalid_arguments", &format!("unknown spill read option: {key}"));
                    }
                }
            }
            let offset = match opt_nonneg_usize(opts.as_ref(), "offset") {
                Ok(v) => v.unwrap_or(1),
                Err((code, msg)) => return coded_result(&lua, code, &msg),
            };
            let limit = match opt_nonneg_usize(opts.as_ref(), "limit") {
                Ok(v) => v.unwrap_or(200),
                Err((code, msg)) => return coded_result(&lua, code, &msg),
            };
            let cursor = match opt_nonneg_u64(opts.as_ref(), "cursor") {
                Ok(v) => v.unwrap_or(0),
                Err((code, msg)) => return coded_result(&lua, code, &msg),
            };
            if offset == 0 || limit == 0 || limit > 2000 {
                return coded_result(&lua, "invalid_arguments", "spill read requires offset >= 1 and limit 1..2000");
            }
            let owner = match resolve_read_or_delete_owner(&lua, opts.as_ref()) {
                Ok(owner) => owner,
                Err((code, msg)) => return coded_result(&lua, code, &msg),
            };
            let lease = store.lease().await?;
            let base = store.config.root.clone();
            let auth_base = base.clone();
            let auth_owner = owner.clone();
            let auth_id = spill_id.clone();
            let path = match tokio::task::spawn_blocking(move || resolve_read_path(&auth_base, &auth_owner, &auth_id))
                .await
                .map_err(rt_err)?
            {
                Ok(p) => p,
                Err((code, msg)) => return coded_result(&lua, code, &msg),
            };
            if let Err(e) = check(&lua, &path, true) {
                return coded_result(&lua, "denied", &e.to_string());
            }
            let paged = tokio::task::spawn_blocking(move || {
                let _lease = lease;
                validate(&base, &path).map_err(unknown_spill_err)?;
                page(&path, offset, limit, cursor)
            })
            .await
            .map_err(rt_err)?;
            let (text, more, next_byte) = match paged {
                Ok(v) => v,
                Err((code, msg)) => return coded_result(&lua, code, &msg),
            };
            let out = lua.create_table()?;
            out.set("content", text)?;
            out.set("more", more)?;
            out.set("next_byte", next_byte)?;
            Ok((true, mlua::Value::Table(out)))
        }
    })?;
    api.set("read", mare_shared::lua_error::wrap_coded(lua, "@spill/wrap", read_raw)?)?;
    let delete_store = store.clone();
    let delete_raw =
        mare_shared::lua::reg::async_fn(lua, &format!("{prefix}.delete"), move |lua, args: mlua::MultiValue| {
            let store = delete_store.clone();
            async move {
                let (spill_id, opts) = match parse_spill_args(args, "mare.spill.delete", true) {
                    Ok(v) => v,
                    Err((code, msg)) => return coded_result(&lua, code, &msg),
                };
                if let Some(o) = &opts {
                    for item in o.clone().pairs::<String, mlua::Value>() {
                        let (key, _) = item?;
                        if key != "session_id" {
                            return coded_result(
                                &lua,
                                "invalid_arguments",
                                &format!("unknown spill delete option: {key}"),
                            );
                        }
                    }
                }
                let owner = match resolve_read_or_delete_owner(&lua, opts.as_ref()) {
                    Ok(owner) => owner,
                    Err((code, msg)) => return coded_result(&lua, code, &msg),
                };
                let lease = store.lease().await?;
                let base = store.config.root.clone();
                let auth_base = base.clone();
                let auth_owner = owner.clone();
                let auth_id = spill_id.clone();
                let path =
                    match tokio::task::spawn_blocking(move || resolve_read_path(&auth_base, &auth_owner, &auth_id))
                        .await
                        .map_err(rt_err)?
                    {
                        Ok(p) => p,
                        Err((code, msg)) => return coded_result(&lua, code, &msg),
                    };
                if let Err(e) = check(&lua, &path, false) {
                    return coded_result(&lua, "denied", &e.to_string());
                }
                let removed = tokio::task::spawn_blocking(move || {
                    let _lease = lease;
                    delete_spill_for_owner(&base, &owner, &spill_id)
                })
                .await
                .map_err(rt_err)?;
                if let Err((code, msg)) = removed {
                    return coded_result(&lua, code, &msg);
                }
                Ok((true, mlua::Value::Nil))
            }
        })?;
    api.set("delete", mare_shared::lua_error::wrap_coded(lua, "@spill/wrap", delete_raw)?)?;
    let save_file_store = store.clone();
    let save_file_raw = reg::async_fn(
        lua,
        &format!("{prefix}.save_file"),
        move |lua, (owner, src_path, opts): (String, String, Option<Table>)| {
            let store = save_file_store.clone();
            async move {
                let save_opts = match parse_save_opts_ex(opts.as_ref(), true) {
                    Ok(v) => v,
                    Err(e) => return coded_result(&lua, "invalid_arguments", &e.to_string()),
                };
                let lease = store.lease().await?;
                let scope = current_scope(&lua, &None)?;
                if scope.cancel.as_ref().is_some_and(|token| token.is_cancelled()) {
                    return Err(rt_err("spill owner was canceled"));
                }
                let base = store.config.root.clone();
                let src = PathBuf::from(&src_path);
                if let Err(e) = check(&lua, &src, true) {
                    return coded_result(&lua, "denied", &e.to_string());
                }
                if let Err(e) = check(&lua, &base, false) {
                    return coded_result(&lua, "denied", &e.to_string());
                }
                let policy = crate::exec_ctx::active(&lua)?
                    .map(|a| a.policy)
                    .or_else(|| crate::ossandbox::enforce_ceiling(&lua, crate::ossandbox::current(&lua)));
                if policy.is_some_and(|p| !p.can_read(&base)) {
                    return coded_result(
                        &lua,
                        "denied",
                        "sandbox: recovery storage is not readable under the current policy",
                    );
                }
                store.start(scope.clone()).await;
                let key = owner_key(&owner);
                let suggested_name = save_opts.suggested_name.clone();
                let max_bytes = save_opts.max_bytes;
                let adopted = tokio::task::spawn_blocking(move || {
                    let (dest_path, size) = save_from_file(&base, &owner, &src, suggested_name.as_deref(), max_bytes)?;
                    Ok::<_, (&'static str, String)>((
                        LeasedPendingFile { pending: PendingFile(Some(dest_path)), _lease: lease },
                        size,
                    ))
                })
                .await
                .map_err(rt_err)?;
                let (mut pending, size) = match adopted {
                    Ok(v) => v,
                    Err((code, msg)) => return coded_result(&lua, code, &msg),
                };
                if scope.cancel.as_ref().is_some_and(|token| token.is_cancelled()) {
                    return Err(rt_err("spill owner was canceled"));
                }
                let path =
                    pending.pending.0.as_ref().ok_or_else(|| rt_err("spill save_file did not produce a file"))?.clone();
                let res = build_save_result(&lua, &key, &path, size, save_opts.source)?;
                pending.pending.0.take();
                Ok(res)
            }
        },
    )?;
    api.set("save_file", mare_shared::lua_error::wrap_coded(lua, "@spill/wrap", save_file_raw)?)?;
    let share_store = store.clone();
    api.set(
        "share",
        reg::async_fn(lua, &format!("{prefix}.share"), move |lua, (source_id, fork_id): (String, String)| {
            let store = share_store.clone();
            async move {
                if mare_shared::exec_ctx::current(&lua).is_some() {
                    return Err(rt_err("spill share is not allowed inside a confined call"));
                }
                let lease = store.lease().await?;
                let base = store.config.root.clone();
                check(&lua, &base, false)?;
                tokio::task::spawn_blocking(move || {
                    let _lease = lease;
                    share_ownership(&base, &source_id, &fork_id)
                })
                .await
                .map_err(rt_err)??;
                Ok(())
            }
        })?,
    )?;
    let release_store = store.clone();
    api.set(
        "release_session",
        reg::async_fn(lua, &format!("{prefix}.release_session"), move |lua, session_id: String| {
            let store = release_store.clone();
            async move {
                if mare_shared::exec_ctx::current(&lua).is_some() {
                    return Err(rt_err("spill release_session is not allowed inside a confined call"));
                }
                let lease = store.lease().await?;
                let base = store.config.root.clone();
                check(&lua, &base, false)?;
                tokio::task::spawn_blocking(move || {
                    let _lease = lease;
                    release_session_ownership(&base, &session_id)
                })
                .await
                .map_err(rt_err)??;
                Ok(())
            }
        })?,
    )?;
    let inherits_store = store.clone();
    api.set(
        "inherits",
        mare_shared::lua::reg::sync_fn(
            lua,
            &format!("{prefix}.inherits"),
            move |_, (child_id, ancestor_id): (String, String)| {
                if child_id.is_empty() || ancestor_id.is_empty() {
                    return Ok(false);
                }
                if child_id == ancestor_id {
                    return Ok(true);
                }
                let base = inherits_store.config.root.clone();
                let ownership = OwnershipState::load_if_exists(&base).map_err(coded_err)?;
                Ok(resolve_ancestor_keys(&child_id, &ownership, open_sessions_index().as_ref())
                    .contains(&owner_key(&ancestor_id)))
            },
        )?,
    )?;
    bytes::install(lua, &api, store.clone(), prefix)?;
    if with_dispose {
        api.set(
            "dispose",
            mare_shared::lua::reg::async_fn(lua, &format!("{prefix}.dispose"), move |lua, ()| {
                let store = store.clone();
                async move {
                    check(&lua, &store.config.root, false)?;
                    let report = store.dispose().await?;
                    let out = lua.create_table()?;
                    out.set("removed", report.removed)?;
                    out.set("warnings", report.warnings)?;
                    Ok(out)
                }
            })?,
        )?;
    }
    Ok(api)
}

pub fn install(lua: &Lua, mare: &Table, cwd: PathBuf) -> mlua::Result<()> {
    let default = local::Store::new(local::Config::resolve(None, &cwd, None).map_err(rt_err)?);
    let api = store_api(lua, default, "mare.spill", false)?;
    api.set(
        "new_local",
        mare_shared::lua::reg::async_fn(lua, "mare.spill.new_local", move |lua, opts: Option<Table>| {
            let cwd = cwd.clone();
            async move {
                if let Some(opts) = &opts {
                    for item in opts.clone().pairs::<String, mlua::Value>() {
                        let (key, _) = item?;
                        if !matches!(key.as_str(), "root" | "cleanup_period_days" | "cancel" | "sweep_bash_spills") {
                            return Err(rt_err(format!("unknown local spill option: {key}")));
                        }
                    }
                }
                let root = opts.as_ref().map(|o| o.get::<Option<String>>("root")).transpose()?.flatten();
                let days = opts.as_ref().map(|o| o.get::<Option<u32>>("cleanup_period_days")).transpose()?.flatten();
                let sweep_bash_spills =
                    opts.as_ref().map(|o| o.get::<Option<bool>>("sweep_bash_spills")).transpose()?.flatten();
                let config = local::Config::resolve_with_bash_spills(
                    root.as_deref().map(Path::new),
                    &cwd,
                    days,
                    sweep_bash_spills,
                )
                .map_err(rt_err)?;
                check(&lua, &config.root, false)?;
                let scope = current_scope(&lua, &opts)?;
                if scope.cancel.as_ref().is_some_and(|token| token.is_cancelled()) {
                    return Err(rt_err("spill owner was canceled"));
                }
                let store = local::Store::new(config);
                store.start(scope).await;
                store_api(&lua, store, "mare.LocalSpill", true)
            }
        })?,
    )?;
    mare.set("spill", api)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn session_source_accepts_only_canonical_kind() {
        let lua = mlua::Lua::new();
        for (kind, expected) in [("session-reference", true), ("session_reference", false)] {
            let source = lua.create_table().unwrap();
            source.set("kind", kind).unwrap();
            source.set("session_id", "s").unwrap();
            source.set("label", "history").unwrap();
            assert_eq!(parse_source(&source).is_ok(), expected, "{kind}");
        }
    }
    #[test]
    fn private_recoverable_text() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("spill");
        let p = save(&base, "../session", "α\nbeta\ngamma\n".as_bytes()).unwrap();
        validate(&base, &p).unwrap();
        let q = save(&base, "../session", b"other").unwrap();
        assert_ne!(p, q);
        assert_eq!(page(&p, 2, 1, 0).unwrap(), ("beta\n".into(), true, 8));
        assert_eq!(page(&p, 3, 10, 0).unwrap(), ("gamma\n".into(), false, 14));
        assert!(validate(&base, &tmp.path().join("outside.txt")).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
            fs::remove_file(&p).unwrap();
            symlink(&q, &p).unwrap();
            assert!(validate(&base, &p).is_err());
        }
    }
    #[test]
    fn canceled_save_is_cleaned_up_and_spill_ids_are_session_bound() {
        let tmp = tempfile::tempdir().unwrap();
        let path = save(&tmp.path().join("spill"), "owner", b"text").unwrap();
        let pending = PendingFile(Some(path.clone()));
        assert!(path.exists());
        drop(pending);
        assert!(!path.exists());
        let id = uuid::Uuid::new_v4();
        let spill_id = format!("{}:{id}", owner_key("owner"));
        assert!(path_for_spill_id(&root(), "owner", &spill_id).is_ok());
        assert_eq!(path_for_spill_id(&root(), "other-owner", &spill_id).unwrap_err().0, "spill.unknown_spill");
        assert_eq!(path_for_spill_id(&root(), "owner", "/outside").unwrap_err().0, "invalid_arguments");
    }
    #[test]
    fn reserved_notice_stays_within_utf8_budget() {
        let text = "αβ\n".repeat(10000);
        let (s, changed) = crate::text::retain(&text, 128, 5, "[read recovery]").unwrap();
        assert!(changed && s.ends_with("[read recovery]") && s.len() <= 128 && s.lines().count() <= 5);
        assert!(crate::text::retain(&text, 2, 2, "notice").is_err());
        let (short, _) = crate::text::retain("line\n", 50, 2, "notice").unwrap();
        assert_eq!(short, "line\nnotice");
    }
    #[test]
    fn utf8_cursor_recovers_a_giant_line_exactly() {
        let tmp = tempfile::tempdir().unwrap();
        let text = "界".repeat(40000);
        let path = save(&tmp.path().join("spill"), "s", text.as_bytes()).unwrap();
        let mut recovered = String::new();
        let mut cursor = 0;
        loop {
            let (s, more, next) = page(&path, 1, 1, cursor).unwrap();
            recovered.push_str(&s);
            if !more {
                break;
            }
            assert!(next > cursor);
            cursor = next;
        }
        assert_eq!(text, recovered);
        assert!(page(&path, 1, 1, 1).is_err());
    }
    #[test]
    fn giant_lines_are_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let p = save(&tmp.path().join("spill"), "s", &vec![b'a'; 100_000]).unwrap();
        let (s, more, cursor) = page(&p, 1, 1, 0).unwrap();
        let (tail, more_tail, _) = page(&p, 1, 1, cursor).unwrap();
        assert_eq!(s.len() + tail.len(), 100_000);
        assert!(!more_tail);
        assert_eq!(s.len(), 50 * 1024);
        assert!(more);
    }
    #[test]
    fn suggested_name_is_single_segment_unique_and_validated() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("spill");
        assert_eq!(encode_segment(""), "~");
        assert_eq!(encode_segment("."), "~002E");
        assert_eq!(encode_segment(".."), "~002E~002E");
        assert_eq!(encode_segment("../etc/passwd"), "..~002Fetc~002Fpasswd");
        let a = save_with_name(&base, "sess", b"one", Some("../web_fetch.txt")).unwrap();
        let b = save_with_name(&base, "sess", b"two", Some("../web_fetch.txt")).unwrap();
        assert_ne!(a, b);
        assert_eq!(a.parent(), Some(base.join(owner_key("sess")).as_path()));
        validate(&base, &a).unwrap();
        validate(&base, &b).unwrap();
        let stem = a.file_stem().unwrap().to_str().unwrap();
        assert!(valid_stem(stem));
        assert!(!valid_stem("not-a-uuid-seg"));
        assert!(!valid_stem(&format!("{}-..", uuid::Uuid::new_v4())));
        assert!(!valid_stem(&format!("{}-a/b", uuid::Uuid::new_v4())));
        let spill_id = format!("{}:{stem}", owner_key("sess"));
        assert_eq!(path_for_spill_id(&base, "sess", &spill_id).unwrap(), a);
        assert_eq!(path_for_spill_id(&base, "other", &spill_id).unwrap_err().0, "spill.unknown_spill");
    }

    fn blocking_gate() -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>, BlockingHook) {
        let (enter_tx, enter_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let hook: BlockingHook = Box::new(move || {
            let _ = enter_tx.send(());
            let _ = release_rx.recv();
        });
        (enter_rx, release_tx, hook)
    }

    async fn wait_signal(rx: std::sync::mpsc::Receiver<()>) {
        tokio::task::spawn_blocking(move || rx.recv().unwrap()).await.unwrap();
    }

    #[tokio::test]
    async fn dispose_waits_for_canceled_save_and_pending_file_cleanup() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let tmp = tempfile::tempdir().unwrap();
                let config = local::Config::resolve(Some(Path::new("results")), tmp.path(), Some(0)).unwrap();
                let root = config.root.clone();
                let store = local::Store::new(config);
                let lua = Lua::new();
                let api = store_api(&lua, store.clone(), "mare.LocalSpill", true).unwrap();
                let save_fn: mlua::Function = api.get("save").unwrap();

                let (save_entered, save_release, save_hook) = blocking_gate();
                let (drop_entered, drop_release, drop_hook) = blocking_gate();
                let _save_guard = install_test_hook(&BLOCKING_IO_HOOK, root.clone(), save_hook);
                let _drop_guard = install_test_hook(&PENDING_DROP_HOOK, root.clone(), drop_hook);

                let save_task = tokio::task::spawn_local(async move {
                    save_fn.call_async::<mlua::Value>(("owner-cancel", "payload")).await
                });
                wait_signal(save_entered).await;
                save_task.abort();
                assert!(save_task.await.unwrap_err().is_cancelled());

                let closing = store.clone();
                let dispose = tokio::spawn(async move { closing.dispose().await.map_err(|e| e.to_string()) });
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                assert!(
                    !dispose.is_finished(),
                    "dispose() must wait while canceled save spawn_blocking I/O is still running"
                );

                save_release.send(()).unwrap();
                wait_signal(drop_entered).await;
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                assert!(
                    !dispose.is_finished(),
                    "dispose() must wait until canceled save's PendingFile cleanup completes"
                );

                drop_release.send(()).unwrap();
                dispose.await.unwrap().unwrap();

                let owner_dir = root.join(owner_key("owner-cancel"));
                let remaining: Vec<_> = fs::read_dir(&owner_dir).unwrap().map(|e| e.unwrap().path()).collect();
                assert!(remaining.is_empty(), "canceled save leaked unadvertised files: {remaining:?}");
            })
            .await;
    }

    #[tokio::test]
    async fn dispose_waits_for_canceled_read_read_bytes_and_delete() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for op in ["read", "read_bytes", "delete"] {
                    let tmp = tempfile::tempdir().unwrap();
                    let config = local::Config::resolve(Some(Path::new("results")), tmp.path(), Some(0)).unwrap();
                    let root = config.root.clone();
                    let store = local::Store::new(config);
                    let lua = Lua::new();
                    let api = store_api(&lua, store.clone(), "mare.LocalSpill", true).unwrap();
                    let save_fn: mlua::Function = api.get("save").unwrap();
                    let saved: Table = save_fn.call_async(("owner-op", "hello world")).await.unwrap();
                    let spill_id: String = saved.get("spill_id").unwrap();

                    let (entered, release, hook) = blocking_gate();
                    let _hook_guard = install_test_hook(&BLOCKING_IO_HOOK, root, hook);

                    let op_fn: mlua::Function = api.get(op).unwrap();
                    let opts = lua.create_table().unwrap();
                    opts.set("session_id", "owner-op").unwrap();
                    let op_task =
                        tokio::task::spawn_local(
                            async move { op_fn.call_async::<mlua::Value>((spill_id, opts)).await },
                        );
                    wait_signal(entered).await;
                    op_task.abort();
                    assert!(op_task.await.unwrap_err().is_cancelled());

                    let closing = store.clone();
                    let dispose = tokio::spawn(async move { closing.dispose().await.map_err(|e| e.to_string()) });
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                    assert!(
                        !dispose.is_finished(),
                        "dispose() must wait while canceled `{op}` spawn_blocking I/O is still running"
                    );

                    release.send(()).unwrap();
                    dispose.await.unwrap().unwrap();
                }
            })
            .await;
    }

    #[test]
    fn save_from_file_streams_utf8_across_chunk_boundaries_and_preserves_invalid_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("spill-results");
        // Place a 4-byte emoji right across the 64 KiB buffer boundary.
        let mut utf8_payload = vec![b'a'; 64 * 1024 - 2];
        utf8_payload.extend_from_slice("🚀tail\n".as_bytes());
        let src_ok = tmp.path().join("bash-ok.log");
        fs::write(&src_ok, &utf8_payload).unwrap();

        let (dest, size) = save_from_file(&base, "sess-1", &src_ok, Some("bash.txt"), None).unwrap();
        assert_eq!(size, utf8_payload.len() as u64);
        assert_eq!(fs::read(&dest).unwrap(), utf8_payload);
        validate(&base, &dest).unwrap();

        // Exceeding max_bytes rejects cleanly and preserves source.
        let err_big = save_from_file(&base, "sess-1", &src_ok, Some("bash.txt"), Some(1024)).unwrap_err();
        assert_eq!(err_big.0, "invalid_arguments");
        assert!(src_ok.exists());

        // Non-UTF-8 source fails cleanly and preserves source without leaving partial targets.
        let src_bad = tmp.path().join("bash-bad.log");
        fs::write(&src_bad, [b'o', b'k', 0xff, 0xfe, b'\n']).unwrap();
        let err_bad = save_from_file(&base, "sess-1", &src_bad, Some("bash.txt"), None).unwrap_err();
        assert_eq!(err_bad.0, "invalid_arguments");
        assert!(src_bad.exists());
    }

    #[test]
    fn shared_fork_ownership_resolves_ancestors_and_preserves_until_last_owner_releases() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("spill-results");
        let path = save(&base, "root-s", b"shared payload\n").unwrap();
        let stem = path.file_stem().unwrap().to_str().unwrap().to_owned();
        let spill_id = format!("{}:{stem}", owner_key("root-s"));

        share_ownership(&base, "root-s", "child-s").unwrap();
        share_ownership(&base, "child-s", "grandchild-s").unwrap();

        assert_eq!(resolve_read_path(&base, "child-s", &spill_id).unwrap(), path);
        assert_eq!(resolve_read_path(&base, "grandchild-s", &spill_id).unwrap(), path);
        assert_eq!(resolve_read_path(&base, "unrelated-s", &spill_id).unwrap_err().0, "spill.unknown_spill");

        // Parent deletes while child & grandchild survive: physical file stays readable for forks.
        delete_spill_for_owner(&base, "root-s", &spill_id).unwrap();
        assert_eq!(resolve_read_path(&base, "root-s", &spill_id).unwrap_err().0, "spill.unknown_spill");
        assert_eq!(resolve_read_path(&base, "child-s", &spill_id).unwrap(), path);
        assert!(path.exists());

        // Child deletes while grandchild still survives via session, then grandchild session is released.
        delete_spill_for_owner(&base, "child-s", &spill_id).unwrap();
        assert!(path.exists());
        assert_eq!(resolve_read_path(&base, "grandchild-s", &spill_id).unwrap(), path);

        release_session_ownership(&base, "grandchild-s").unwrap();
        assert!(!path.exists(), "physical spill file must be removed once last surviving owner is released");
    }

    #[test]
    fn release_session_ownership_prunes_missing_and_invalid_revoked_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("spill-results");

        // Spill 1: owned by root-a, shared with child-a, deleted by root-a, then swept from disk
        // while child-a is still alive.
        let p_swept = save(&base, "root-a", b"swept\n").unwrap();
        let spill_swept = format!("{}:{}", owner_key("root-a"), p_swept.file_stem().unwrap().to_str().unwrap());
        share_ownership(&base, "root-a", "child-a").unwrap();
        delete_spill_for_owner(&base, "root-a", &spill_swept).unwrap();
        fs::remove_file(&p_swept).unwrap();

        // Spill 2: owned by root-b, shared with child-b, deleted by root-b, then child-b releases.
        let p_live = save(&base, "root-b", b"live\n").unwrap();
        let spill_live = format!("{}:{}", owner_key("root-b"), p_live.file_stem().unwrap().to_str().unwrap());
        share_ownership(&base, "root-b", "child-b").unwrap();
        delete_spill_for_owner(&base, "root-b", &spill_live).unwrap();

        // Inject a malformed revoked key directly into .ownership.json.
        {
            let _guard = lock_ownership(&base).unwrap();
            let mut st = OwnershipState::load_if_exists(&base).unwrap();
            st.revoked.entry("bad-key".into()).or_default().insert(owner_key("root-a"));
            st.save(&base).unwrap();
        }

        // Releasing child-b (unrelated to child-a) must remove p_live AND prune both the
        // swept spill_swept (even though child-a is not deleted!) and the malformed key.
        release_session_ownership(&base, "child-b").unwrap();
        assert!(!p_live.exists(), "live spill owned only by released child-b must be removed");

        let reloaded = OwnershipState::load_if_exists(&base).unwrap();
        assert!(
            reloaded.revoked.is_empty(),
            "missing/invalid/released revoked spill entries must be pruned, found: {:?}",
            reloaded.revoked.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn malformed_ownership_state_fails_mutations_without_overwriting_it() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("spill-results");
        let path = save(&base, "root-m", b"payload\n").unwrap();
        let spill_id = format!("{}:{}", owner_key("root-m"), path.file_stem().unwrap().to_str().unwrap());

        // A missing state file is the empty state.
        assert!(!OwnershipState::state_path(&base).exists());
        assert_eq!(resolve_read_path(&base, "root-m", &spill_id).unwrap(), path);

        let state = OwnershipState::state_path(&base);
        let garbage = b"{not json".to_vec();
        fs::write(&state, &garbage).unwrap();
        assert!(share_ownership(&base, "root-m", "child-m").is_err());
        assert!(release_session_ownership(&base, "root-m").is_err());
        assert!(delete_spill_for_owner(&base, "root-m", &spill_id).is_err());
        assert_eq!(fs::read(&state).unwrap(), garbage, "malformed ownership state must be left untouched");
        assert!(path.exists());
    }
}
