//! RPC & resource discovery tests for `packages.status/install/update/remove`,
//! `packages.dirs`, and Lua `mare.pkg.{dirs,manifest,install,update,remove}`.

use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;

use serde_json::{Value, json};

use super::{git, package_repo};
use crate::common::*;

#[test]
fn rpc_packages_lifecycle_and_resource_discovery() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("config");
    std::fs::create_dir_all(&cfg).unwrap();

    // Create a git package repo with plugins, skills, custom extensions dir, prompts, themes, types, and mare-pkg.toml.
    let manifest = r#"
name = "demo-pkg"
version = "0.1.0"
description = "Demo git package"
extensions = ["custom-ext"]
"#;
    let repo = package_repo("demo-plugin", Some(manifest), "v0.1.0");
    for kind in ["skills", "custom-ext", "prompts", "themes", "types"] {
        std::fs::create_dir_all(repo.path().join(kind)).unwrap();
        std::fs::write(repo.path().join(kind).join("README.md"), kind).unwrap();
    }
    git(repo.path(), &["add", "-A"]);
    git(repo.path(), &["commit", "-q", "-m", "add resources"]);

    // Declare the package on `branch = "main"` so `packages.update` can fast-forward to a new commit.
    let init_lua = cfg.join("init.lua");
    std::fs::write(
        &init_lua,
        format!("mare.packages {{ {{ 'me/demo', url = {:?}, branch = 'main' }} }}\n", repo.path().to_string_lossy()),
    )
    .unwrap();

    let spawn_rpc = |extra: &[&str]| {
        mare_cmd()
            .arg("--rpc")
            .args(extra)
            .env("MARE_HOME", home.path())
            .current_dir(home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };

    let mut child = spawn_rpc(&[]);
    let mut w = child.stdin.take().unwrap();
    let mut r = BufReader::new(child.stdout.take().unwrap());
    let mut rpc = |id: i64, method: &str, params: Value| -> Value {
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(w, "{req}").unwrap();
        w.flush().unwrap();
        loop {
            let mut l = String::new();
            assert!(r.read_line(&mut l).unwrap() > 0, "rpc closed");
            let v: Value = serde_json::from_str(&l).unwrap();
            if v.get("id") == Some(&json!(id)) {
                return v;
            }
        }
    };

    let init = rpc(1, "initialize", json!({ "protocolVersion": "2.0" }));
    assert!(init.get("result").is_some(), "{init}");

    // 1. `packages.status` lists installed package, commit, and parsed `mare-pkg.toml` manifest + roots.
    let status = rpc(2, "packages.status", json!({}));
    let pkgs = status["result"]["packages"].as_array().unwrap();
    assert_eq!(pkgs.len(), 1, "{status}");
    assert_eq!(pkgs[0]["name"], "me/demo");
    assert_eq!(pkgs[0]["installed"], true);
    assert_eq!(pkgs[0]["manifest"]["description"], "Demo git package");
    assert_eq!(pkgs[0]["manifest"]["version"], "0.1.0");
    assert_eq!(pkgs[0]["manifest"]["extensions"], json!(["custom-ext"]));
    let checkout_dir = pkgs[0]["dir"].as_str().unwrap().to_string();
    let first_commit = pkgs[0]["commit"].as_str().unwrap().to_string();

    let roots = status["result"]["dirs"].as_array().unwrap();
    assert_eq!(roots.len(), 1, "{status}");
    assert_eq!(roots[0]["name"], "me/demo");

    // 2. `packages.dirs` queries each resource kind (including custom `extensions` dir), and rejects unknown kind with -32602.
    for (kind, suffix) in [
        ("skills", "/skills"),
        ("extensions", "/custom-ext"),
        ("prompts", "/prompts"),
        ("themes", "/themes"),
        ("types", "/types"),
    ] {
        let res = rpc(10, "packages.dirs", json!({ "kind": kind }));
        let dirs = res["result"]["dirs"].as_array().unwrap();
        assert_eq!(dirs.len(), 1, "{kind}: {res}");
        assert!(dirs[0]["dir"].as_str().unwrap().ends_with(suffix), "{res}");
    }
    let bad = rpc(11, "packages.dirs", json!({ "kind": "bogus" }));
    assert_eq!(bad["error"]["code"], -32602, "{bad}");

    // 3. Push a new commit upstream, then call `packages.update` and verify HEAD advances.
    std::fs::write(repo.path().join("UPDATED"), "v2").unwrap();
    git(repo.path(), &["add", "UPDATED"]);
    git(repo.path(), &["commit", "-q", "-m", "update v2"]);
    let upd = rpc(12, "packages.update", json!({ "name": "me/demo" }));
    assert_eq!(upd["result"]["ok"], true, "{upd}");
    let status_after = rpc(13, "packages.status", json!({}));
    let second_commit = status_after["result"]["packages"][0]["commit"].as_str().unwrap().to_string();
    assert_ne!(first_commit, second_commit);

    // 4. Active enabled package cannot be removed by `packages.remove`.
    let rem_active = rpc(14, "packages.remove", json!({ "name": "me/demo" }));
    assert_eq!(rem_active["result"]["ok"], false, "{rem_active}");

    // 5. Disable package and reload, then `packages.remove` cleans the checkout cleanly.
    std::fs::write(
        &init_lua,
        format!(
            "mare.packages {{ {{ 'me/demo', url = {:?}, branch = 'main', enabled = false }} }}\n",
            repo.path().to_string_lossy()
        ),
    )
    .unwrap();
    // Restart RPC cleanly after disabling so host config reflects `enabled = false`, then remove & reinstall.
    let _ = rpc(15, "shutdown", json!({}));
    drop(w);
    drop(r);
    assert!(child.wait().unwrap().success());

    let mut child2 = spawn_rpc(&[]);
    let mut w2 = child2.stdin.take().unwrap();
    let mut r2 = BufReader::new(child2.stdout.take().unwrap());
    let mut rpc2 = |id: i64, method: &str, params: Value| -> Value {
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(w2, "{req}").unwrap();
        w2.flush().unwrap();
        loop {
            let mut l = String::new();
            assert!(r2.read_line(&mut l).unwrap() > 0, "rpc closed");
            let v: Value = serde_json::from_str(&l).unwrap();
            if v.get("id") == Some(&json!(id)) {
                return v;
            }
        }
    };
    let _ = rpc2(1, "initialize", json!({ "protocolVersion": "2.0" }));
    let rem = rpc2(2, "packages.remove", json!({ "name": "me/demo" }));
    assert_eq!(rem["result"]["ok"], true, "{rem}");
    let after_rem = rpc2(3, "packages.status", json!({}));
    assert_eq!(after_rem["result"]["packages"][0]["installed"], false, "{after_rem}");
    assert_eq!(after_rem["result"]["packages"][0]["disabled"], true, "{after_rem}");
    assert!(!std::path::Path::new(&checkout_dir).exists(), "checkout should be removed from disk");

    // 6. Re-enable in init.lua, restart with `--no-plugins` to confirm `packages.dirs` is empty under `--no-plugins`.
    std::fs::write(
        &init_lua,
        format!("mare.packages {{ {{ 'me/demo', url = {:?}, branch = 'main' }} }}\n", repo.path().to_string_lossy()),
    )
    .unwrap();
    let _ = rpc2(4, "shutdown", json!({}));
    drop(w2);
    drop(r2);
    assert!(child2.wait().unwrap().success());

    let mut child_np = spawn_rpc(&["--no-plugins"]);
    let mut w3 = child_np.stdin.take().unwrap();
    let mut r3 = BufReader::new(child_np.stdout.take().unwrap());
    let _ = writeln!(
        w3,
        "{}",
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2.0" } })
    );
    let _ = writeln!(w3, "{}", json!({ "jsonrpc": "2.0", "id": 2, "method": "packages.dirs", "params": {} }));
    let _ = writeln!(w3, "{}", json!({ "jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": {} }));
    w3.flush().unwrap();
    let dirs_np = loop {
        let mut l = String::new();
        assert!(r3.read_line(&mut l).unwrap() > 0, "rpc closed");
        let v: Value = serde_json::from_str(&l).unwrap();
        if v.get("id") == Some(&json!(2)) {
            break v;
        }
    };
    assert_eq!(dirs_np["result"]["dirs"], json!([]), "{dirs_np}");
    drop(w3);
    drop(r3);
    assert!(child_np.wait().unwrap().success());

    // 7. Start enabled RPC, delete the checkout on disk, and verify `packages.install` restores it and reloads.
    let mut child3 = spawn_rpc(&[]);
    let mut w4 = child3.stdin.take().unwrap();
    let mut r4 = BufReader::new(child3.stdout.take().unwrap());
    let mut rpc4 = |id: i64, method: &str, params: Value| -> Value {
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(w4, "{req}").unwrap();
        w4.flush().unwrap();
        loop {
            let mut l = String::new();
            assert!(r4.read_line(&mut l).unwrap() > 0, "rpc closed");
            let v: Value = serde_json::from_str(&l).unwrap();
            if v.get("id") == Some(&json!(id)) {
                return v;
            }
        }
    };
    let init3 = rpc4(1, "initialize", json!({ "protocolVersion": "2.0" }));
    assert!(init3.get("result").is_some(), "{init3}");

    std::fs::remove_dir_all(&checkout_dir).unwrap();
    assert!(!std::path::Path::new(&checkout_dir).exists());

    let missing_status = rpc4(2, "packages.status", json!({}));
    assert_eq!(missing_status["result"]["packages"][0]["installed"], false, "{missing_status}");
    let missing_dirs = rpc4(3, "packages.dirs", json!({ "kind": "extensions" }));
    assert_eq!(missing_dirs["result"]["dirs"], json!([]), "{missing_dirs}");

    let inst = rpc4(4, "packages.install", json!({ "name": "me/demo", "reload": true }));
    assert_eq!(inst["result"]["ok"], true, "{inst}");
    assert!(inst["result"]["reload"].is_object(), "{inst}");
    assert!(
        std::path::Path::new(&checkout_dir).join("plugins/demo-plugin/init.lua").is_file(),
        "packages.install should restore checkout on disk"
    );

    let restored_status = rpc4(5, "packages.status", json!({}));
    assert_eq!(restored_status["result"]["packages"][0]["installed"], true, "{restored_status}");
    assert_eq!(restored_status["result"]["packages"][0]["disabled"], false, "{restored_status}");
    assert_eq!(restored_status["result"]["packages"][0]["manifest"]["version"], "0.1.0", "{restored_status}");

    let restored_dirs = rpc4(6, "packages.dirs", json!({ "kind": "extensions" }));
    let dirs_arr = restored_dirs["result"]["dirs"].as_array().unwrap();
    assert_eq!(dirs_arr.len(), 1, "{restored_dirs}");
    assert!(dirs_arr[0]["dir"].as_str().unwrap().ends_with("/custom-ext"), "{restored_dirs}");

    let _ = rpc4(7, "shutdown", json!({}));
    drop(w4);
    drop(r4);
    assert!(child3.wait().unwrap().success());
}

