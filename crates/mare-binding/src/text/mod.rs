//! `mare.text`: regex, truncation, token estimates, width, fuzzy match, and the heavy edit
//! engines (replace / apply_patch) plus diffs.

mod edit;
pub(crate) mod truncate;
mod web;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::rc::Rc;

use mlua::{Lua, LuaSerdeExt, MultiValue, Table, UserData, UserDataRegistry, Value};

use mare_shared::lua::{nil_err, reg};

pub use truncate::{Keep, Truncated, cut, retain, truncate};

pub struct Regex(regex::Regex);

impl UserData for Regex {
    fn register(m: &mut UserDataRegistry<Self>) {
        use mare_shared::lua::reg;
        reg::sync_method(m, "mare.Regex", "is_match", |_, this, s: String| Ok(this.0.is_match(&s)));
        // find(s, init?) -> start, end (1-based inclusive) | nil
        reg::sync_method(m, "mare.Regex", "find", |_, this, (s, init): (String, Option<usize>)| {
            let start = init.unwrap_or(1).saturating_sub(1).min(s.len());
            Ok(match this.0.find_at(&s, start) {
                Some(m) => (Some(m.start() + 1), Some(m.end())),
                None => (None, None),
            })
        });
        // captures(s) -> {full, groups..., named=...} | nil
        reg::sync_method(m, "mare.Regex", "captures", |lua, this, s: String| {
            let Some(c) = this.0.captures(&s) else { return Ok(None) };
            let t = lua.create_table()?;
            for (i, g) in c.iter().enumerate() {
                if let Some(g) = g {
                    t.set(i, g.as_str())?;
                }
            }
            for n in this.0.capture_names().flatten() {
                if let Some(g) = c.name(n) {
                    t.set(n, g.as_str())?;
                }
            }
            Ok(Some(t))
        });
        reg::sync_method(m, "mare.Regex", "replace", |_, this, (s, rep, all): (String, String, Option<bool>)| {
            Ok(if all.unwrap_or(true) {
                this.0.replace_all(&s, rep.as_str()).into_owned()
            } else {
                this.0.replace(&s, rep.as_str()).into_owned()
            })
        });
        reg::sync_method(m, "mare.Regex", "split", |_, this, s: String| {
            Ok(this.0.split(&s).map(str::to_string).collect::<Vec<_>>())
        });
    }
}

fn fuzzy(query: &str, items: Vec<String>, limit: usize) -> Vec<String> {
    use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
    use nucleo_matcher::{Config, Matcher};
    if query.is_empty() {
        return items.into_iter().take(limit).collect();
    }
    let mut m = Matcher::new(Config::DEFAULT.match_paths());
    let pat = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
    let mut res = pat.match_list(items, &mut m);
    res.truncate(limit);
    res.into_iter().map(|(s, _)| s).collect()
}

/// Shell metacharacters outside quotes that make a command more than one simple command
/// (`$(` and backticks also count inside double quotes, where the shell still expands them).
pub fn is_compound(cmd: &str) -> bool {
    let (mut single, mut double, mut esc) = (false, false, false);
    let b: Vec<char> = cmd.chars().collect();
    for (i, &c) in b.iter().enumerate() {
        if esc {
            esc = false;
            continue;
        }
        match c {
            '\\' if !single => esc = true,
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            '`' if !single => return true,
            '$' if !single && b.get(i + 1) == Some(&'(') => return true,
            ';' | '&' | '|' | '<' | '>' | '\n' if !single && !double => return true,
            _ => {}
        }
    }
    false
}

/// Flat byte estimate for an inline image regardless of the size of its base64 payload.
pub const IMAGE_ESTIMATE_BYTES: usize = 4800;

