//! Built-in preset texts: preset sources and their loadable chunks (`ui_prelude`, `keymap`,
//! `i18n`, `test`, ...), `NEWS.md`, read-only resources under `preset/resources/`, the LuaLS `types/`
//! table and the bundled `skills/`.

#[cfg(not(debug_assertions))]
use crate::runtime_archive;

/// Format version for `$XDG_STATE_HOME/mare/news.json` (`preset/plugins/lua/plugins/news.lua`).
pub const NEWS_VERSION: u32 = 1;

fn preset_source(rel: &'static str) -> std::borrow::Cow<'static, str> {
    #[cfg(debug_assertions)]
    {
        let p = std::path::Path::new(preset_dir!()).join(rel);
        std::borrow::Cow::Owned(std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("reading preset/{rel}: {e}")))
    }
    #[cfg(not(debug_assertions))]
    {
        std::borrow::Cow::Owned(
            runtime_archive::get(rel).unwrap_or_else(|| panic!("missing preset/{rel} in runtime archive")),
        )
    }
}

pub fn ui_prelude() -> std::borrow::Cow<'static, str> {
    preset_source("ui_prelude.lua")
}
pub fn ui_components() -> std::borrow::Cow<'static, str> {
    preset_source("ui_components.lua")
}
pub fn ui_shell() -> std::borrow::Cow<'static, str> {
    preset_source("ui_shell.lua")
}
pub fn keymap_lua() -> std::borrow::Cow<'static, str> {
    preset_source("keymap.lua")
}
pub fn i18n_lua() -> std::borrow::Cow<'static, str> {
    preset_source("i18n.lua")
}
pub fn test_lua() -> std::borrow::Cow<'static, str> {
    preset_source("test.lua")
}

macro_rules! preset_chunk {
    ($fn_name:ident, $stem:literal, $text_fn:ident) => {
        pub(crate) fn $fn_name() -> std::borrow::Cow<'static, [u8]> {
            #[cfg(not(debug_assertions))]
            {
                std::borrow::Cow::Borrowed(include_bytes!(concat!(
                    env!("OUT_DIR"),
                    "/bytecode/preset_",
                    $stem,
                    ".luac"
                )))
            }
            #[cfg(debug_assertions)]
            {
                std::borrow::Cow::Owned($text_fn().into_owned().into_bytes())
            }
        }
    };
}

preset_chunk!(ui_prelude_chunk, "ui_prelude", ui_prelude);
preset_chunk!(ui_components_chunk, "ui_components", ui_components);
preset_chunk!(ui_shell_chunk, "ui_shell", ui_shell);
preset_chunk!(keymap_chunk, "keymap", keymap_lua);
preset_chunk!(i18n_chunk, "i18n", i18n_lua);
preset_chunk!(test_chunk, "test", test_lua);
pub fn news_text() -> std::borrow::Cow<'static, str> {
    #[cfg(debug_assertions)]
    {
        preset_source("NEWS.md")
    }
    #[cfg(not(debug_assertions))]
    {
        use std::io::Read as _;
        static NEWS_DEFLATE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/news.deflate"));
        let mut decoder = flate2::read::DeflateDecoder::new(NEWS_DEFLATE);
        let mut out = String::new();
        decoder.read_to_string(&mut out).expect("invalid embedded news.deflate");
        std::borrow::Cow::Owned(out)
    }
}

/// Maximum decompressed size of a read-only plugin resource (32 MiB).
const MAX_PLUGIN_RESOURCE_BYTES: u64 = 32 * 1024 * 1024;

/// Validate a relative resource path (no leading slash, backslashes, NUL, or `..` components).
pub(crate) fn validate_resource_path(rel: &str) -> Result<String, String> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') || rel.contains('\0') {
        return Err(format!("invalid resource path: {rel:?}"));
    }
    let mut parts = Vec::new();
    for comp in std::path::Path::new(rel).components() {
        match comp {
            std::path::Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
            _ => return Err(format!("invalid resource path: {rel:?}")),
        }
    }
    if parts.is_empty() {
        return Err(format!("invalid resource path: {rel:?}"));
    }
    Ok(parts.join("/"))
}

/// Decode raw resource bytes into UTF-8 text, transparently gunzipping `.gz` files.
pub(crate) fn decode_resource_bytes(rel: &str, bytes: &[u8]) -> Result<String, String> {
    use std::io::Read as _;
    if rel.ends_with(".gz") {
        let decoder = flate2::read::GzDecoder::new(std::io::Cursor::new(bytes));
        let mut buf = Vec::new();
        decoder
            .take(MAX_PLUGIN_RESOURCE_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("decompressing resource {rel}: {e}"))?;
        if (buf.len() as u64) > MAX_PLUGIN_RESOURCE_BYTES {
            return Err(format!("resource {rel} exceeds maximum decompressed size"));
        }
        String::from_utf8(buf).map_err(|e| format!("resource {rel} is not valid UTF-8: {e}"))
    } else {
        if (bytes.len() as u64) > MAX_PLUGIN_RESOURCE_BYTES {
            return Err(format!("resource {rel} exceeds maximum size"));
        }
        String::from_utf8(bytes.to_vec()).map_err(|e| format!("resource {rel} is not valid UTF-8: {e}"))
    }
}

