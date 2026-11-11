//! SPEC §3.3 packages (lazy.nvim style) and extras (LazyVim), §5.4.1 /rewind and /undo,
//! §3.6 `mare.g`, §5.2 lua-console (local-only commands).
#![cfg(unix)]

use crate::common::*;
use serde_json::json;
use std::path::Path;
use std::process::Command;

mod blocking;
mod console;
mod extras;
mod install;
mod rewind;
mod startup;

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(ok.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&ok.stderr));
}

/// A package repo with one plugin `<plugin>` (sets `mare.g[plugin] = true` when applied),
/// optional manifest, tagged `tag`.
fn package_repo(plugin: &str, manifest: Option<&str>, tag: &str) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("plugins").join(plugin);
    std::fs::create_dir_all(&p).unwrap();
    std::fs::write(
        p.join("init.lua"),
        format!("return {{ name = {plugin:?}, apply = function() mare.g[{plugin:?}] = true end }}\n"),
    )
    .unwrap();
    if let Some(m) = manifest {
        std::fs::write(d.path().join("mare-pkg.toml"), m).unwrap();
    }
    git(d.path(), &["init", "-q", "-b", "main"]);
    git(d.path(), &["add", "-A"]);
    git(d.path(), &["commit", "-q", "-m", "init"]);
    git(d.path(), &["tag", tag]);
    // a newer untagged commit: `version = "^1"` must stay on the tag
    std::fs::write(d.path().join("NEWER"), "x").unwrap();
    git(d.path(), &["add", "-A"]);
    git(d.path(), &["commit", "-q", "-m", "newer"]);
    d
}

/// The `request/ready` deny reason (startup or reload incomplete), or None when requests may run.
async fn blocked_reason(h: &mare_host::Host) -> Option<String> {
    global(h, "RC", mare_kernel::root_ctx(&h.kernel).unwrap());
    let (decision, reason): (String, Option<String>) =
        eval(h, "local v = RC:policy('request/ready', {}); return v.decision, v.reason").await;
    (decision == "deny").then(|| reason.unwrap_or_default())
}