/// Wire-declared hints for token estimation: provider-specific image/media shapes and opaque fields
/// capped at a flat byte budget. Core Rust recognizes mare's canonical `{type="image", mime="image/...", data=...}`,
/// `{type="audio"|"video", mime="audio|video/...", size=..., data=...}` shapes, and standard RFC 2397
/// `data:image|audio|video/...;base64,...` data URIs; wire plugins declare their own shapes via
/// `mare.text.register_estimate_hint` (or `estimate_hints` in `llm:register_wire`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TokenEstimateHints {
    /// Additional object `type` values whose `data` string field holds an inline image payload.
    pub image_types: BTreeSet<String>,
    /// Additional object MIME key names (with `"image/..."` value) whose sibling `data` holds an inline image payload.
    pub image_mime_keys: BTreeSet<String>,
    /// Field names whose string values are capped at a flat byte budget (`key -> cap_bytes`).
    pub capped_fields: BTreeMap<String, usize>,
}

#[derive(Default)]
struct HintRegistry {
    next_gen: u64,
    entries: BTreeMap<String, (u64, TokenEstimateHints)>,
    merged: TokenEstimateHints,
}

impl HintRegistry {
    fn rebuild(&mut self) {
        let mut merged = TokenEstimateHints::default();
        for (_, hint) in self.entries.values() {
            merged.image_types.extend(hint.image_types.iter().cloned());
            merged.image_mime_keys.extend(hint.image_mime_keys.iter().cloned());
            for (k, &cap) in &hint.capped_fields {
                merged
                    .capped_fields
                    .entry(k.clone())
                    .and_modify(|existing| *existing = (*existing).min(cap))
                    .or_insert(cap);
            }
        }
        self.merged = merged;
    }

    fn insert(&mut self, name: String, hint: TokenEstimateHints) -> u64 {
        self.next_gen += 1;
        let generation = self.next_gen;
        self.entries.insert(name, (generation, hint));
        self.rebuild();
        generation
    }

    fn remove(&mut self, name: &str, generation: u64) {
        if self.entries.get(name).is_some_and(|(g, _)| *g == generation) {
            self.entries.remove(name);
            self.rebuild();
        }
    }
}

/// Approximate token count: 4 bytes per token, rounded up.
pub fn approx_tokens(bytes: usize) -> usize {
    bytes.div_ceil(4)
}

#[derive(Clone, Copy)]
enum MediaKind {
    Image,
    Audio,
    Video,
}

fn media_mime_kind(v: Option<&serde_json::Value>) -> Option<MediaKind> {
    let bytes = v.and_then(|v| v.as_str())?.as_bytes();
    if bytes.get(..6).is_some_and(|b| b.eq_ignore_ascii_case(b"image/")) {
        Some(MediaKind::Image)
    } else if bytes.get(..6).is_some_and(|b| b.eq_ignore_ascii_case(b"audio/")) {
        Some(MediaKind::Audio)
    } else if bytes.get(..6).is_some_and(|b| b.eq_ignore_ascii_case(b"video/")) {
        Some(MediaKind::Video)
    } else {
        None
    }
}

fn media_estimate_bytes(kind: MediaKind, b64_len: usize) -> usize {
    match kind {
        MediaKind::Image => IMAGE_ESTIMATE_BYTES,
        MediaKind::Video => b64_len.div_ceil(500).saturating_mul(4).max(IMAGE_ESTIMATE_BYTES),
        MediaKind::Audio => b64_len.div_ceil(650).saturating_mul(4),
    }
}