#[tokio::test]
async fn lua_pkg_dirs_manifest_and_install_update_remove() {
    local(async {
        let env = TestEnv::new().await;
        let repo = package_repo(
            "lua-pkg-probe",
            Some("name = 'lua-pkg-probe'\nversion = '1.2.3'\ndescription = 'From toml'\n"),
            "v1.0.0",
        );
        std::fs::create_dir_all(repo.path().join("skills")).unwrap();
        std::fs::write(repo.path().join("skills").join("README.md"), "skills").unwrap();
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-q", "-m", "skills"]);

        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(
            env.config_dir().join("init.lua"),
            format!(
                "mare.packages {{ {{ 'me/probe', url = {:?}, branch = 'main' }} }}\n",
                repo.path().to_string_lossy()
            ),
        )
        .unwrap();
        let mut b = env.host().user_config(false).no_session();
        b.opts.config = json!({ "model": "faux/echo" });
        let h = mare_host::Host::new(b.opts).await.unwrap();

        let (root_count, skill_count, desc, version): (usize, usize, String, String) = eval(
            &h,
            r#"
            local roots = mare.pkg.dirs()
            local skills = mare.pkg.dirs("skills")
            local m = mare.pkg.manifest("me/probe")
            return #roots, #skills, m.description, m.version
            "#,
        )
        .await;
        assert_eq!(root_count, 1);
        assert_eq!(skill_count, 1);
        assert_eq!(desc, "From toml");
        assert_eq!(version, "1.2.3");

        let ok_upd: bool = eval(&h, "return mare.pkg.update('me/probe').ok").await;
        assert!(ok_upd);
        let ok_rem: bool = eval(&h, "return mare.pkg.remove('me/probe').ok").await;
        assert!(!ok_rem, "enabled package should refuse clean");
        h.shutdown().await;
    })
    .await;
}