/// Read a built-in read-only resource under `preset/resources/<rel>` (gunzipping `.gz` files
/// transparently). Returns `Ok(None)` when the resource does not exist.
pub fn read_builtin_resource(rel: &str) -> Result<Option<String>, String> {
    let norm = validate_resource_path(rel)?;
    #[cfg(debug_assertions)]
    {
        let root = std::path::Path::new(preset_dir!()).join("resources");
        let path = root.join(&norm);
        match std::fs::read(&path) {
            Ok(bytes) => decode_resource_bytes(&norm, &bytes).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("reading preset/resources/{norm}: {e}")),
        }
    }
    #[cfg(not(debug_assertions))]
    {
        const BUILTIN_RESOURCES: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/builtin_resources.rs"));
        match BUILTIN_RESOURCES.iter().find(|(k, _)| *k == norm.as_str()) {
            Some((_, bytes)) => decode_resource_bytes(&norm, bytes).map(Some),
            None => Ok(None),
        }
    }
}
/// LuaLS definitions, `(path under types/, text)`: the entry `mare.lua` (`---@class mare` and
/// its scalar fields) and one `mare/<namespace>.lua` per namespace. A test keeps the list
/// equal to `preset/types/` (`tests::types_list_matches_the_directory`).
pub fn types_texts() -> Vec<(&'static str, std::borrow::Cow<'static, str>)> {
    const TYPE_FILES: &[&str] = &[
        "mare.lua",
        "cordis.lua",
        "mare_lib.lua",
        "mare_lib/baseline_page.lua",
        "mare_lib/context_overflow.lua",
        "mare_lib/dsml_strip.lua",
        "mare_lib/env_error.lua",
        "mare_lib/local_spill.lua",
        "mare_lib/media.lua",
        "mare_lib/native_of.lua",
        "mare_lib/reload_report.lua",
        "mare_lib/repair_tool_order.lua",
        "mare_lib/schema_sanitize.lua",
        "mare_lib/table_revision.lua",
        "mare_lib/transcript_projector.lua",
        "mare/approvals.lua",
        "mare/app.lua",
        "mare/subagent.lua",
        "mare/config.lua",
        "mare/plugin_options.gen.lua",
        "mare/events.lua",
        "mare/events.gen.lua",
        "mare/flags.lua",
        "mare/fs.lua",
        "mare/host/prims.lua",
        "mare/i18n.lua",
        "mare/keymap.lua",
        "mare/loader.lua",
        "mare/host/loader.lua",
        "mare/host/kernel.lua",
        "mare/mcp.lua",
        "mare/net.lua",
        "mare/plugins.lua",
        "mare/presentations.lua",
        "mare/proc.lua",
        "mare/profile.lua",
        "mare/content.lua",
        "mare/sandbox.lua",
        "mare/schema.lua",
        "mare/services/agent.gen.lua",
        "mare/services/approvals.gen.lua",
        "mare/services/changes.gen.lua",
        "mare/services/commands.gen.lua",
        "mare/services/compact.gen.lua",
        "mare/services/context.gen.lua",
        "mare/services/conversations.gen.lua",
        "mare/services/copy.gen.lua",
        "mare/services/ctx.lua",
        "mare/services/environments.gen.lua",
        "mare/services/images.gen.lua",
        "mare/services/model.gen.lua",
        "mare/services/models.lua",
        "mare/services/panel_spec_v1.gen.lua",
        "mare/services/permission_preset.gen.lua",
        "mare/services/permissions.gen.lua",
        "mare/services/review.gen.lua",
        "mare/services/update-check.gen.lua",
        "mare/services/workspace.gen.lua",
        "mare/services/contracts/schema.lua",
        "mare/services/contracts/events.lua",
        "mare/services/contracts/agent.lua",
        "mare/services/contracts/compact.lua",
        "mare/services/contracts/context.lua",
        "mare/services/contracts/commands.lua",
        "mare/services/contracts/file_ref.lua",
        "mare/services/contracts/fs.lua",
        "mare/services/contracts/hooks.lua",
        "mare/services/contracts/conversations.lua",
        "mare/services/contracts/jobs.lua",
        "mare/services/contracts/kernel.lua",
        "mare/services/contracts/cells.lua",
        "mare/services/contracts/llm.lua",
        "mare/services/contracts/options.lua",
        "mare/services/contracts/mcp.lua",
        "mare/services/contracts/message.lua",
        "mare/services/contracts/approvals.lua",
        "mare/services/contracts/changes.lua",
        "mare/services/contracts/copy.lua",
        "mare/services/contracts/environments.lua",
        "mare/services/contracts/images.lua",
        "mare/services/contracts/permissions.lua",
        "mare/services/contracts/review.lua",
        "mare/services/contracts/update_check.lua",
        "mare/services/contracts/tools.lua",
        "mare/services/contracts/status.lua",
        "mare/services/contracts/query.lua",
        "mare/services/contracts/session.lua",
        "mare/services/contracts/subagent.lua",
        "mare/services/contracts/tasks.lua",
        "mare/services/contracts/terminal.lua",
        "mare/services/contracts/plugins.lua",
        "mare/services/contracts/spill.lua",
        "mare/services/contracts/proc.lua",
        "mare/services/contracts/theme.lua",
        "mare/services/contracts/locale.lua",
        "mare/services/contracts/ui.lua",
        "mare/services/contracts/usage.lua",
        "mare/services/contracts/web.lua",
        "mare/services/contracts/workspace.lua",
        "mare/services/contracts/webserver.lua",
        "mare/services/file_ref.gen.lua",
        "mare/services/fs.gen.lua",
        "mare/services/hooks.gen.lua",
        "mare/services/jobs.gen.lua",
        "mare/services/kernel.gen.lua",
        "mare/services/mcp.gen.lua",
        "mare/host/contracts.lua",
        "mare/host/bus.lua",
        "mare/host/policy.lua",
        "mare/host/service.lua",
        "mare/services/llm.gen.lua",
        "mare/services/options.gen.lua",
        "mare/services/query.gen.lua",
        "mare/services/plugins.gen.lua",
        "mare/services/spill.gen.lua",
        "mare/services/proc.gen.lua",
        "mare/services/message.gen.lua",
        "mare/services/cells.gen.lua",
        "mare/services/session.gen.lua",
        "mare/services/status.gen.lua",
        "mare/services/subagent.gen.lua",
        "mare/services/tasks.gen.lua",
        "mare/services/terminal.gen.lua",
        "mare/services/theme.gen.lua",
        "mare/services/locale.gen.lua",
        "mare/services/tools.gen.lua",
        "mare/services/ui.gen.lua",
        "mare/services/usage.gen.lua",
        "mare/services/web.gen.lua",
        "mare/services/web_asset_info.gen.lua",
        "mare/services/web_panel_info.gen.lua",
        "mare/services/web_provenance_info.gen.lua",
        "mare/services/webserver.gen.lua",
        "mare/webserver.lua",
        "mare/stream.lua",
        "mare/std.lua",
        "mare/store.lua",
        "mare/spill.lua",
        "mare/state.lua",
        "mare/target.lua",
        "mare/task.lua",
        "mare/test.lua",
        "mare/time.lua",
        "mare/text.lua",
        "mare/ui.lua",
        "mare/workspace.lua",
    ];
    #[cfg(not(debug_assertions))]
    {
        let mut archive = runtime_archive::extract_all();
        TYPE_FILES
            .iter()
            .map(|&rel| {
                let text = archive
                    .remove(&format!("types/{rel}"))
                    .unwrap_or_else(|| panic!("missing preset/types/{rel} in runtime archive"));
                (rel, std::borrow::Cow::Owned(text))
            })
            .collect()
    }
    #[cfg(debug_assertions)]
    {
        let root = std::path::Path::new(preset_dir!()).join("types");
        TYPE_FILES
            .iter()
            .map(|&rel| {
                let text = std::fs::read_to_string(root.join(rel))
                    .unwrap_or_else(|e| panic!("reading preset/types/{rel}: {e}"));
                (rel, std::borrow::Cow::Owned(text))
            })
            .collect()
    }
}

