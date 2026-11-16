//! Subcommand dispatch for `mare <subcommand>` invocations.

use std::path::Path;

use anyhow::Result;
use mare_config::Config;
use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

use crate::cli::{Cli, Cmd, McpCmd, ModelsCmd, PeerCmd, PkgCmd, RpcCmd, SandboxCmd, SessionCmd, TokenCmd};

/// Dispatch a CLI subcommand. Returns `Ok(Some(exit_code))` when the subcommand handled the
/// invocation, or `Ok(None)` when execution should continue into normal host startup (e.g. `acp`).
pub(crate) async fn dispatch(cmd: &Cmd, cli: &Cli, cwd: &Path) -> Result<Option<i32>> {
    match cmd {
        Cmd::Pkg { action } => {
            pkg_cli(action, cli, cwd).await?;
            Ok(Some(0))
        }
        Cmd::Trust { revoke } => {
            mare_config::trust::set(cwd, !revoke)?;
            println!("{} {}", if *revoke { "untrusted" } else { "trusted" }, cwd.display());
            Ok(Some(0))
        }
        Cmd::Session { action: SessionCmd::New } => Ok(Some(session_new(cwd, cli.name.clone()).await?)),
        Cmd::Runtime => {
            println!("{}", mare_plugin::runtime::ensure()?.display());
            Ok(Some(0))
        }
        Cmd::Init => {
            for l in mare_plugin::runtime::init()? {
                println!("{l}");
            }
            Ok(Some(0))
        }
        Cmd::Plugins { dump: _, json } => {
            // the tree a headless run would start: the same flags (--clean/--no-plugins,
            // --approve/--no-approve, --set, --model …), config and trust resolution
            let mode = Mode::Print;
            let (cfg, trust, trusted, no_plugins) = crate::build_cli_config_and_trust(cli, cwd, mode);
            let mut opts =
                crate::build_host_options(cli, cwd, mode, &cfg, &trust, trusted, no_plugins, "", Default::default());
            opts.args["no_session"] = serde_json::Value::Bool(true);
            Ok(Some(crate::plugins_cmd::run(opts, *json).await?))
        }
        Cmd::Doctor { fix, json } => {
            let trusted = mare_config::trust::decision(cwd).unwrap_or(false);
            Ok(Some(crate::doctor::run(cwd, trusted, *fix, *json).await?))
        }
        Cmd::Login { provider, with_api_key, device_auth } => {
            let req = if provider.as_deref() == Some("status") {
                crate::login_cmd::Request::Status
            } else {
                crate::login_cmd::Request::Login {
                    provider: provider.clone(),
                    with_api_key: *with_api_key,
                    device_auth: *device_auth,
                }
            };
            Ok(Some(crate::login_cmd::run(cwd, req).await?))
        }
        Cmd::Logout { provider } => {
            Ok(Some(crate::login_cmd::run(cwd, crate::login_cmd::Request::Logout(provider.clone())).await?))
        }
        Cmd::Models { action: ModelsCmd::Refresh } => {
            Ok(Some(crate::login_cmd::run(cwd, crate::login_cmd::Request::ModelsRefresh).await?))
        }
        Cmd::Completion { shell } => {
            use clap::CommandFactory;
            clap_complete::generate(*shell, &mut Cli::command(), "mare", &mut std::io::stdout());
            Ok(Some(0))
        }
        Cmd::Sandbox { action } => {
            let cfg = mare_plugin::config_load::load(cwd, false).await?;
            let code = match action {
                SandboxCmd::Setup { remove, deny_read, no_default_deny_read } => {
                    crate::sandbox_cmd::setup(&cfg.value, *remove, deny_read, *no_default_deny_read)
                }
                SandboxCmd::Status { require_full } => crate::sandbox_cmd::status(*require_full),
            };
            Ok(Some(code))
        }
        Cmd::Test { paths, filter, update_snapshots } => {
            let no_plugins = cli.no_plugins || cli.clean;
            let trusted = !cli.no_approve && (cli.approve || mare_config::trust::decision(cwd).unwrap_or(false));
            Ok(Some(crate::test_cmd::run(cwd, trusted, no_plugins, paths, filter.as_deref(), *update_snapshots).await?))
        }
        Cmd::Token { action: TokenCmd::Rotate { accept_partial } } => {
            let mut accepted_host_protect = false;
            for name in accept_partial {
                let caps = mare_binding::ossandbox::Cap::parse_accept(name).map_err(anyhow::Error::msg)?;
                if caps.contains(&mare_binding::ossandbox::Cap::FsHostProtect) {
                    accepted_host_protect = true;
                }
            }
            mare_binding::http_serve::rotate_host_token_with_partial(accepted_host_protect)
                .map_err(anyhow::Error::msg)?;
            println!("rotated host token");
            Ok(Some(0))
        }
        Cmd::Mcp { action } => {
            let (name, server) = match action {
                McpCmd::List => ("list", None),
                McpCmd::ListTools { server } => ("list-tools", Some(server.clone())),
                McpCmd::Enable { server } => ("enable", Some(server.clone())),
                McpCmd::Disable { server } => ("disable", Some(server.clone())),
                McpCmd::Login { server } => ("login", Some(server.clone())),
            };
            let trusted = !cli.no_approve && (cli.approve || mare_config::trust::decision(cwd).unwrap_or(false));
            Ok(Some(mcp_cli(cwd, trusted, cli.approve_mcps, name, server).await?))
        }
        Cmd::Peer { action: PeerCmd::Send { to, text } } => Ok(Some(crate::peer::send_cli(to.as_deref(), text).await?)),
        Cmd::Rpc { action: RpcCmd::Schema } => {
            print!("{}", crate::rpc::schema_text()?);
            Ok(Some(0))
        }
        Cmd::Askpass { prompt } => {
            #[cfg(unix)]
            return Ok(Some(crate::askpass::client(prompt.clone())));
            #[cfg(not(unix))]
            {
                // no sudo on Windows: nothing to answer
                let _ = prompt;
                eprintln!("mare askpass: only available on Unix");
                return Ok(Some(1));
            }
        }
        Cmd::Acp => Ok(None),
    }
}