#[test]
fn rpc_packages_update_cancels_lock_wait_on_cancel_and_disconnect() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("config");
    std::fs::create_dir_all(&cfg).unwrap();

    let repo = package_repo("cancel-demo", Some("name = 'cancel-demo'\nversion = '0.1.0'\n"), "v0.1.0");
    std::fs::write(
        cfg.join("init.lua"),
        format!(
            "mare.packages {{ {{ 'me/cancel-demo', url = {:?}, branch = 'main' }} }}\n",
            repo.path().to_string_lossy()
        ),
    )
    .unwrap();

    let spawn_rpc = || {
        mare_cmd()
            .arg("--rpc")
            .env("MARE_HOME", home.path())
            .current_dir(home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };

    let mut child = spawn_rpc();
    let mut w = child.stdin.take().unwrap();
    let mut r = BufReader::new(child.stdout.take().unwrap());
    let mut send = |v: Value| {
        writeln!(w, "{v}").unwrap();
        w.flush().unwrap();
    };
    let mut read_id = |id: i64| -> Value {
        loop {
            let mut l = String::new();
            assert!(r.read_line(&mut l).unwrap() > 0, "rpc closed");
            let v: Value = serde_json::from_str(&l).unwrap();
            if v.get("id") == Some(&json!(id)) {
                return v;
            }
        }
    };

    send(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2.0" } }));
    let init = read_id(1);
    assert!(init.get("result").is_some(), "{init}");

    // Hold the cross-process lockfile guard while issuing `packages.update`, then cancel it.
    let lock_path = cfg.join("mare-lock.json.lock");
    let lock_file =
        std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&lock_path).unwrap();
    lock_file.try_lock().unwrap();

    send(json!({ "jsonrpc": "2.0", "id": 2, "method": "packages.update", "params": { "name": "me/cancel-demo" } }));
    send(json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": 2 } }));
    let cancelled = read_id(2);
    assert_eq!(cancelled["result"]["ok"], false, "{cancelled}");
    let err = cancelled["result"]["error"].as_str().unwrap_or("");
    assert!(err.contains("cancelled"), "expected cancelled error while lock held, got: {cancelled}");

    // Release the lock and verify a subsequent `packages.update` succeeds.
    lock_file.unlock().unwrap();
    drop(lock_file);

    send(json!({ "jsonrpc": "2.0", "id": 3, "method": "packages.update", "params": { "name": "me/cancel-demo" } }));
    let ok = read_id(3);
    assert_eq!(ok["result"]["ok"], true, "{ok}");

    // Re-acquire the lock, issue `packages.update`, and close stdin (disconnect).
    // The server must cancel the blocked package operation and exit instead of deadlocking.
    let lock_file2 =
        std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&lock_path).unwrap();
    lock_file2.try_lock().unwrap();

    send(json!({ "jsonrpc": "2.0", "id": 4, "method": "packages.update", "params": { "name": "me/cancel-demo" } }));
    drop(w);
    drop(r);
    let status = child.wait().unwrap();
    assert!(status.success(), "rpc server should exit cleanly on disconnect while pkg lock is held: {status}");
    lock_file2.unlock().unwrap();
}