/// `(subtract, add)` byte adjustments for inline images and audio/video media in `v`:
/// RFC 2397 `data:image|audio|video/…;base64,` URLs, canonical `{type = "image"|"audio"|"video", ...}`
/// shapes, MIME-typed objects (including wire-hinted MIME keys), and `size`-backed spill blocks.
/// When both `size` and `data` are present on an audio/video block, `data` is subtracted and the
/// estimate comes from `size` alone (never double-counted).
fn media_payload_adjustments(v: &serde_json::Value, hints: &TokenEstimateHints) -> (usize, usize) {
    use serde_json::Value as J;
    match v {
        J::String(s) => {
            let kind = if s.get(..11).is_some_and(|p| p.eq_ignore_ascii_case("data:image/")) {
                Some(MediaKind::Image)
            } else if s.get(..11).is_some_and(|p| p.eq_ignore_ascii_case("data:audio/")) {
                Some(MediaKind::Audio)
            } else if s.get(..11).is_some_and(|p| p.eq_ignore_ascii_case("data:video/")) {
                Some(MediaKind::Video)
            } else {
                None
            };
            match (kind, s.find(";base64,")) {
                (Some(k), Some(i)) => {
                    let b64 = s.len() - i - 8;
                    (b64, media_estimate_bytes(k, b64))
                }
                _ => (0, 0),
            }
        }
        J::Array(a) => {
            a.iter().map(|item| media_payload_adjustments(item, hints)).fold((0, 0), |x, y| (x.0 + y.0, x.1 + y.1))
        }
        J::Object(o) => {
            let ty_kind = o.get("type").and_then(|t| t.as_str()).and_then(|ty| match ty {
                "image" => Some(MediaKind::Image),
                "audio" | "input_audio" => Some(MediaKind::Audio),
                "video" => Some(MediaKind::Video),
                _ if hints.image_types.contains(ty) => Some(MediaKind::Image),
                _ => None,
            });
            let kind = ty_kind
                .or_else(|| media_mime_kind(o.get("mime")))
                .or_else(|| hints.image_mime_keys.iter().find_map(|k| media_mime_kind(o.get(k))));
            let mut acc = (0usize, 0usize);
            let mut data_len = 0usize;
            for (k, val) in o {
                let p = match (val, kind) {
                    (J::String(s), Some(MediaKind::Image)) if k == "data" => (s.len(), IMAGE_ESTIMATE_BYTES),
                    (J::String(s), Some(MediaKind::Audio | MediaKind::Video)) if k == "data" => {
                        data_len = s.len();
                        (s.len(), 0)
                    }
                    // OpenAI Chat Completions `{ type = "input_audio", input_audio = { data, format } }`.
                    (J::Object(inner), Some(MediaKind::Audio)) if k == "input_audio" => {
                        if let Some(s) = inner.get("data").and_then(J::as_str) {
                            (s.len(), media_estimate_bytes(MediaKind::Audio, s.len()))
                        } else {
                            (0, 0)
                        }
                    }
                    (other, _) => media_payload_adjustments(other, hints),
                };
                acc = (acc.0.saturating_add(p.0), acc.1.saturating_add(p.1));
            }
            if let Some(k @ (MediaKind::Audio | MediaKind::Video)) = kind {
                let size = o.get("size").and_then(|s| s.as_u64());
                let b64 = match size {
                    Some(n) => (n as usize).div_ceil(3).saturating_mul(4),
                    None => data_len,
                };
                if size.is_some_and(|n| n > 0) || (size.is_none() && data_len > 0) {
                    acc.1 = acc.1.saturating_add(media_estimate_bytes(k, b64));
                }
            }
            acc
        }
        _ => (0, 0),
    }
}

fn capped_field_excess_bytes(v: &serde_json::Value, caps: &BTreeMap<String, usize>) -> usize {
    if caps.is_empty() {
        return 0;
    }
    use serde_json::Value as J;
    match v {
        J::Array(a) => a.iter().map(|item| capped_field_excess_bytes(item, caps)).sum(),
        J::Object(o) => o
            .iter()
            .map(|(k, val)| match val {
                J::String(s) => match caps.get(k) {
                    Some(&cap) => s.len().saturating_sub(cap),
                    None => 0,
                },
                other => capped_field_excess_bytes(other, caps),
            })
            .sum(),
        _ => 0,
    }
}

/// Model-visible size of a JSON value in bytes using `hints`: its serialization, with inline
/// images replaced by [`IMAGE_ESTIMATE_BYTES`], audio/video blocks estimated from their byte size
/// (not their base64 payload), and any wire-declared capped fields bounded.
pub fn estimate_bytes_with_hints(v: &serde_json::Value, hints: &TokenEstimateHints) -> usize {
    let raw = serde_json::to_string(v).map(|s| s.len()).unwrap_or(0);
    let (subtract, add) = media_payload_adjustments(v, hints);
    let capped_excess = capped_field_excess_bytes(v, &hints.capped_fields);
    raw.saturating_sub(subtract.saturating_add(capped_excess)).saturating_add(add)
}

