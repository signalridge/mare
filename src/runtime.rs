//! Runtime directory (Neovim `$VIMRUNTIME` style, SPEC §3.5): read-only copies of the builtin
//! plugin sources and type definitions under `~/.local/share/mare/runtime/`, refreshed when the
//! mare version changes. mare itself still loads builtins from the binary; this directory is for
//! reading, copying into `~/.config/mare/plugins/` to override, and for LuaLS.

use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::kernel::loader::BUILTINS;

pub const TYPES: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/types/mare.lua"));
const UI_COMPONENTS: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lua/ui_components.lua"));
const UI_PRELUDE: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lua/ui_prelude.lua"));

pub fn dir() -> PathBuf {
    crate::paths::data_dir().join("runtime")
}

fn write_ro(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    // previous copy is read-only: make it writable before replacing
    #[cfg(unix)]
    if path.exists() {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644));
    }
    std::fs::write(path, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o444))?;
    }
    Ok(())
}

/// Extract builtins + types if the recorded version differs. Cheap when up to date.
pub fn ensure() -> Result<PathBuf> {
    let dir = dir();
    let stamp = dir.join("VERSION");
    let version = env!("CARGO_PKG_VERSION");
    if std::fs::read_to_string(&stamp).ok().as_deref().map(str::trim) == Some(version) {
        return Ok(dir);
    }
    for (name, code) in BUILTINS {
        write_ro(&dir.join("plugins").join(format!("{name}.lua")), code)?;
    }
    write_ro(&dir.join("lua/ui_components.lua"), UI_COMPONENTS)?;
    write_ro(&dir.join("lua/ui_prelude.lua"), UI_PRELUDE)?;
    write_ro(&dir.join("types/mare.lua"), TYPES)?;
    std::fs::write(&stamp, version)?;
    Ok(dir)
}

const DEFAULT_INIT: &str = r##"-- mare configuration (Lua 5.5). Types: see .luarc.json next to this file.
-- Runtime changes (/model, /effort) are saved to ~/.local/state/mare/state.json, not here.

mare.setup {
  -- model = "openai/gpt-6.1-terra",
  -- effort = "high",
}

-- Override plugin defaults:
-- mare.plugin("tools", { bash_timeout_ms = 120000, edit_mode = "auto" })

-- Packages (installed with `mare pkg sync`):
-- mare.packages { { "signalridge/mare-plugins", only = { "mcp", "todo" } } }

-- Command tools (grep/find are not built in):
-- mare.tool.command {
--   name = "grep",
--   description = "Search file contents with ripgrep.",
--   command = { "rg", "--line-number", "--no-heading", "--max-columns=500", "{pattern}", "{path}" },
--   params = { pattern = { type = "string", required = true }, path = { type = "string", default = "." } },
--   anchors = true,
-- }

-- UI: styles, components, keys
-- mare.ui.style("MareAccent", { fg = "#7aa2f7" })
-- mare.keymap.set("editor", "<C-o>", "transcript")
"##;

/// `mare init`: default init.lua (never overwritten) + .luarc.json pointing at runtime/types.
pub fn init() -> Result<Vec<String>> {
    let rt = ensure()?;
    let cfg = crate::paths::config_dir();
    std::fs::create_dir_all(&cfg)?;
    let mut out = vec![];
    let init = cfg.join("init.lua");
    if init.exists() {
        out.push(format!("kept     {}", init.display()));
    } else {
        std::fs::write(&init, DEFAULT_INIT)?;
        out.push(format!("created  {}", init.display()));
    }
    let luarc = cfg.join(".luarc.json");
    let json = serde_json::json!({
        "$schema": "https://raw.githubusercontent.com/LuaLS/vscode-lua/master/setting/schema.json",
        "runtime.version": "Lua 5.5",
        "workspace.library": [rt.join("types").to_string_lossy()],
        "workspace.checkThirdParty": false,
        "diagnostics.globals": ["mare", "ui"],
    });
    std::fs::write(&luarc, serde_json::to_string_pretty(&json)? + "\n")?;
    out.push(format!("wrote    {}", luarc.display()));
    Ok(out)
}
