//! `mare.text`: regex, truncation, token estimates, width, fuzzy match, and the heavy edit
//! engines (replace / apply_patch) plus diffs.

mod edit;
mod truncate;
mod web;

use std::path::PathBuf;

use mlua::{Lua, MultiValue, Table, UserData, UserDataMethods, Value};

use mare_shared::lua::nil_err;

pub use truncate::{Keep, Truncated, cut, retain, truncate};

pub struct Regex(regex::Regex);

impl UserData for Regex {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("is_match", |_, this, s: String| Ok(this.0.is_match(&s)));
        // find(s, init?) -> start, end (1-based inclusive) | nil
        m.add_method("find", |_, this, (s, init): (String, Option<usize>)| {
            let start = init.unwrap_or(1).saturating_sub(1).min(s.len());
            Ok(match this.0.find_at(&s, start) {
                Some(m) => (Some(m.start() + 1), Some(m.end())),
                None => (None, None),
            })
        });
        // captures(s) -> {full, groups..., named=...} | nil
        m.add_method("captures", |lua, this, s: String| {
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
        m.add_method("replace", |_, this, (s, rep, all): (String, String, Option<bool>)| {
            Ok(if all.unwrap_or(true) {
                this.0.replace_all(&s, rep.as_str()).into_owned()
            } else {
                this.0.replace(&s, rep.as_str()).into_owned()
            })
        });
        m.add_method("split", |_, this, s: String| Ok(this.0.split(&s).map(str::to_string).collect::<Vec<_>>()));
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

/// pi `ESTIMATED_IMAGE_CHARS` (compaction.ts): an inline image costs about as much as this much
/// text, whatever the size of its base64 payload (Codex history.rs discounts payloads the same way)
pub const IMAGE_ESTIMATE_BYTES: usize = 4800;

/// Codex `approx_token_count` (utils/string truncate.rs): 4 bytes per token, rounded up
pub fn approx_tokens(bytes: usize) -> usize {
    bytes.div_ceil(4)
}

fn is_image_mime(v: Option<&serde_json::Value>) -> bool {
    v.and_then(|v| v.as_str()).is_some_and(|m| m.len() >= 6 && m[..6].eq_ignore_ascii_case("image/"))
}

/// base64 bytes of inline images in `v` and how many there are: `data:image/…;base64,` URLs, and
/// the `data` of an image block (mare / Anthropic / Gemini shapes)
fn image_payloads(v: &serde_json::Value) -> (usize, usize) {
    use serde_json::Value as J;
    match v {
        J::String(s) => {
            let lower = s.get(..11).map(|p| p.eq_ignore_ascii_case("data:image/")).unwrap_or(false);
            match s.find(";base64,") {
                Some(i) if lower => (s.len() - i - 8, 1),
                _ => (0, 0),
            }
        }
        J::Array(a) => a.iter().map(image_payloads).fold((0, 0), |x, y| (x.0 + y.0, x.1 + y.1)),
        J::Object(o) => {
            let image = matches!(o.get("type").and_then(|t| t.as_str()), Some("image" | "input_image"))
                || ["mime", "mime_type", "mimeType", "media_type"].iter().any(|k| is_image_mime(o.get(*k)));
            let mut acc = (0, 0);
            for (k, val) in o {
                let p = match val {
                    J::String(s) if image && k == "data" => (s.len(), 1),
                    other => image_payloads(other),
                };
                acc = (acc.0 + p.0, acc.1 + p.1);
            }
            acc
        }
        _ => (0, 0),
    }
}

/// Model-visible size of a JSON value in bytes: its serialization, with every inline image's
/// payload replaced by IMAGE_ESTIMATE_BYTES (Codex estimate_response_item_model_visible_bytes)
pub fn estimate_bytes(v: &serde_json::Value) -> usize {
    let raw = serde_json::to_string(v).map(|s| s.len()).unwrap_or(0);
    let (payload, images) = image_payloads(v);
    raw.saturating_sub(payload) + images * IMAGE_ESTIMATE_BYTES
}

fn register_shell_ops(lua: &Lua, t: &Table) -> mlua::Result<()> {
    // shell_split(cmd) -> argv | nil, compound: POSIX-shell word splitting (nil when the quoting
    // is malformed) plus whether the command uses compound syntax outside quotes (`;` `&` `|`
    // `<` `>` newline, `$(…)` or backticks) — callers matching command rules must not treat a
    // compound command as its first word
    t.set("shell_split", lua.create_function(|_, cmd: String| Ok((shlex::split(&cmd), is_compound(&cmd))))?)?;
    // redact(value) -> value: the unified redactor (SPEC §3.3.1; mare-shared redact.rs) — strings
    // lose credential-looking parts, tables lose the values of sensitive keys (recursively)
    t.set(
        "redact",
        lua.create_function(|lua, v: mlua::Value| match v {
            mlua::Value::String(s) => {
                Ok(mlua::Value::String(lua.create_string(mare_shared::redact::redact_str(&s.to_string_lossy()))?))
            }
            mlua::Value::Table(_) => {
                let j = mare_shared::lua::lua_to_json(lua, v)?;
                mare_shared::lua::json_to_lua(lua, &mare_shared::redact::redact_json(&j))
            }
            other => Ok(other),
        })?,
    )?;
    // dangerous(cmd, {shell = "bash"|"powershell"}) -> rule name ("forced_rm" |
    // "windows_force_delete") | nil, literal commands {argv…} — built-in dangerous-command rules
    // (Codex command_safety, SPEC §5.9 part 5.5); the list of commands lets plugins add their own
    t.set(
        "dangerous",
        lua.create_function(|lua, (cmd, opts): (mlua::Value, Option<mlua::Table>)| {
            use mlua::FromLua;
            let ps = opts
                .as_ref()
                .and_then(|o| o.get::<Option<String>>("shell").ok().flatten())
                .is_some_and(|s| s == "powershell");
            let windows = ps || cfg!(windows);
            let (m, cmds) = match cmd {
                mlua::Value::String(s) => {
                    let s = s.to_str()?;
                    let m = crate::danger::dangerous(&s, ps, windows);
                    let cmds = if ps { vec![] } else { crate::danger::literal_commands(&s) };
                    (m, cmds)
                }
                mlua::Value::Table(tbl) => {
                    let argv = Vec::<String>::from_lua(mlua::Value::Table(tbl), lua)?;
                    let m = crate::danger::dangerous_argv(&argv, windows);
                    (m, if argv.is_empty() { vec![] } else { vec![argv] })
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
        })?,
    )?;
    // shell_parse(cmd, {shell = "bash"|"powershell", budget_ms?, max_nodes?, safe_sinks?}) ->
    //   {analyzable, reason?, segments = {{argv, op?}}, script?}: plain-word segments joined by
    //   && || ; | (SPEC §5.9 part five); anything dynamic is not analyzable (see shellparse.rs)
    t.set(
        "shell_parse",
        lua.create_function(|lua, (cmd, opts): (Value, Option<mlua::Table>)| {
            use crate::shellparse::{
                Budget, Shell, literal_argv_candidates, literal_candidates, parse_argv, parse_with,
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
            // extra fixed-sink redirect targets (plugin extension point, SPEC §5.9 part five)
            let sinks: Vec<String> = opts
                .as_ref()
                .and_then(|o| o.get::<Option<Vec<String>>>("safe_sinks").ok().flatten())
                .unwrap_or_default();
            let (p, mut literals) = match cmd {
                Value::String(s) => {
                    let src = s.to_str()?;
                    (parse_with(&src, shell, budget, &sinks), literal_candidates(&src, shell, budget))
                }
                Value::Table(tbl) => {
                    let argv = Vec::<String>::from_lua(Value::Table(tbl), lua)?;
                    let literals = literal_argv_candidates(&argv);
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
                for candidate in literal_candidates(script, shell, budget) {
                    if !literals.iter().any(|existing| existing == &candidate) {
                        literals.push(candidate);
                    }
                }
            }
            literals
                .retain(|s| !matches!(s.as_str(), "/dev/null" | "/dev/stdout" | "/dev/stderr" | "NUL" | "&1" | "&2"));
            let out = lua.create_table()?;
            out.set("analyzable", p.analyzable)?;
            out.set("reason", p.reason)?;
            out.set("script", p.script)?;
            out.set("literal_paths", literals)?;
            let segs = lua.create_table()?;
            for s in p.segments {
                let seg = lua.create_table()?;
                seg.set("unwrapped", crate::danger::unwrap_argv(&s.argv))?;
                seg.set("argv", s.argv)?;
                seg.set("op", s.op)?;
                segs.push(seg)?;
            }
            out.set("segments", segs)?;
            Ok(out)
        })?,
    )?;
    Ok(())
}

fn register_token_and_style_ops(lua: &Lua, t: &Table) -> mlua::Result<()> {
    // tokens(string | table) -> the one token estimate (SPEC §5.5.1; compaction, /context and
    // providers all use it): text is bytes / 4 (Codex approx_token_count), a table is its JSON
    // with each inline image counted as IMAGE_ESTIMATE_BYTES instead of its base64 payload
    t.set(
        "tokens",
        lua.create_function(|lua, v: Value| {
            Ok(match v {
                Value::String(s) => approx_tokens(s.as_bytes().len()),
                Value::Nil => 0,
                v @ Value::Table(_) => approx_tokens(estimate_bytes(&mare_shared::lua::lua_to_json(lua, v)?)),
                other => approx_tokens(other.to_string()?.len()),
            })
        })?,
    )?;
    t.set("image_tokens", approx_tokens(IMAGE_ESTIMATE_BYTES))?;
    crate::yaml::install(lua, t)?;
    t.set("width", lua.create_function(|_, s: String| Ok(mare_shared::style::str_width(&s)))?)?;
    t.set(
        "trunc_width",
        lua.create_function(|_, (s, w): (String, usize)| Ok(mare_shared::style::truncate_str(&s, w, "…")))?,
    )?;
    t.set("sanitize", lua.create_function(|_, s: String| Ok(mare_shared::style::sanitize(&s)))?)?;
    t.set(
        "fuzzy",
        lua.create_function(|_, (q, items, limit): (String, Vec<String>, Option<usize>)| {
            Ok(fuzzy(&q, items, limit.unwrap_or(50)))
        })?,
    )?;
    Ok(())
}

fn register_line_ops(lua: &Lua, t: &Table) -> mlua::Result<()> {
    // split_lines(s, from?, to?) -> lines, total. Lines as `str::lines` splits them; with `from`
    // only lines from..=to (1-based, `to` default the end) become Lua strings — a window of a
    // big file doesn't build one string per line. Bounds act like Lua's `for i = from, to` over
    // the full list (a fractional `from` selects nothing, `to` is floored); `total` counts all.
    t.set(
        "split_lines",
        lua.create_function(|_, (s, from, to): (mlua::LuaString, Option<f64>, Option<f64>)| {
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
        })?,
    )?;
    // is_utf8(s) -> whether s is valid UTF-8 (the same strings Lua's strict utf8.len accepts:
    // no overlongs, surrogates or code points past U+10FFFF), validated without a Lua loop
    t.set("is_utf8", lua.create_function(|_, s: mlua::LuaString| Ok(std::str::from_utf8(&s.as_bytes()).is_ok()))?)?;
    Ok(())
}

pub fn install(lua: &Lua, mare: &Table, cwd: PathBuf) -> mlua::Result<()> {
    let t = lua.create_table()?;
    t.set(
        "regex",
        lua.create_function(|lua, p: String| match regex::Regex::new(&p) {
            Ok(r) => Ok(MultiValue::from_vec(vec![Value::UserData(lua.create_userdata(Regex(r))?)])),
            Err(e) => nil_err(lua, e),
        })?,
    )?;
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
mod shell_tests {
    use super::{IMAGE_ESTIMATE_BYTES, approx_tokens, cut, estimate_bytes, is_compound};

    #[test]
    fn token_estimate_counts_bytes_and_images_as_a_constant() {
        assert_eq!(approx_tokens("abcd".len()), 1);
        assert_eq!(approx_tokens("中文".len()), 2, "6 bytes, not 2 characters");
        let img = |data: &str| serde_json::json!([{ "type": "text", "text": "hi" }, { "type": "image", "mime": "image/png", "data": data }]);
        let small = estimate_bytes(&img("eA=="));
        let huge = estimate_bytes(&img(&"A".repeat(2_000_000)));
        assert_eq!(small, huge, "the payload size doesn't matter");
        assert!((IMAGE_ESTIMATE_BYTES..IMAGE_ESTIMATE_BYTES + 100).contains(&small), "{small}");
        let url = serde_json::json!({ "type": "input_image", "image_url": format!("data:image/png;base64,{}", "A".repeat(100_000)) });
        assert!(estimate_bytes(&url) < IMAGE_ESTIMATE_BYTES + 100);
        let anthropic = serde_json::json!({ "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "A".repeat(50_000) } });
        assert!(estimate_bytes(&anthropic) < 2 * IMAGE_ESTIMATE_BYTES, "{}", estimate_bytes(&anthropic));
    }

    #[test]
    fn cut_never_splits_utf8() {
        let s = "a日本🙂b".as_bytes(); // 1 + 3 + 3 + 4 + 1 bytes
        let c = |n, tail, chars| std::str::from_utf8(cut(s, n, tail, chars)).unwrap().to_string();
        assert_eq!(c(5, false, false), "a日"); // byte 5 is inside 本: back off
        assert_eq!(c(7, false, false), "a日本");
        assert_eq!(c(3, true, false), "b"); // the cut lands inside 🙂: move forward
        assert_eq!(c(5, true, false), "🙂b");
        assert_eq!(c(0, false, false), "");
        assert_eq!(c(99, true, false), "a日本🙂b");
        assert_eq!(c(3, false, true), "a日本");
        assert_eq!(c(2, true, true), "🙂b");
        assert_eq!(c(0, true, true), "");
        assert_eq!(c(9, true, true), "a日本🙂b");
        // not UTF-8: code-point units fall back to bytes
        assert_eq!(cut(b"ab\xffcd", 3, false, true), b"ab\xff");
        assert_eq!(cut(b"ab\xffcd", 3, true, true), b"\xffcd");
    }

    #[test]
    fn compound_detection() {
        for c in ["git push; rm -rf /", "a && b", "a | b", "echo $(id)", "echo `id`", "x > f", "a\nb", "echo \"$(id)\""]
        {
            assert!(is_compound(c), "{c}");
        }
        for c in ["git push origin main", "echo 'a; b | c'", "echo \"a && b\"", "grep -r \\; ."] {
            assert!(!is_compound(c), "{c}");
        }
    }
}

#[cfg(test)]
mod lua_tests {
    #[test]
    fn patch_paths_parse_without_reading_files() {
        let dir = tempfile::tempdir().unwrap();
        let lua = mlua::Lua::new();
        let mare = lua.create_table().unwrap();
        super::install(&lua, &mare, dir.path().to_path_buf()).unwrap();
        lua.globals().set("mare", mare).unwrap();
        lua.load(
            r#"
            local paths, err = mare.text.patch_paths([[*** Begin Patch
*** Add File: missing/add
+new
*** Delete File: missing/delete
*** Update File: missing/source
*** Move to: missing/target
@@
-old
+new
*** End Patch]])
            assert(paths, err)
            assert(#paths == 3)
            assert(paths[1].kind == "add" and paths[1].path == "missing/add")
            assert(paths[2].kind == "delete" and paths[2].path == "missing/delete")
            assert(paths[3].kind == "update" and paths[3].path == "missing/source"
                and paths[3].move_to == "missing/target")
            local bad, why = mare.text.patch_paths("not a patch")
            assert(bad == nil and type(why) == "string")
            local empty = mare.text.patch_paths("*** Begin Patch\n*** End Patch")
            assert(empty == nil)
            "#,
        )
        .exec()
        .unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "parsing must not touch files");
    }

    /// The read / edit tools swapped Lua's `utf8.len` and a full `split_lines` + slice for
    /// these two: they must answer exactly the same.
    #[test]
    fn is_utf8_and_windowed_split_lines_match_the_lua_they_replace() {
        let lua = mlua::Lua::new();
        let mare = lua.create_table().unwrap();
        super::install(&lua, &mare, std::env::temp_dir()).unwrap();
        lua.globals().set("mare", mare).unwrap();
        let utf8_len_ok: mlua::Function = lua.load("return function(s) return utf8.len(s) ~= nil end").eval().unwrap();
        let is_utf8: mlua::Function = lua.load("return mare.text.is_utf8").eval().unwrap();
        // random byte strings biased towards UTF-8 lead/continuation bytes and edge values
        let pool = [0x00, 0x0a, 0x41, 0x7f, 0x80, 0xbf, 0xc0, 0xc2, 0xdf, 0xe0, 0xed, 0xef, 0xf0, 0xf4, 0xf5, 0xff];
        let mut x = 0x9e37_79b9_7f4a_7c15_u64;
        for n in 0..20_000 {
            let mut s = vec![];
            for _ in 0..n % 9 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                s.push(if x.is_multiple_of(3) { (x >> 8) as u8 } else { pool[(x >> 20) as usize % pool.len()] });
            }
            let s = lua.create_string(&s).unwrap();
            let want: bool = utf8_len_ok.call(&s).unwrap();
            assert_eq!(is_utf8.call::<bool>(&s).unwrap(), want, "{:?}", s.as_bytes());
        }
        let same: mlua::Function = lua
            .load(
                r#"return function(s, from, to)
                    local all = mare.text.split_lines(s)
                    local want = {}
                    for i = from, math.min(#all, to) do want[#want + 1] = all[i] end
                    local got, total = mare.text.split_lines(s, from, to)
                    if total ~= #all or #got ~= #want then return false end
                    for i = 1, #want do if got[i] ~= want[i] then return false end end
                    return true
                end"#,
            )
            .eval()
            .unwrap();
        for s in ["", "\n", "a", "a\n", "a\r\nb", "a\r\nb\r\n", "\r", "a\r", "x\n\ny\n\n", "a\rb\nc"] {
            for (from, to) in [(1.0, 1.0), (1.0, 2000.0), (2.0, 3.0), (3.0, 2.0), (5.0, 9.0), (2.0, 2.5), (1.5, 9.0)] {
                assert!(same.call::<bool>((s, from, to)).unwrap(), "{s:?} {from}..{to}");
            }
        }
    }
}
