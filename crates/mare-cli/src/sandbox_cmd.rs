//! `mare sandbox setup | status` — the Windows enhanced sandbox tier (SPEC §2.2, §5.9).

use mare_binding::winsandbox_user::{self as wsu, Gate};

/// Deny-read list: built-in defaults (unless disabled) + `sandbox.deny_read` + `--deny-read`.
#[cfg_attr(not(windows), allow(dead_code))]
fn deny_list(cfg: &serde_json::Value, extra: &[std::path::PathBuf], no_defaults: bool) -> Vec<std::path::PathBuf> {
    let sb = cfg.get("sandbox");
    let mut more: Vec<std::path::PathBuf> = sb
        .and_then(|s| s.get("deny_read"))
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|p| p.as_str()).map(expand_tilde).collect())
        .unwrap_or_default();
    more.extend(extra.iter().cloned());
    let use_defaults =
        !no_defaults && sb.and_then(|s| s.get("deny_read_defaults")).and_then(|v| v.as_bool()) != Some(false);
    let home = dirs_home();
    let env = |k: &str| std::env::var_os(k).map(std::path::PathBuf::from);
    let defaults = wsu::default_deny_read(&home, env("LOCALAPPDATA").as_deref(), env("APPDATA").as_deref());
    wsu::deny_read_list(defaults, &more, use_defaults)
}

fn expand_tilde(p: &str) -> std::path::PathBuf {
    match p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        Some(rest) => dirs_home().join(rest),
        None => p.into(),
    }
}

fn dirs_home() -> std::path::PathBuf {
    std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(Into::into).unwrap_or_default()
}

pub fn setup(cfg: &serde_json::Value, remove: bool, extra: &[std::path::PathBuf], no_defaults: bool) -> i32 {
    #[cfg(windows)]
    {
        use mare_binding::winsandbox_user::win;
        if !win::is_elevated() {
            // one UAC prompt: re-run this exact command elevated and wait for it
            let args: Vec<String> = std::env::args().skip(1).collect();
            eprintln!("mare: elevation required — approve the UAC prompt");
            return match win::relaunch_elevated(&args) {
                Ok(code) => code,
                Err(e) => {
                    eprintln!("mare sandbox: {e}");
                    1
                }
            };
        }
        let mut log = |m: &str| println!("  {m}");
        if remove {
            return match win::remove(&mut log) {
                Ok(()) => {
                    println!("enhanced sandbox removed");
                    0
                }
                Err(e) => {
                    eprintln!("mare sandbox: {e}");
                    1
                }
            };
        }
        let opts = win::SetupOpts { deny_read: deny_list(cfg, extra, no_defaults) };
        match win::setup(&opts, &mut log) {
            Ok(s) => {
                println!("enhanced sandbox installed in {}", wsu::sandbox_dir().display());
                println!("run `mare sandbox status` to self-test it (sandboxed commands also self-test on first use)");
                if s.wfp_filters == 0 {
                    println!("warning: no WFP filters — the network stays uncontrolled and the tier won't report full");
                }
                0
            }
            Err(e) => {
                eprintln!("mare sandbox setup: {e}");
                1
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (cfg, remove, extra, no_defaults);
        eprintln!("mare sandbox setup: the enhanced tier is Windows-only (this platform uses its native sandbox)");
        2
    }
}

pub fn status(require_full: bool) -> i32 {
    let dir = wsu::sandbox_dir();
    match wsu::SetupState::load(&dir) {
        Ok(Some(s)) => {
            println!("setup: {} (version {})", wsu::setup_file(&dir).display(), s.version);
            println!("accounts: {} / {} (group {})", s.offline.name, s.online.name, wsu::GROUP);
            println!("helper: {}", s.helper.display());
            println!("deny-read: {} path(s)", s.deny_read.len());
            println!("WFP filters: {}; proxy ports {}-{}", s.wfp_filters, s.proxy_range.0, s.proxy_range.1);
        }
        Ok(None) => println!("setup: not installed (`mare sandbox setup`)"),
        Err(e) => println!("setup: unreadable: {e}"),
    }
    match wsu::gate() {
        Gate::Full(_) => {
            println!("self-test: passed — enhanced tier active (enforcement: full)");
            0
        }
        Gate::NotConfigured => {
            println!("self-test: skipped — default tier (enforcement: partial)");
            if require_full { 1 } else { 0 }
        }
        Gate::Fallback(why) => {
            println!("self-test: {why}\nusing the default tier (enforcement: partial)");
            if require_full { 1 } else { 0 }
        }
    }
}