/// Model-visible size of a JSON value in bytes using core mare defaults (no wire hints).
#[cfg(test)]
pub fn estimate_bytes(v: &serde_json::Value) -> usize {
    estimate_bytes_with_hints(v, &TokenEstimateHints::default())
}

fn register_shell_ops(lua: &Lua, t: &Table) -> mlua::Result<()> {
    // shell_split(cmd) -> argv | nil, compound: POSIX-shell word splitting (nil when the quoting
    // is malformed) plus whether the command uses compound syntax outside quotes (`;` `&` `|`
    // `<` `>` newline, `$(…)` or backticks) — callers matching command rules must not treat a
    // compound command as its first word
    reg::set_sync_fn(lua, t, "mare.text", "shell_split", |_, cmd: String| Ok((shlex::split(&cmd), is_compound(&cmd))))?;
    // redact(value) -> value: the unified redactor — strings
    // lose credential-looking parts, tables lose the values of sensitive keys (recursively)
    reg::set_sync_fn(lua, t, "mare.text", "redact", |lua, v: mlua::Value| match v {
        mlua::Value::String(s) => {
            Ok(mlua::Value::String(lua.create_string(mare_shared::redact::redact_str(&s.to_string_lossy()))?))
        }
        mlua::Value::Table(_) => {
            let j = mare_shared::lua::lua_to_json(lua, v)?;
            mare_shared::lua::json_to_lua(lua, &mare_shared::redact::redact_json(&j))
        }
        other => Ok(other),
    })?;
    // dangerous(cmd, {shell = "bash"|"powershell", cwd = "…", disable = {"…"}}) -> rule name
    // ("forced_rm" | "windows_force_delete" | "windows_shell_execute" | "destructive_git") | nil,
    // literal commands {argv…} — built-in dangerous-command rules; the list of commands lets plugins
    // add their own
    reg::set_sync_fn(lua, t, "mare.text", "dangerous", |lua, (cmd, opts): (mlua::Value, Option<mlua::Table>)| {
        use mlua::FromLua;
        let ps = opts
            .as_ref()
            .and_then(|o| o.get::<Option<String>>("shell").ok().flatten())
            .is_some_and(|s| s == "powershell");
        let windows = ps || cfg!(windows);
        let cwd = opts.as_ref().and_then(|o| o.get::<Option<String>>("cwd").ok().flatten());
        let mut disabled = crate::danger::MatchSet::EMPTY;
        if let Some(names) = opts.as_ref().and_then(|o| o.get::<Option<Vec<String>>>("disable").ok().flatten()) {
            for name in names {
                if let Some(m) = crate::danger::Match::from_name(&name) {
                    disabled.insert(m);
                }
            }
        }
        let danger_opts = crate::danger::Options { windows, cwd: cwd.as_deref().map(std::path::Path::new), disabled };
        let (m, cmds) = match cmd {
            mlua::Value::String(s) => {
                let s = s.to_str()?;
                let m = crate::danger::dangerous_with_options(&s, ps, danger_opts);
                let cmds =
                    if ps { crate::danger::ps_literal_commands(&s) } else { crate::danger::literal_commands(&s) };
                (m, cmds)
            }
            mlua::Value::Table(tbl) => {
                let argv = Vec::<String>::from_lua(mlua::Value::Table(tbl), lua)?;
                let m = crate::danger::dangerous_argv_with_options(&argv, danger_opts);
                let cmds = crate::danger::argv_literal_commands(&argv, ps);
                (m, cmds)
            }
            other => {
                return Err(mlua::Error::FromLuaConversionError {
                    from: other.type_name(),
                    to: "string or string[]".to_string(),
                    message: Some("dangerous expects a command string or argv string list".to_string()),
                });
            }
        };
        let list = lua.create_table()?;
        for c in cmds {
            list.push(c)?;
        }
        Ok((m.map(|m| m.name()), list))
    })?;
    // shell_parse(cmd, {shell = "bash"|"powershell", budget_ms?, max_nodes?, safe_sinks?, cwd?, home?}) ->
    //   {analyzable, reason?, segments = {{argv, op?}}, script?, literal_paths = {{path, cwd?}}, background}:
    //   plain-word segments joined by && ||; |; anything dynamic is not analyzable (see shellparse.rs);
    //   background: bash puts something in the background with `&` (see shell_background.rs)
    reg::set_sync_fn(lua, t, "mare.text", "shell_parse", |lua, (cmd, opts): (Value, Option<mlua::Table>)| {
        use crate::shell_background::has_background_operator;
        use crate::shellparse::{
            Budget, Shell, literal_argv_candidates_with_cwd, literal_candidates_with_cwd, parse_argv, parse_with,
        };
        use mlua::FromLua;
        let get = |k: &str| opts.as_ref().and_then(|o| o.get::<Option<f64>>(k).ok().flatten());
        let shell = match opts.as_ref().and_then(|o| o.get::<Option<String>>("shell").ok().flatten()).as_deref() {
            Some("powershell" | "pwsh") => Shell::PowerShell,
            _ => Shell::Bash,
        };
        let mut budget = Budget::default();
        if let Some(ms) = get("budget_ms") {
            budget.time = std::time::Duration::from_millis(ms.max(1.0) as u64);
        }
        if let Some(n) = get("max_nodes") {
            budget.max_nodes = n.max(1.0) as usize;
        }
        // extra fixed-sink redirect targets
        let sinks: Vec<String> =
            opts.as_ref().and_then(|o| o.get::<Option<Vec<String>>>("safe_sinks").ok().flatten()).unwrap_or_default();
        let mare_tbl = lua.globals().get::<Table>("mare").ok();
        let cwd: Option<String> = opts
            .as_ref()
            .and_then(|o| o.get::<Option<String>>("cwd").ok().flatten())
            .or_else(|| mare_tbl.as_ref().and_then(|m| m.get::<Option<String>>("cwd").ok().flatten()));
        let home: Option<String> = match opts.as_ref().and_then(|o| o.get::<Option<String>>("home").ok().flatten()) {
            Some(s) if s.is_empty() => None,
            Some(s) => Some(s),
            None => mare_tbl
                .as_ref()
                .and_then(|m| m.get::<Table>("fs").ok())
                .and_then(|fs| fs.get::<Option<String>>("home").ok().flatten())
                .or_else(|| {
                    std::env::var_os("HOME")
                        .or_else(|| std::env::var_os("USERPROFILE"))
                        .map(|s| s.to_string_lossy().into_owned())
                }),
        };
        let bash = shell == Shell::Bash;
        let mut background = false;
        let (p, mut literals) = match cmd {
            Value::String(s) => {
                let src = s.to_str()?;
                background = bash && has_background_operator(&src, &budget);
                (
                    parse_with(&src, shell, budget, &sinks),
                    literal_candidates_with_cwd(&src, shell, budget, cwd.as_deref(), home.as_deref()),
                )
            }
            Value::Table(tbl) => {
                let argv = Vec::<String>::from_lua(Value::Table(tbl), lua)?;
                let literals = literal_argv_candidates_with_cwd(&argv, cwd.as_deref());
                (parse_argv(argv, shell, budget, &sinks), literals)
            }
            other => {
                return Err(mlua::Error::FromLuaConversionError {
                    from: other.type_name(),
                    to: "string or string[]".to_string(),
                    message: Some("shell_parse expects a command string or argv string list".to_string()),
                });
            }
        };
        if let Some(script) = p.script.as_deref() {
            background = background || (bash && has_background_operator(script, &budget));
            for candidate in literal_candidates_with_cwd(script, shell, budget, cwd.as_deref(), home.as_deref()) {
                if !literals.iter().any(|existing| existing == &candidate) {
                    literals.push(candidate);
                }
            }
        }
        literals
            .retain(|s| !matches!(s.path.as_str(), "/dev/null" | "/dev/stdout" | "/dev/stderr" | "NUL" | "&1" | "&2"));
        let literal_tbl = lua.create_table()?;
        literal_tbl.set_metatable(Some(lua.array_metatable()))?;
        for (i, entry) in literals.into_iter().enumerate() {
            let row = lua.create_table()?;
            row.set("path", entry.path)?;
            if let Some(eff_cwd) = entry.cwd {
                row.set("cwd", eff_cwd)?;
            }
            literal_tbl.raw_set(i + 1, row)?;
        }
        let out = lua.create_table()?;
        out.set("analyzable", p.analyzable)?;
        out.set("reason", p.reason)?;
        out.set("script", p.script)?;
        out.set("background", background)?;
        out.set("literal_paths", literal_tbl)?;
        let segs = lua.create_table()?;
        for s in p.segments {
            let info = crate::danger::unwrap_info(&s.argv);
            let seg = lua.create_table()?;
            seg.set("unwrapped", info.argv)?;
            seg.set("command_index", info.command_index)?;
            seg.set("command_name", info.command_name)?;
            seg.set("wrapped", info.wrapped)?;
            seg.set("unwrap_uncertain", info.uncertain)?;
            seg.set("argv", s.argv)?;
            seg.set("op", s.op)?;
            segs.push(seg)?;
        }
        out.set("segments", segs)?;
        Ok(out)
    })?;
    Ok(())
}