/// SPEC §3.3 (:514) & §5.1: `packages.status`, `packages.update`, `packages.install`, and
/// `packages.remove` report clear errors under a corrupt lockfile without touching disk, and
/// `--no-plugins` returns empty `packages`/`dirs`/`flags`.
/// Ref: Kimi Code `packages/node-sdk/test/config.test.ts:34-59`.
#[test]
fn rpc_packages_corrupt_lock_and_no_plugins_boundaries() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("config");
    std::fs::create_dir_all(&cfg).unwrap();

    let repo = package_repo("rpc-edge", Some("name = 'rpc-edge'\nversion = '0.1.0'\n"), "v0.1.0");
    std::fs::create_dir_all(repo.path().join("skills")).unwrap();
    std::fs::write(repo.path().join("skills/README.md"), "ok").unwrap();
    git(repo.path(), &["add", "-A"]);
    git(repo.path(), &["commit", "-q", "-m", "skills"]);

    std::fs::write(
        cfg.join("init.lua"),
        format!(
            "mare.flags.register('pkg-probe', {{ type = 'string', default = 'x' }})\nmare.packages {{ {{ 'me/rpc-edge', url = {:?}, branch = 'main' }} }}\n",
            repo.path().to_string_lossy()
        ),
    )
    .unwrap();

    let spawn_rpc = |extra: &[&str]| {
        mare_cmd()
            .arg("--rpc")
            .args(extra)
            .env("MARE_HOME", home.path())
            .current_dir(home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };

    // 1. Bootstrap installation cleanly so checkout and lock exist, then shut down.
    let sync = mare_cmd()
        .args(["pkg", "sync"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(sync.status.success(), "{}", String::from_utf8_lossy(&sync.stderr));
    let lock_path = cfg.join("mare-lock.json");
    let valid_lock = std::fs::read(&lock_path).unwrap();
    let checkout_dir = super::checkout_dir_for(home.path(), &repo.path().to_string_lossy());
    assert!(checkout_dir.join("plugins/rpc-edge/init.lua").is_file());

    // Advance upstream so `packages.update` would otherwise change HEAD if it ignored the lock.
    std::fs::write(repo.path().join("NEXT"), "v2").unwrap();
    git(repo.path(), &["add", "NEXT"]);
    git(repo.path(), &["commit", "-q", "-m", "v2"]);

    // 2. Corrupt lockfile on disk before starting RPC.
    let corrupt_bytes = b"{broken-lock";
    std::fs::write(&lock_path, corrupt_bytes).unwrap();

    let mut child = spawn_rpc(&[]);
    let mut w = child.stdin.take().unwrap();
    let mut r = BufReader::new(child.stdout.take().unwrap());
    let mut rpc = |id: i64, method: &str, params: Value| -> Value {
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(w, "{req}").unwrap();
        w.flush().unwrap();
        loop {
            let mut l = String::new();
            assert!(r.read_line(&mut l).unwrap() > 0, "rpc closed");
            let v: Value = serde_json::from_str(&l).unwrap();
            if v.get("id") == Some(&json!(id)) {
                return v;
            }
        }
    };

    assert!(rpc(1, "initialize", json!({ "protocolVersion": "2.0" })).get("result").is_some());

    let st = rpc(2, "packages.status", json!({}));
    assert!(st.get("error").is_some(), "packages.status must error on corrupt lock: {st}");
    assert_eq!(st["error"]["code"], -32603, "{st}");

    for (id, method) in [(3, "packages.update"), (4, "packages.install"), (5, "packages.remove")] {
        let res = rpc(id, method, json!({ "name": "me/rpc-edge" }));
        assert_eq!(res["result"]["ok"], false, "{method} must fail on corrupt lock: {res}");
        assert!(res["result"]["error"].as_str().unwrap_or("").contains("corrupt"), "{method}: {res}");
    }
    assert_eq!(std::fs::read(&lock_path).unwrap(), corrupt_bytes, "corrupt lockfile untouched");
    assert!(!checkout_dir.join("NEXT").exists(), "checkout untouched on corrupt lock");

    let _ = rpc(6, "shutdown", json!({}));
    drop(w);
    drop(r);
    assert!(child.wait().unwrap().success());

    // 3. Restore valid lock, start `--rpc --no-plugins`: packages.status, packages.dirs, flags.* stay empty.
    std::fs::write(&lock_path, valid_lock).unwrap();
    let mut child_np = spawn_rpc(&["--no-plugins"]);
    let mut w2 = child_np.stdin.take().unwrap();
    let mut r2 = BufReader::new(child_np.stdout.take().unwrap());
    let mut rpc2 = |id: i64, method: &str, params: Value| -> Value {
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(w2, "{req}").unwrap();
        w2.flush().unwrap();
        loop {
            let mut l = String::new();
            assert!(r2.read_line(&mut l).unwrap() > 0, "rpc closed");
            let v: Value = serde_json::from_str(&l).unwrap();
            if v.get("id") == Some(&json!(id)) {
                return v;
            }
        }
    };

    assert!(rpc2(1, "initialize", json!({ "protocolVersion": "2.0" })).get("result").is_some());
    let st_np = rpc2(2, "packages.status", json!({}));
    assert_eq!(st_np["result"]["packages"], json!([]), "{st_np}");
    assert_eq!(st_np["result"]["dirs"], json!([]), "{st_np}");
    let dirs_np = rpc2(3, "packages.dirs", json!({ "kind": "skills" }));
    assert_eq!(dirs_np["result"]["dirs"], json!([]), "{dirs_np}");
    let fl_np = rpc2(4, "flags.list", json!({}));
    assert_eq!(fl_np["result"]["flags"], json!([]), "{fl_np}");
    let fg_np = rpc2(5, "flags.get", json!({ "name": "pkg-probe" }));
    assert_eq!(fg_np["result"]["registered"], false, "{fg_np}");
    let _ = rpc2(6, "shutdown", json!({}));
    drop(w2);
    drop(r2);
    assert!(child_np.wait().unwrap().success());
}