async fn pkg_cli(action: &PkgCmd, cli: &Cli, cwd: &Path) -> Result<()> {
    let mut cfg = mare_plugin::config_load::load(cwd, false).await?;
    apply_set_overrides(&mut cfg, &cli.set);
    // off the runtime thread; Ctrl-C stops git (SPEC §3.3: cancellable)
    let (v, name) = (cfg.value, if let PkgCmd::Upgrade { name } = action { name.clone() } else { None });
    let op: fn(&serde_json::Value, Option<&str>, mare_pkg::Log) -> anyhow::Result<()> = match action {
        PkgCmd::Sync => |c, _, l| mare_pkg::sync(c, l),
        PkgCmd::Upgrade { .. } => |c, n, l| mare_pkg::upgrade(c, n, l),
        PkgCmd::Restore => |c, _, l| mare_pkg::restore(c, l),
        PkgCmd::List => |c, _, l| mare_pkg::list(c, l),
        PkgCmd::Clean => |c, _, l| mare_pkg::remove_unused(c, l),
    };
    mare_plugin::pkg_binding::run_cli(move |log| op(&v, name.as_deref(), log)).await
}

pub(crate) fn apply_set_overrides(cfg: &mut Config, overrides: &[(String, serde_json::Value)]) {
    for (k, v) in overrides {
        cfg.set_dotted(k, v.clone());
    }
}

/// `mare mcp …`: a headless host whose `mcp` plugin answers the `mcp/cli` event.
async fn mcp_cli(cwd: &Path, trusted: bool, approve: bool, action: &str, server: Option<String>) -> Result<i32> {
    let opts = HostOptions {
        cwd: cwd.to_path_buf(),
        mode: Mode::Print,
        config: serde_json::json!({}),
        load_init: true,
        project_trusted: trusted,
        args: serde_json::json!({ "no_session": true, "approve_mcps": approve }),
        no_user_plugins: false,
    };
    let host = Host::new(opts).await?;
    let lua = host.lua();
    let req = lua.create_table()?;
    req.set("action", action)?;
    req.set("server", server)?;
    req.set("lines", lua.create_table()?)?;
    req.set("code", 0)?;
    host.kernel.emit("mcp/cli", mlua::MultiValue::from_vec(vec![mlua::Value::Table(req.clone())])).await;
    let lines: mlua::Table = req.get("lines")?;
    if lines.raw_len() == 0 {
        println!("the mcp plugin is disabled");
    }
    for l in lines.sequence_values::<String>().flatten() {
        println!("{l}");
    }
    let code: i32 = req.get("code")?;
    host.shutdown().await;
    Ok(code)
}

/// `mare session new`: the session plugin creates the session file (header only) and indexes it;
/// its id goes to stdout (Cursor `create-chat`).
async fn session_new(cwd: &Path, name: Option<String>) -> Result<i32> {
    let opts = HostOptions {
        cwd: cwd.to_path_buf(),
        mode: Mode::Print,
        config: serde_json::json!({}),
        load_init: false,
        project_trusted: false,
        args: serde_json::json!({ "session_new": true, "name": name }),
        no_user_plugins: true,
    };
    let host = Host::new(opts).await?;
    let mut id = None;
    if let Some(s) = host.service_table("session")
        && let Ok(info) = s.get::<mlua::Function>("info")
        && let Ok(mlua::Value::Table(t)) = info.call_async::<mlua::Value>((s, mlua::Value::Nil)).await
        && t.get::<Option<String>>("path").ok().flatten().is_some()
    {
        id = t.get::<Option<String>>("id").ok().flatten();
    }
    host.shutdown().await;
    match id {
        Some(id) => {
            println!("{id}");
            Ok(0)
        }
        None => {
            eprintln!("mare: no session created (sessions are off?)");
            Ok(1)
        }
    }
}