/// Bundled skill files, `(path under skills/, text)`: every file shipped under `preset/skills/`.
pub fn skill_texts() -> Vec<(String, std::borrow::Cow<'static, str>)> {
    #[cfg(not(debug_assertions))]
    {
        let mut entries: Vec<_> = runtime_archive::list_prefix("skills/")
            .into_iter()
            .map(|(rel, text)| (rel, std::borrow::Cow::Owned(text)))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        entries
    }
    #[cfg(debug_assertions)]
    {
        let root = std::path::Path::new(preset_dir!()).join("skills");
        let mut out = Vec::new();
        let mut stack = vec![root.clone()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.is_file() {
                    let rel = p.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
                    let text =
                        std::fs::read_to_string(&p).unwrap_or_else(|err| panic!("reading preset/skills/{rel}: {err}"));
                    out.push((rel, std::borrow::Cow::Owned(text)));
                }
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }
}

#[cfg(test)]
mod tests {
    /// `types_texts()` ships exactly the files in `preset/types/` (a new namespace file must be
    /// listed, a removed one dropped), and each listed text is that file.
    #[test]
    fn types_list_matches_the_directory() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/types");
        let mut on_disk = vec![];
        let mut stack = vec![root.clone()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x == "lua") {
                    on_disk.push(p.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/"));
                }
            }
        }
        on_disk.sort();
        let listed = super::types_texts();
        let mut names: Vec<String> = listed.iter().map(|(n, _)| n.to_string()).collect();
        names.sort();
        assert_eq!(names, on_disk);
        for (rel, text) in &listed {
            assert_eq!(text.as_ref(), std::fs::read_to_string(root.join(rel)).unwrap(), "{rel}");
        }
        // Verify runtime extraction sources (deflate-archived in release builds) also match disk.
        let preset_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset");
        assert!(super::read_builtin_resource("../NEWS.md").is_err(), "path traversal must be rejected");
        assert_eq!(super::read_builtin_resource("does-not-exist.json").unwrap(), None);
        let bundled_mdev_text = super::read_builtin_resource("models_dev.json.gz")
            .expect("read built-in models_dev.json.gz")
            .expect("built-in models_dev.json.gz present");
        let bundled_mdev: serde_json::Value =
            serde_json::from_str(&bundled_mdev_text).expect("valid bundled models_dev JSON");
        assert_eq!(bundled_mdev["source"], "https://models.dev/api.json");
        assert!(bundled_mdev["license"].as_str().unwrap_or("").contains("MIT"));
        let providers = bundled_mdev["providers"].as_object().expect("providers map");
        for pid in [
            "anthropic",
            "deepseek",
            "google",
            "kimi-code-plan-cn",
            "kimi-code-plan-global",
            "minimax",
            "minimax-cn",
            "moonshotai",
            "moonshotai-cn",
            "openai",
            "opencode-go",
            "openrouter",
            "zai",
            "zai-coding-plan",
            "zhipuai",
            "zhipuai-coding-plan",
        ] {
            assert!(providers.contains_key(pid), "bundled models.dev snapshot missing `{pid}`");
        }
        let reasoning_options_count: usize = providers
            .values()
            .filter_map(|p| p.as_object())
            .flat_map(|pm| pm.values())
            .filter(|m| m.get("reasoning_options").and_then(|v| v.as_array()).is_some_and(|a| !a.is_empty()))
            .count();
        assert!(
            reasoning_options_count > 100,
            "bundled models.dev snapshot must preserve reasoning_options metadata (got {reasoning_options_count})"
        );
        assert_eq!(
            crate::loader::builtin_text("agent").unwrap().as_ref(),
            std::fs::read_to_string(preset_root.join("plugins/agent.lua")).unwrap()
        );
        let mod_texts = crate::loader::builtin_module_texts();
        assert!(!mod_texts.is_empty());
        for (rel, text) in mod_texts.iter().take(5) {
            assert_eq!(
                text.as_ref(),
                std::fs::read_to_string(preset_root.join("plugins/lua").join(rel)).unwrap(),
                "{rel}"
            );
        }
        assert_eq!(super::news_text().as_ref(), std::fs::read_to_string(preset_root.join("NEWS.md")).unwrap());
    }

    #[test]
    fn bundled_skills_match_preset_directory() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/skills");
        let mut on_disk = Vec::new();
        let mut stack = vec![root.clone()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.is_file() {
                    on_disk.push(p.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/"));
                }
            }
        }
        on_disk.sort();
        let listed = super::skill_texts();
        let names: Vec<String> = listed.iter().map(|(n, _)| n.clone()).collect();
        assert_eq!(names, on_disk);
        assert!(names.iter().any(|n| n == "plugin-authoring/SKILL.md"), "missing bundled plugin-authoring skill");
        for (rel, text) in &listed {
            assert_eq!(text.as_ref(), std::fs::read_to_string(root.join(rel)).unwrap(), "{rel}");
        }
    }

    #[test]
    fn news_text_is_isolated_from_full_runtime_source_archive() {
        let on_disk =
            std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/NEWS.md")).unwrap();
        assert_eq!(super::news_text().as_ref(), on_disk);
        #[cfg(not(debug_assertions))]
        assert!(
            crate::runtime_archive::get("NEWS.md").is_none(),
            "NEWS.md must be stored in its own standalone archive, not inside the ~3.85 MB runtime_sources.deflate"
        );
    }
}