fn valid_hint_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 128 {
        return false;
    }
    let mut parts = name.split(':');
    let Some(first) = parts.next() else { return false };
    let mut count = 1usize;
    let valid_seg = |seg: &str| {
        let bytes = seg.as_bytes();
        !bytes.is_empty()
            && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
            && bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(*b, b'.' | b'_' | b'-'))
    };
    if !valid_seg(first) {
        return false;
    }
    for seg in parts {
        count += 1;
        if !valid_seg(seg) {
            return false;
        }
    }
    count >= 2
}

fn parse_estimate_hint(spec: &Table) -> mlua::Result<TokenEstimateHints> {
    let mut hint = TokenEstimateHints::default();
    for pair in spec.clone().pairs::<Value, Value>() {
        let (k, _) = pair?;
        let Value::String(ks) = k else {
            return Err(mlua::Error::runtime(format!(
                "register_estimate_hint: spec keys must be strings, got {}",
                k.type_name()
            )));
        };
        let key = ks.to_str()?;
        if !matches!(key.as_ref(), "image_types" | "image_mime_keys" | "capped_fields") {
            return Err(mlua::Error::runtime(format!(
                "register_estimate_hint: unknown field `{key}` (expected image_types, image_mime_keys, capped_fields)"
            )));
        }
    }
    for (field, dest) in [("image_types", &mut hint.image_types), ("image_mime_keys", &mut hint.image_mime_keys)] {
        match spec.get::<Value>(field)? {
            Value::Nil => {}
            Value::Table(tbl) => {
                let len = tbl.raw_len();
                let mut count = 0usize;
                for pair in tbl.pairs::<Value, Value>() {
                    let (k, v) = pair?;
                    let Value::Integer(idx) = k else {
                        return Err(mlua::Error::runtime(format!(
                            "register_estimate_hint: `{field}` must be a dense string list"
                        )));
                    };
                    if idx < 1 || (idx as usize) > len {
                        return Err(mlua::Error::runtime(format!(
                            "register_estimate_hint: `{field}` must be a dense string list"
                        )));
                    }
                    let Value::String(s) = v else {
                        return Err(mlua::Error::runtime(format!(
                            "register_estimate_hint: `{field}[{idx}]` must be a non-empty string, got {}",
                            v.type_name()
                        )));
                    };
                    let text = s.to_str()?.to_owned();
                    if text.is_empty() {
                        return Err(mlua::Error::runtime(format!(
                            "register_estimate_hint: `{field}[{idx}]` must be a non-empty string"
                        )));
                    }
                    count += 1;
                    dest.insert(text);
                }
                if count != len {
                    return Err(mlua::Error::runtime(format!(
                        "register_estimate_hint: `{field}` must be a dense string list"
                    )));
                }
            }
            other => {
                return Err(mlua::Error::runtime(format!(
                    "register_estimate_hint: `{field}` must be a string list, got {}",
                    other.type_name()
                )));
            }
        }
    }
    match spec.get::<Value>("capped_fields")? {
        Value::Nil => {}
        Value::Table(tbl) => {
            for pair in tbl.pairs::<Value, Value>() {
                let (k, v) = pair?;
                let Value::String(ks) = k else {
                    return Err(mlua::Error::runtime(format!(
                        "register_estimate_hint: `capped_fields` keys must be non-empty strings, got {}",
                        k.type_name()
                    )));
                };
                let key = ks.to_str()?.to_owned();
                if key.is_empty() {
                    return Err(mlua::Error::runtime(
                        "register_estimate_hint: `capped_fields` keys must be non-empty strings",
                    ));
                }
                let Value::Integer(cap) = v else {
                    return Err(mlua::Error::runtime(format!(
                        "register_estimate_hint: `capped_fields.{key}` must be a non-negative integer, got {}",
                        v.type_name()
                    )));
                };
                if cap < 0 {
                    return Err(mlua::Error::runtime(format!(
                        "register_estimate_hint: `capped_fields.{key}` must be a non-negative integer"
                    )));
                }
                hint.capped_fields.insert(key, cap as usize);
            }
        }
        other => {
            return Err(mlua::Error::runtime(format!(
                "register_estimate_hint: `capped_fields` must be a table, got {}",
                other.type_name()
            )));
        }
    }
    Ok(hint)
}

