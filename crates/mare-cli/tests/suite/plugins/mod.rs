//! User plugins through the host: a two-layer plugin (`init.lua` + `lua/` modules) reloads its
//! modules (Neovim runtimepath style).

mod declaration_checks;
mod lifecycle;
mod mcp;
mod overrides;
mod runtime_apis;
mod slots;