fn register_token_and_style_ops(lua: &Lua, t: &Table) -> mlua::Result<()> {
    let hints_reg = Rc::new(RefCell::new(HintRegistry::default()));
    // tokens(string | table) -> the one token estimate (compaction, /context and
    // providers all use it): text is bytes / 4, a table is its JSON
    // with each inline image counted as IMAGE_ESTIMATE_BYTES instead of its base64 payload,
    // plus any wire-declared estimation hints registered in this VM.
    let reg_for_tokens = Rc::clone(&hints_reg);
    reg::set_sync_fn(lua, t, "mare.text", "tokens", move |lua, v: Value| {
        Ok(match v {
            Value::String(s) => approx_tokens(s.as_bytes().len()),
            Value::Nil => 0,
            v @ Value::Table(_) => {
                let json = mare_shared::lua::lua_to_json(lua, v)?;
                let reg = reg_for_tokens.borrow();
                approx_tokens(estimate_bytes_with_hints(&json, &reg.merged))
            }
            other => approx_tokens(other.to_string()?.len()),
        })
    })?;
    let reg_for_register = Rc::clone(&hints_reg);
    reg::set_sync_fn(lua, t, "mare.text", "register_estimate_hint", move |lua, (name, spec): (String, Table)| {
        if !valid_hint_name(&name) {
            return Err(mlua::Error::runtime(format!(
                "register_estimate_hint: name `{name}` must be namespaced (`<namespace>:<id>`, lowercase ASCII segments)"
            )));
        }
        let hint = parse_estimate_hint(&spec)?;
        let generation = reg_for_register.borrow_mut().insert(name.clone(), hint);
        let reg_for_dispose = Rc::clone(&reg_for_register);
        reg::internal_sync_fn(lua, move |_, ()| {
            reg_for_dispose.borrow_mut().remove(&name, generation);
            Ok(())
        })
    })?;
    t.set("image_tokens", approx_tokens(IMAGE_ESTIMATE_BYTES))?;
    crate::yaml::install(lua, t)?;
    reg::set_sync_fn(lua, t, "mare.text", "width", |_, s: String| Ok(mare_shared::style::str_width(&s)))?;
    reg::set_sync_fn(lua, t, "mare.text", "trunc_width", |_, (s, w): (String, usize)| {
        Ok(mare_shared::style::truncate_str(&s, w, "…"))
    })?;
    reg::set_sync_fn(lua, t, "mare.text", "sanitize", |_, s: String| Ok(mare_shared::style::sanitize(&s)))?;
    reg::set_sync_fn(lua, t, "mare.text", "strip_invisible", |_, s: String| {
        Ok(mare_shared::ansi::strip_invisible(&s))
    })?;
    reg::set_sync_fn(lua, t, "mare.text", "fuzzy", |_, (q, items, limit): (String, Vec<String>, Option<usize>)| {
        Ok(fuzzy(&q, items, limit.unwrap_or(50)))
    })?;
    reg::set_sync_fn(lua, t, "mare.text", "closest", |_, (word, candidates): (String, Table)| {
        let mut owned = Vec::new();
        for pair in candidates.pairs::<Value, Value>() {
            let (k, v) = pair?;
            match (k, v) {
                (Value::String(s), _) => owned.push(s.to_str()?.to_owned()),
                (_, Value::String(s)) => owned.push(s.to_str()?.to_owned()),
                _ => {}
            }
        }
        owned.sort_unstable();
        owned.dedup();
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        Ok(mare_shared::layout::closest_match(&word, &refs).map(str::to_owned))
    })?;
    Ok(())
}

fn register_line_ops(lua: &Lua, t: &Table) -> mlua::Result<()> {
    // split_lines(s, from?, to?) -> lines, total. Lines as `str::lines` splits them; with `from`
    // only lines from..=to (1-based, `to` default the end) become Lua strings — a window of a
    // big file doesn't build one string per line. Bounds act like Lua's `for i = from, to` over
    // the full list (a fractional `from` selects nothing, `to` is floored); `total` counts all.
    reg::set_sync_fn(
        lua,
        t,
        "mare.text",
        "split_lines",
        |_, (s, from, to): (mlua::LuaString, Option<f64>, Option<f64>)| {
            let s = s.to_str()?;
            let from = from.unwrap_or(1.0);
            // a NaN `to` is no bound, like Lua's math.min(total, NaN) = total
            let to = to.filter(|t| !t.is_nan()).map_or(f64::INFINITY, f64::floor);
            let mut lines = vec![];
            let mut total = 0usize;
            for l in s.lines() {
                total += 1;
                let i = total as f64;
                if from.fract() == 0.0 && i >= from && i <= to {
                    lines.push(l.to_string());
                }
            }
            Ok((lines, total))
        },
    )?;
    // is_utf8(s) -> whether s is valid UTF-8 (the same strings Lua's strict utf8.len accepts:
    // no overlongs, surrogates or code points past U+10FFFF), validated without a Lua loop
    reg::set_sync_fn(lua, t, "mare.text", "is_utf8", |_, s: mlua::LuaString| {
        Ok(std::str::from_utf8(&s.as_bytes()).is_ok())
    })?;
    Ok(())
}

pub fn install(lua: &Lua, mare: &Table, cwd: PathBuf) -> mlua::Result<()> {
    let t = lua.create_table()?;
    mare_shared::lua::reg::set_sync_fn(lua, &t, "mare.text", "regex", |lua, p: String| match regex::Regex::new(&p) {
        Ok(r) => Ok(MultiValue::from_vec(vec![Value::UserData(lua.create_userdata(Regex(r))?)])),
        Err(e) => nil_err(lua, e),
    })?;
    truncate::register_truncate_ops(lua, &t)?;
    register_shell_ops(lua, &t)?;
    register_token_and_style_ops(lua, &t)?;
    edit::register_edit_ops(lua, &t, cwd)?;
    register_line_ops(lua, &t)?;
    web::install(lua, &t)?;
    mare.set("text", t)?;
    Ok(())
}

#[cfg(test)]
mod shell_tests;

#[cfg(test)]
mod lua_tests;
