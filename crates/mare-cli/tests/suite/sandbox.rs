//! OS sandbox primitive (SPEC §5.9): path checks, levels and escalation, refusal without a
//! backend, structured denials, terminals under a policy and (seatbelt) the network proxy.
#![cfg(unix)]

use std::sync::Arc;

use crate::common::*;
use mare_host::Host;

#[cfg(target_os = "linux")]
#[path = "sandbox_churn.rs"]
mod churn;

async fn mechanism(h: &Host) -> String {
    eval(h, "return mare.proc.sandbox.capabilities().mechanism").await
}

async fn host(env: &TestEnv) -> Arc<Host> {
    env.host().no_session().build().await
}

/// Explicit platform acceptance: requires `cc` and `git` on PATH and the expected backend.
#[tokio::test]
#[ignore = "platform matrix: requires cc, git and MARE_MATRIX_EXPECT"]
async fn unix_toolchain_matrix() {
    local(async {
        let expected = std::env::var("MARE_MATRIX_EXPECT").expect("set MARE_MATRIX_EXPECT to the expected backend");
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let mech = mechanism(&h).await;
        assert_eq!(mech, expected, "matrix cell did not select its required backend");
        let (code, output, failed): (i64, String, Option<String>) = eval(
            &h,
            r#"local r = mare.proc.run({ cmd = "sh", args = { "-c", [[
                set -eu
                export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
                printf 'int main(void) { return 0; }\n' > hello.c
                cc hello.c -o hello
                ./hello
                git init -q .
                git status --porcelain
                echo matrix-ok
            ]] }, sandbox = { level = "workspace-write", network = true }, timeout_ms = 120000 })
            return r.code, r.stdout .. r.stderr, r.sandbox_failed"#,
        )
        .await;
        assert_eq!(failed, None, "sandbox failed: {output}");
        assert_eq!(code, 0, "toolchain failed: {output}");
        assert!(output.contains("matrix-ok"), "{output}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn path_checks_share_the_spawn_policy_rules() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let (w_in, w_out, why, net_ok, net_bad): (bool, bool, String, bool, bool) = eval(
            &h,
            r#"local S = mare.proc.sandbox
               local pol = { level = "workspace-write", network = { allow = { "*.crates.io" } } }
               local a = S.check("write", "sub/new.txt", pol)
               local b, why = S.check("write", "/etc/mare-x", pol)
               return a, b, why, S.check("network", "static.crates.io", pol), S.check("network", "evil.com", pol)"#,
        )
        .await;
        assert!(w_in && !w_out && why.contains("outside the writable roots"), "{why}");
        assert!(net_ok && !net_bad);
        let bare: String = eval(
            &h,
            r#"local ok, e = pcall(mare.proc.sandbox.policy, { network = { allow = { "*" } } }) return tostring(e)"#,
        )
        .await;
        assert!(bare.contains("bare `*`"), "{bare}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn escalation_is_upward_only_and_extra_roots_are_validated() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let (same, up, down, level, marker, bad_root): (bool, bool, String, String, String, String) = eval(
            &h,
            r#"local S = mare.proc.sandbox
               local same = S.escalate("workspace-write", "workspace-write", "rebuild")
               local up = S.escalate("workspace-write", "danger-full-access", "push the release tag")
               local _, down = S.escalate("workspace-write", "read-only", "x")
               local cur = S.set_current({ level = "workspace-write", network = false })
               local again = S.set_current(S.current())          -- round trip
               assert(again.level == cur.level and #again.roots == #cur.roots)
               local level = S.current().level
               S.set_current(nil)
               local ok, e = pcall(S.set_current, { writable = { "/definitely/missing/dir" } })
               return not same.needs_approval, up.needs_approval, down, level, cur.marker, tostring(e)"#,
        )
        .await;
        assert!(same && up && down.contains("not strictly wider"), "{down}");
        assert_eq!(level, "workspace-write");
        assert_eq!(marker, "[sandbox: file access denied under workspace-write mode]");
        assert!(bad_root.contains("SANDBOX_INVALID_ROOT"), "{bad_root}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn without_a_backend_confined_commands_are_refused() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_BACKEND", "none");
        let h = host(&env).await;
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let (refused, ran): (String, bool) = eval(
            &h,
            r#"local ok, e = pcall(mare.proc.run, { cmd = "touch", args = { CWD .. "/unconfined" }, sandbox = "workspace-write" })
               return tostring(e), mare.fs.exists(CWD .. "/unconfined")"#,
        )
        .await;
        assert!(refused.contains("SANDBOX_UNAVAILABLE") && !ran, "{refused}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn writes_outside_the_workspace_are_structured_denials() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        if mechanism(&h).await == "none" {
            return h.shutdown().await;
        }
        let (code, denied, marker, enforcement, plain): (i64, String, String, String, bool) = eval(
            &h,
            r#"local a = mare.proc.run({ cmd = "sh", args = { "-c", "echo hi > in-any.txt" }, sandbox = "workspace-write" })
               local b = mare.proc.run({ cmd = "sh", args = { "-c", "echo x > /usr/mare-sbx-x" }, sandbox = "workspace-write" })
               local c = mare.proc.run({ cmd = "sh", args = { "-c", "ls /nope" }, sandbox = "workspace-write" })
               return a.code, tostring(b.sandbox_denied), tostring(b.sandbox_marker), a.sandbox.enforcement, c.sandbox_denied == nil"#,
        )
        .await;
        assert_eq!(code, 0);
        assert!(!std::path::Path::new("/usr/mare-sbx-x").exists());
        // the marker names the refused path (what the user and the model see)
        assert_eq!(
            (denied.as_str(), marker.as_str()),
            ("write", "[sandbox: file access denied under workspace-write mode: write /usr/mare-sbx-x]")
        );
        assert!(enforcement == "full" || enforcement == "partial");
        assert!(plain, "an ordinary failure is not a sandbox denial");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
#[cfg(unix)]
async fn unix_socket_checks_the_process_cwd_it_connects_to() {
    local(async {
        let env = TestEnv::new().await;
        let process_cwd = std::env::current_dir().unwrap();
        let dir = tempfile::Builder::new().prefix("mare-s8-sock-").tempdir_in(&process_cwd).unwrap();
        let socket = dir.path().join("listener.sock");
        let rel = socket.strip_prefix(&process_cwd).unwrap().to_string_lossy().to_string();
        // Bind the same process-cwd-relative path passed to the tool; an absolute
        // checkout path can exceed the Unix socket address length limit.
        let _listener = std::os::unix::net::UnixListener::bind(&rel).unwrap();
        let h = host(&env).await;
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        global(&h, "REL", rel);
        let (connect_denied, request_denied): (bool, bool) = eval(
            &h,
            r#"
            return mare.exec.run({ cwd = CWD, sandbox = {
                level = "read-only", network = false, unix_sockets = { CWD .. "/" .. REL }
            } }, function()
                local a, ae = mare.net.unix.connect(REL, {timeout_ms = 30})
                local b, be = mare.net.unix.request(REL, "test", {timeout_ms = 30})
                return a == nil and tostring(ae):find("sandbox", 1, true) ~= nil,
                       b == nil and tostring(be):find("sandbox", 1, true) ~= nil
            end)
        "#,
        )
        .await;
        assert!(connect_denied && request_denied);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
#[cfg(unix)]
async fn deny_read_store_uses_the_process_cwd_it_opens() {
    local(async {
        let env = TestEnv::new().await;
        let process_cwd = std::env::current_dir().unwrap();
        let dir = tempfile::Builder::new().prefix("mare-s8-store-").tempdir_in(&process_cwd).unwrap();
        let secret = dir.path().join("secret.jsonl");
        let allowed = dir.path().join("allowed.jsonl");
        let line = "{\"type\":\"message\",\"message\":{\"content\":\"needle\"}}\n";
        std::fs::write(&secret, line).unwrap();
        std::fs::write(&allowed, line).unwrap();
        let rel = secret.strip_prefix(&process_cwd).unwrap().to_string_lossy().to_string();
        let rel_allowed = allowed.strip_prefix(&process_cwd).unwrap().to_string_lossy().to_string();
        let h = host(&env).await;
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        global(&h, "SECRET", secret.to_string_lossy().to_string());
        global(&h, "REL", rel);
        global(&h, "ALLOWED", rel_allowed);
        let (failures, sibling, trusted): (String, bool, bool) = eval(
            &h,
            r#"
            local bad, sibling = mare.exec.run({ cwd = CWD, sandbox = {
                level = "read-only", network = true, deny_read = { SECRET }, accept_partial = { "fs_deny_read" }
            } }, function()
                local bad = {}
                local probes = {
                    read = function() return mare.store.read(REL) end,
                    compaction = function() return mare.store.read_from_compaction(REL) end,
                    tail = function() return mare.store.read_tail(REL, 1) end,
                    contains = function() return mare.store.file_contains(REL, "needle") end,
                    search = function() return mare.store.search(REL, "needle") end,
                }
                for name, f in pairs(probes) do
                    local ok, e = pcall(f)
                    if ok or not tostring(e):find("sandbox", 1, true) then bad[#bad + 1] = name end
                end
                local unavailable = table.concat(mare.exec.current().sandbox.unavailable, ",")
                return table.concat(bad, ","), mare.store.file_contains(ALLOWED, "needle") and unavailable:find("fs_deny_read", 1, true) ~= nil
            end)
            return bad, sibling, mare.store.file_contains(REL, "needle")
        "#,
        )
        .await;
        assert_eq!(failures, "");
        assert!(sibling && trusted);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
#[cfg(unix)]
async fn strict_deny_rejects_tool_before_hardlink_read() {
    local(async {
        let env = TestEnv::new().await;
        let secret = env.cwd.join("secret");
        let alias = env.cwd.join("alias");
        std::fs::write(&secret, "sensitive").unwrap();
        std::fs::hard_link(&secret, &alias).unwrap();
        let h = host(&env).await;
        global(&h, "SECRET", secret.to_string_lossy().to_string());
        global(&h, "ALIAS", alias.to_string_lossy().to_string());
        let (ok, error, ran): (bool, String, bool) = eval(&h, r#"
            RAN = false
            local ok, e = pcall(mare.exec.run, { sandbox = { level = "read-only", network = true, deny_read = { SECRET } } }, function()
                RAN = true
                return mare.fs.read(ALIAS)
            end)
            return ok, tostring(e), RAN
        "#).await;
        assert!(!ok && !ran && error.contains("fs_deny_read"), "{error}");
        h.shutdown().await;
    }).await
}

#[tokio::test]
#[cfg(unix)]
async fn deny_read_guards_state_workspace_locks_and_spills() {
    local(async {
        let env = TestEnv::new().await;
        let private = env.cwd.join("private");
        std::fs::create_dir(&private).unwrap();
        let secret = private.join("secret");
        std::fs::write(&secret, "keep me").unwrap();
        let h = host(&env).await;
        let state_path: String = eval(&h, "return mare.state.path").await;
        let spill_dir = std::path::Path::new(&state_path).parent().unwrap().join("spill");
        std::fs::create_dir_all(&spill_dir).unwrap();
        let spill_alias = spill_dir.join(format!(
            "bash-s8-{}-{}.log",
            std::process::id(),
            env.cwd.file_name().unwrap().to_string_lossy()
        ));
        std::os::unix::fs::symlink(&secret, &spill_alias).unwrap();
        global(&h, "PRIVATE", private.to_string_lossy().to_string());
        global(&h, "SECRET", secret.to_string_lossy().to_string());
        global(&h, "SPILL_ALIAS", spill_alias.to_string_lossy().to_string());
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let (bad, strict_run, strict_job, trusted): (String, bool, bool, String) = eval(
            &h,
            r#"
            mare.state.set("s8_probe", "retained")
            local state = mare.state.path
            local strict = { level = "read-only", network = true, deny_read = { SECRET } }
            local strict_run = pcall(mare.proc.run, { cmd = "true", sandbox = strict, spill = SECRET })
            local strict_job = pcall(mare.proc.start, { cmd = "true", sandbox = strict, spill = SECRET })
            local bad = mare.exec.run({ cwd = CWD, sandbox = {
                level = "workspace-write", network = true, deny_read = { PRIVATE, state },
                accept_partial = { "fs_deny_read", "fs_protect" }
            } }, function()
                local failures = {}
                local probes = {
                    state_read = function() return mare.state.read() end,
                    state_set = function() return mare.state.set("s8_probe", "changed") end,
                    state_update = function() return mare.state.update(function(s) s.s8_probe = "changed" end) end,
                    lock = function() return mare.lock.file(SECRET) end,
                    workspace_add = function() return mare.workspace.add(PRIVATE) end,
                    workspace_contains = function() return mare.workspace.contains(PRIVATE) end,
                    peers = function() return mare.peers.list() end,
                    crash = function() return mare.crash.begin("probe") end,
                    mcp_credentials = function() return mare.mcp.has_credentials("x", "https://example.com") end,
                    mcp_spill = function() return mare.mcp.spill("data") end,
                    mcp_log = function() return mare.mcp.log("x", "info", "data") end,
                    mcp_connect = function() return mare.mcp.connect({ name = "x", command = "true" }) end,
                    proc_spill = function() return mare.proc.run({cmd = "true", spill = SECRET}) end,
                    job_spill = function() return mare.proc.start({cmd = "true", spill = SECRET}) end,
                    spill_write = function() return mare.proc.spill_write(SPILL_ALIAS, "changed") end,
                    spill_remove = function() return mare.proc.spill_remove(SPILL_ALIAS) end,
                    spill_alias = function() return mare.proc.run({cmd = "true", spill = SPILL_ALIAS}) end,
                    unix_listen = function()
                        local server = mare.net.unix.listen(SECRET, function() end)
                        if not server then error("refused") end
                    end,
                }
                for name, f in pairs(probes) do if pcall(f) then failures[#failures + 1] = name end end
                local g = mare.lock.file(CWD .. "/allowed.lock"); g:release()
                return table.concat(failures, ",")
            end)
            return bad, strict_run, strict_job, mare.state.read().s8_probe
        "#,
        )
        .await;
        assert_eq!(bad, "");
        assert!(!strict_run && !strict_job);
        assert_eq!(trusted, "retained");
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "keep me");
        assert!(spill_alias.symlink_metadata().unwrap().file_type().is_symlink());
        std::fs::remove_file(spill_alias).unwrap();
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
#[cfg(target_os = "linux")]
async fn explicit_deny_read_is_refused_or_partial_for_process_and_pty() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("secret"), "secret-data").unwrap();
        std::fs::write(env.cwd.join("sibling"), "visible").unwrap();
        let h = host(&env).await;
        if mechanism(&h).await != "bwrap" {
            return h.shutdown().await;
        }
        let (proc_refused, pty_refused, code, enforcement, output, terminal): (String, String, i64, String, String, String) = eval(
            &h,
            r#"local strict = { level = "read-only", network = true, deny_read = { "secret" } }
               local _, pe = pcall(mare.proc.run, { cmd = "true", sandbox = strict })
               local _, te = pcall(mare.pty.spawn, { cmd = "true", sandbox = strict })
               local partial = { level = "read-only", network = true, deny_read = { "secret" }, accept_partial = { "fs_deny_read" } }
               local script = "test ! -s secret && test \"$(cat sibling)\" = visible && echo MASKED"
               local r = mare.proc.run({ cmd = "sh", args = { "-c", script }, sandbox = partial })
               local p = mare.pty.spawn({ cmd = "sh", args = { "-c", script }, sandbox = partial })
               local seen = ""
               while true do local chunk = p:read(); if not chunk then break end; seen = seen .. chunk end
               return tostring(pe), tostring(te), r.code, r.sandbox.enforcement, r.stdout, seen"#,
        ).await;
        assert!(proc_refused.contains("fs_deny_read") && pty_refused.contains("fs_deny_read"));
        assert_eq!(code, 0, "{output}");
        assert_eq!(enforcement, "partial");
        assert!(output.contains("MASKED") && terminal.contains("MASKED"), "{output:?} {terminal:?}");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn a_terminal_under_a_policy_is_confined() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let mech = mechanism(&h).await;
        if mech == "none" {
            return h.shutdown().await;
        }
        let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let out = dunce::canonicalize(outside.path()).unwrap().join("pty-escape.txt");
        global(&h, "OUTSIDE", out.to_string_lossy().to_string());
        // a Unix socket from inside the terminal (when python3 is there to try): the policy's
        // network is restricted, so on Linux the seccomp filter refuses it in the PTY child too
        global(
            &h,
            "SOCK",
            "command -v python3 >/dev/null && { python3 -c 'import socket; socket.socket(socket.AF_UNIX)' 2>/dev/null && echo SOCK-OPEN || echo SOCK-REFUSED; }",
        );
        let (ok, msg): (bool, String) = eval(
            &h,
            r#"local ok, p = pcall(mare.pty.spawn, { cmd = "sh", args = { "-c", "echo ok > in-pty.txt; echo x > " .. OUTSIDE .. "; " .. SOCK .. "; echo done" },
                   sandbox = "workspace-write" })
               if not ok then return false, tostring(p) end
               local seen = ""
               while true do
                   local chunk = p:read()
                   if not chunk then break end
                   seen = seen .. chunk
               end
               return true, seen"#,
        )
        .await;
        // every backend confines it: Seatbelt / bubblewrap wrap it inside the PTY, Landlock and
        // bubblewrap's Unix-socket filter go on in the terminal's pre-exec step
        assert!(ok && msg.contains("done"), "{mech}: {msg}");
        assert!(env.cwd.join("in-pty.txt").exists(), "pty child couldn't write inside the workspace: {msg}");
        assert!(!out.exists(), "pty child escaped the sandbox: {msg}");
        if cfg!(target_os = "linux") {
            assert!(!msg.contains("SOCK-OPEN"), "{mech}: the pty child opened a Unix socket: {msg}");
        }
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn seatbelt_reports_start_failures_and_denied_paths() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        if mechanism(&h).await != "seatbelt" {
            return h.shutdown().await;
        }
        let (failed, no_denial): (String, bool) = eval(
            &h,
            r#"local r = mare.proc.run({ cmd = "true", sandbox = { profile = "(version 1)(this-is-not-sbpl)" } })
               return tostring(r.sandbox_marker), r.sandbox_denied == nil"#,
        )
        .await;
        assert!(failed.starts_with("[sandbox: failed to start (seatbelt)"), "{failed}");
        assert!(no_denial, "a failed start is not a denial");
        let outside = std::path::PathBuf::from(std::env::var("HOME").unwrap()).join(format!(".mare-sbx-{}", std::process::id()));
        global(&h, "OUTSIDE", outside.to_string_lossy().to_string());
        let (denied, path, enforced): (String, String, String) = eval(
            &h,
            r#"local b = mare.proc.run({ cmd = "touch", args = { OUTSIDE }, sandbox = { level = "workspace-write" } })
               return tostring(b.sandbox_denied), tostring(b.denial and b.denial.path), table.concat(b.sandbox.enforced, ",")"#,
        )
        .await;
        let leaked = outside.exists();
        let _ = std::fs::remove_file(&outside);
        assert!(!leaked, "write escaped the sandbox");
        assert_eq!((denied.as_str(), path.as_str()), ("write", outside.to_str().unwrap()));
        assert!(enforced.contains("write"), "{enforced}");
        let (code, report): (i64, bool) =
            eval(&h, r#"local r = mare.proc.run({ cmd = "true", sandbox = { level = "full-access" } }) return r.code, r.sandbox == nil"#).await;
        assert!(code == 0 && report, "an explicit opt-out runs unsandboxed and reports nothing");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn seatbelt_network_goes_through_the_domain_filtering_proxy() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        if mechanism(&h).await != "seatbelt" {
            return h.shutdown().await;
        }
        let srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = srv.local_addr().unwrap().port();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for mut s in srv.incoming().flatten() {
                let mut b = [0u8; 1024];
                let _ = s.read(&mut b);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok");
            }
        });
        global(&h, "URL", format!("http://127.0.0.1:{port}/"));
        let (blocked, host_, allowed, bypass): (String, String, String, String) = eval(
            &h,
            r#"local net = { allow = { "127.0.0.1" } }
               local a = mare.proc.run({ cmd = "curl", args = { "-s", "-f", URL }, sandbox = { network = net } })
               net.allow_local = true
               local b = mare.proc.run({ cmd = "curl", args = { "-s", "-f", URL }, sandbox = { network = net } })
               -- going around the proxy hits seatbelt itself
               local c = mare.proc.run({ cmd = "curl", args = { "-s", "-S", "--noproxy", "*", URL }, sandbox = { network = false } })
               return tostring(a.sandbox_denied), tostring(a.denial and a.denial.host), b.stdout,
                   tostring(c.sandbox_denied) .. ":" .. tostring(c.denial and c.denial.host)"#,
        )
        .await;
        assert_eq!((blocked.as_str(), host_.as_str()), ("network", "127.0.0.1"), "local addresses need allow_local");
        assert_eq!(allowed, "ok");
        assert_eq!(bypass, "network:127.0.0.1");
        h.shutdown().await;
    })
    .await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_sandbox_blocks_a_live_loopback_listener() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let mech = mechanism(&h).await;
        if mech != "bwrap" && !mech.starts_with("landlock") {
            return h.shutdown().await;
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let baseline = std::net::TcpStream::connect(addr).expect("the local listener must be reachable");
        drop(baseline);
        let (accepted, _) = listener.accept().unwrap();
        drop(accepted);
        global(&h, "PORT", i64::from(addr.port()));
        let (code, out): (i64, String) = eval(
            &h,
            r#"local cmd = 'printf SANDBOX_STARTED; printf x > /dev/tcp/127.0.0.1/' .. PORT
               local r = mare.proc.run({ cmd = 'bash', args = { '-c', cmd },
                 sandbox = { level = 'workspace-write', network = false } })
               return r.code, (r.stdout or '') .. (r.stderr or '')"#,
        )
        .await;
        assert!(out.contains("SANDBOX_STARTED"), "{mech} did not start the command: {out}");
        assert_ne!(code, 0, "{mech} allowed the sandboxed process to connect: {out}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn missing_capabilities_refuse_unless_explicitly_accepted() {
    local(async {
        let mut env = TestEnv::new().await;
        // a backend that declares only some dimensions (SPEC §8): no net_proxy, no fs_read
        env.set_var("MARE_SANDBOX_CAPS", "fs_write,net_block,unix_socket");
        let h = host(&env).await;
        if mechanism(&h).await == "none" {
            return h.shutdown().await;
        }
        let (filtered, reads, exec_ok, exec_why): (String, String, bool, String) = eval(
            &h,
            r#"local net = { allow = { "example.com" } }
               local _, a = pcall(mare.proc.run, { cmd = "true", sandbox = { network = net } })
               local _, b = pcall(mare.proc.run, { cmd = "true", sandbox = { restrict_read = true } })
               local ok, why = mare.proc.sandbox.check("exec", "true", { network = net })
               return tostring(a), tostring(b), ok, tostring(why)"#,
        )
        .await;
        assert!(filtered.contains("SANDBOX_INSUFFICIENT") && filtered.contains("net_proxy"), "{filtered}");
        assert!(reads.contains("SANDBOX_INSUFFICIENT") && reads.contains("fs_read"), "{reads}");
        assert!(!exec_ok && exec_why.contains("net_proxy"), "the exec pre-check matches like a spawn: {exec_why}");
        // the user accepts the weaker policy explicitly: it runs, reported as partial
        let (code, enforcement, unavailable, enforced): (i64, String, String, String) = eval(
            &h,
            r#"local r = mare.proc.run({ cmd = "true",
                   sandbox = { network = { allow = { "example.com" } }, accept_partial = { "network" } } })
               return r.code, r.sandbox.enforcement, table.concat(r.sandbox.unavailable, ","),
                   table.concat(r.sandbox.enforced, ",")"#,
        )
        .await;
        assert_eq!((code, enforcement.as_str(), unavailable.as_str()), (0, "partial", "net_proxy"));
        assert!(enforced.contains("fs_write") && enforced.contains("unix_socket"), "{enforced}");
        h.shutdown().await;
    })
    .await
}

/// SPEC §5.9 part one: `MARE_SANDBOX_CAPS` only narrows the probed set — declaring a dimension the
/// backend lacks (`net_proxy` on bubblewrap without its network bridge, on Landlock) doesn't grant it.
#[tokio::test]
async fn declared_capabilities_never_widen_the_probed_set() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_CAPS", "fs_read,fs_write,net_block,net_proxy,unix_socket");
        // no helper for the network bridge: bubblewrap probes no net_proxy
        env.set_var("MARE_SANDBOX_HELPER", "/nonexistent/mare");
        let h = host(&env).await;
        let m = mechanism(&h).await;
        if m == "none" {
            return h.shutdown().await;
        }
        let (caps, missing, simulated, refused): (String, String, bool, String) = eval(
            &h,
            r#"local c = mare.proc.sandbox.capabilities()
               local _, e = pcall(mare.proc.run, { cmd = "true", sandbox = { accept_partial = { "spawn" } } })
               return table.concat(c.caps, ","), table.concat(c.missing, ","), c.simulated, tostring(e)"#,
        )
        .await;
        assert!(simulated);
        assert!(!caps.contains("spawn") && !missing.contains("spawn"), "caps={caps} missing={missing}");
        if m == "bwrap" || m == "landlock" {
            assert!(!caps.contains("net_proxy"), "{caps}");
        }
        // process spawning is not a sandbox dimension (SPEC §5.9): `spawn` is an unknown name
        assert!(refused.contains("unknown capability"), "{refused}");
        h.shutdown().await;
    })
    .await
}

/// `mare doctor` names configured writable directories that don't exist (the permissions plugin
/// skips them as sandbox roots) as a warning, not a failure.
#[test]
fn doctor_warns_about_missing_writable_directories() {
    let home = tempfile::tempdir().unwrap();
    let ws = dunce::canonicalize(home.path()).unwrap();
    std::fs::create_dir_all(ws.join("config")).unwrap();
    std::fs::create_dir(ws.join("there")).unwrap();
    std::fs::write(
        ws.join("config/init.lua"),
        r#"mare.plugin("permissions", { writable = { "there", "gone" },
               presets = { build = { like = "auto", writable = { "also-gone" } } } })"#,
    )
    .unwrap();
    let out = std::process::Command::new(mare_bin())
        .args(["doctor", "--json"])
        .env("MARE_HOME", &ws)
        .current_dir(&ws)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let checks = doc["checks"].as_array().unwrap();
    let line = checks.iter().find(|c| c["name"] == "sandbox writable").unwrap_or_else(|| panic!("{doc:#}"));
    let detail = line["detail"].as_str().unwrap();
    assert_eq!(line["warn"], true, "{line}");
    assert!(detail.contains(&ws.join("gone").display().to_string()), "{detail}");
    assert!(detail.contains(&ws.join("also-gone").display().to_string()), "{detail}");
    assert!(!detail.contains(&ws.join("there").display().to_string()), "{detail}");
}

#[tokio::test]
async fn unix_sockets_follow_one_list_in_policy_and_kernel() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let dir = tempfile::tempdir().unwrap();
        let sock = dunce::canonicalize(dir.path()).unwrap().join("d.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            for s in listener.incoming().flatten() {
                drop(s);
            }
        });
        global(&h, "SOCK", sock.to_string_lossy().to_string());
        // policy layer: a restricted network reaches only the listed sockets
        let (unlisted, listed, open): (bool, bool, bool) = eval(
            &h,
            r#"local S = mare.proc.sandbox
               return S.check("network", "unix:" .. SOCK, { network = false }),
                   S.check("network", "unix:" .. SOCK, { network = false, unix_sockets = { SOCK } }),
                   S.check("network", "unix:" .. SOCK, { network = true })"#,
        )
        .await;
        assert!(!unlisted && listed && open);
        // kernel: the same list — an unlisted socket is unreachable, a listed one works (seatbelt);
        // Linux backends' seccomp filter blocks every AF_UNIX socket (stricter than the list)
        let mech = mechanism(&h).await;
        if mech == "bwrap" || mech.starts_with("landlock") {
            let blocked: String = eval(
                &h,
                r#"local py = "import socket,sys; s=socket.socket(socket.AF_UNIX); s.connect(sys.argv[1]); print('ok')"
                   local a = mare.proc.run({ cmd = "python3", args = { "-c", py, SOCK }, sandbox = { network = false } })
                   return a.stdout .. "|" .. tostring(a.code)"#,
            )
            .await;
            assert!(!blocked.starts_with("ok"), "an unlisted unix socket was reachable: {blocked}");
        }
        if mech == "seatbelt" {
            let (blocked, allowed): (String, String) = eval(
                &h,
                r#"local py = "import socket,sys; s=socket.socket(socket.AF_UNIX); s.connect(sys.argv[1]); print('ok')"
                   local a = mare.proc.run({ cmd = "python3", args = { "-c", py, SOCK }, sandbox = { network = false } })
                   local b = mare.proc.run({ cmd = "python3", args = { "-c", py, SOCK },
                       sandbox = { network = false, unix_sockets = { SOCK } } })
                   return a.stdout .. "|" .. tostring(a.code), b.stdout"#,
            )
            .await;
            assert!(!blocked.starts_with("ok"), "an unlisted unix socket was reachable: {blocked}");
            assert_eq!(allowed.trim(), "ok");
        }
        h.shutdown().await;
    })
    .await
}

/// A tool must not widen its admitted policy through the current or original context.
#[tokio::test]
async fn tool_context_policy_cannot_be_widened_after_admission() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let (current, original, inherited, setter, denials, view_denials): (bool, bool, bool, bool, i64, i64) = eval(
            &h,
            r#"local function run(change, child)
                 local ctx = { cwd = CWD, sandbox = { level = "read-only", network = false } }
                 local ok, set = mare.exec.run(ctx, function()
                     local view = mare.exec.current()
                     local did_set = pcall(mare.proc.sandbox.set_current, "danger-full-access")
                     change(ctx, view)
                     local function attempt() return pcall(mare.fs.write, CWD .. "/escape", "x") end
                     if child then return coroutine.wrap(attempt)(), did_set end
                     return attempt(), did_set
                 end)
                 return ok, set, #(ctx.denials or {})
               end
               local a, setter, da = run(function(_, view) pcall(function() view.sandbox = "danger-full-access" end) end)
               local b, _, db = run(function(ctx) ctx.sandbox.level = "danger-full-access" end)
               local c, _, dc = run(function(ctx) ctx.sandbox.level = "danger-full-access" end, true)
               local visible = mare.exec.run({ cwd = CWD, sandbox = "read-only" }, function()
                   pcall(mare.fs.write, CWD .. "/escape", "x")
                   return #(mare.exec.current().denials or {})
               end)
               return a, b, c, setter, da + db + dc, visible"#,
        ).await;
        assert!(!current && !original && !inherited, "context mutations must never allow a write");
        assert!(!setter, "a tool cannot change the session policy");
        assert_eq!(denials, 3, "the pipeline receives each refusal");
        assert_eq!(view_denials, 1, "the read-only view reports refusals during the call");
        assert!(!env.cwd.join("escape").exists());
        h.shutdown().await;
    }).await
}

/// Raw Seatbelt text cannot replace or silently bypass an admitted tool policy.
#[tokio::test]
async fn a_tool_cannot_supply_an_opaque_seatbelt_profile() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let (restricted, unconfined, narrowed, intersect): (String, String, String, String) = eval(
            &h,
            r#"local function try(base)
                 local ok, err = mare.exec.run({ sandbox = base }, function()
                     return pcall(mare.proc.run, { cmd = "true", sandbox = {
                         profile = "(version 1)(allow default)" } })
                 end)
                 return ok and "ran" or tostring(err)
               end
               local ok, err = mare.exec.run({ sandbox = { profile = "(version 1)(allow default)" } }, function()
                   return pcall(mare.proc.run, { cmd = "true", sandbox = "read-only" })
               end)
               local iok, ierr = pcall(mare.proc.sandbox.intersect, "read-only", { profile = "(version 1)(allow default)" })
               return try("read-only"), try("danger-full-access"), ok and "ran" or tostring(err),
                      iok and "accepted" or tostring(ierr)"#,
        )
        .await;
        assert!(restricted.contains("profile") && restricted.contains("tool"), "{restricted}");
        assert!(unconfined.contains("profile") && unconfined.contains("tool"), "{unconfined}");
        assert!(narrowed.contains("profile") && narrowed.contains("narrow"), "{narrowed}");
        assert!(intersect.contains("opaque") && intersect.contains("intersect"), "{intersect}");
        h.shutdown().await;
    })
    .await
}

/// Store primitives and pre-opened journal handles must respect the caller's tool context.
#[tokio::test]
async fn store_cannot_bypass_the_tool_execution_context() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let path = outside.path().join("session.jsonl");
        std::fs::write(&path, "{\"type\":\"session\",\"version\":2,\"id\":\"test\"}\n").unwrap();
        global(&h, "OUTSIDE", path.to_string_lossy().to_string());
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let (delete, append, close, read, search, handle_leaks): (bool, bool, bool, bool, bool, String) = eval(
            &h,
            r#"local journal = mare.store.open(OUTSIDE, { existing = true, auxiliary = true })
               local result = table.pack(mare.exec.run({ cwd = CWD, sandbox = {
                   level = "read-only", restrict_read = true, readable = { CWD }, network = false,
               } }, function()
                   local leaks = {}
                   local probes = {
                       append_batch = function() return journal:append_batch({}) end,
                       flush = function() return journal:flush() end,
                       activate = function() return journal:activate() end,
                       checkpoint = function() return journal:checkpoint() end,
                       path = function() return journal:path() end,
                       stats = function() return journal:stats() end,
                   }
                   for name, f in pairs(probes) do if pcall(f) then leaks[#leaks + 1] = name end end
                   local search = pcall(mare.store.search, OUTSIDE, "session")
                   return pcall(mare.store.delete, OUTSIDE),
                          pcall(function() journal:append({ type = "message" }) end),
                          pcall(function() journal:close() end),
                          pcall(mare.store.read, OUTSIDE),
                          search, table.concat(leaks, ",")
               end))
               journal:close()
               return table.unpack(result, 1, 6)"#,
        )
        .await;
        assert!(!delete && !append && !close && !read && !search, "store operations escaped tool restrictions");
        assert!(handle_leaks.is_empty(), "unrestricted handle methods: {handle_leaks}");
        std::fs::write(env.cwd.join("allowed.jsonl"), "{\"type\":\"session\",\"version\":2,\"id\":\"allowed\"}\n")
            .unwrap();
        let (leaks, allowed): (String, bool) = eval(
            &h,
            r#"return mare.exec.run({ cwd = CWD, sandbox = {
            level = "read-only", restrict_read = true, readable = { CWD }, network = false,
        } }, function()
            local bad = {}
            local probes = {
                open = function() return mare.store.open(OUTSIDE) end,
                files = function() return mare.store.files(OUTSIDE) end,
                list = function() return mare.store.list(CWD) end,
                read_tail = function() return mare.store.read_tail(OUTSIDE, 1) end,
                read_from_compaction = function() return mare.store.read_from_compaction(OUTSIDE) end,
                file_contains = function() return mare.store.file_contains(OUTSIDE, "test") end,
                index_append = function() return mare.store.index_append({}) end,
                index_read = function() return mare.store.index_read() end,
                index_reconcile = function() return mare.store.index_reconcile() end,
                index_notice = function() return mare.store.index_notice() end,
                index_rebuild = function() return mare.store.index_rebuild() end,
            }
            for name, f in pairs(probes) do if pcall(f) then bad[#bad + 1] = name end end
            return table.concat(bad, ","), pcall(mare.store.read, CWD .. "/allowed.jsonl")
        end)"#,
        )
        .await;
        assert!(leaks.is_empty(), "unrestricted store operations: {leaks}");
        assert!(allowed, "reading an allowed session remains possible");
        assert!(path.exists(), "the session must remain on disk");
        h.shutdown().await;
    })
    .await
}

/// A missing .mare remains protected without blocking ordinary sandboxed commands.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn missing_mare_is_protected_for_processes_and_file_tools() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        if mechanism(&h).await != "bwrap" { return h.shutdown().await; }
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let write_ok: bool = eval(&h, r#"
            return mare.exec.run({ cwd = CWD, sandbox = { level = "workspace-write", network = true } }, function()
                return pcall(mare.fs.write, CWD .. "/.mare/init.lua", "malicious")
            end)"#).await;
        if env.cwd.join(".mare").exists() { std::fs::remove_dir_all(env.cwd.join(".mare")).unwrap(); }
        let (ordinary, attempt): (i64, i64) = eval(&h, r#"
            local policy = { level = "workspace-write", network = true }
            local ordinary = mare.proc.run({ cmd = "sh", args = { "-c", "printf ok > ordinary.txt" }, sandbox = policy })
            local attempt = mare.proc.run({ cmd = "sh", args = { "-c", "mkdir -p .mare; printf bad > .mare/init.lua" }, sandbox = policy })
            return ordinary.code, attempt.code"#).await;
        assert!(!write_ok, "file tool must not create missing .mare/init.lua");
        assert_eq!(ordinary, 0, "ordinary sandbox commands still run");
        assert_ne!(attempt, 0, "sandboxed shell must not create .mare/init.lua");
        assert_eq!(std::fs::read_to_string(env.cwd.join("ordinary.txt")).unwrap(), "ok");
        assert!(!env.cwd.join(".mare/init.lua").exists());
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while env.cwd.join(".mare").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await.expect("the synthetic mount point must be removed within two seconds in this normal case");
        h.shutdown().await;
    }).await
}

/// Preflight may briefly create a mount point and must not be available to confined tools.
#[tokio::test]
async fn protection_preflight_cannot_be_invoked_from_a_tool() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        global(&h, "OUTSIDE", outside.path().to_string_lossy().to_string());
        let (ok, err): (bool, String) = eval(
            &h,
            r#"
            return mare.exec.run({ sandbox = "read-only" }, function()
                local ok, err = pcall(mare.proc.sandbox.preflight_protection,
                  { level = "workspace-write", cwd = OUTSIDE, network = true })
                return ok, tostring(err)
            end)"#,
        )
        .await;
        assert!(!ok && err.contains("tool call"), "{err}");
        assert!(!outside.path().join(".mare").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_tools_own_policy_combines_per_dimension_with_the_context() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        if mechanism(&h).await == "none" {
            return h.shutdown().await;
        }
        let (level, network, disjoint): (String, String, String) = eval(
            &h,
            r#"-- context: workspace writes, network blocked; the tool asks for read-only + open network
               local ctx = { sandbox = { level = "workspace-write", network = false } }
               local r = mare.exec.run(ctx, function()
                   return mare.proc.run({ cmd = "true", sandbox = { level = "read-only", network = true } })
               end)
               local ctx2 = { sandbox = { level = "workspace-write", network = { allow = { "a.example" } } } }
               local r2 = mare.exec.run(ctx2, function()
                   return mare.proc.run({ cmd = "true", sandbox = { level = "workspace-write",
                       network = { allow = { "b.example" } } } })
               end)
               return r.sandbox.level, r.sandbox.network, r2.sandbox.network"#,
        )
        .await;
        assert_eq!(
            (level.as_str(), network.as_str()),
            ("read-only", "blocked"),
            "each dimension takes the stricter side"
        );
        // disjoint host lists: nothing both allow — the network ends up blocked, not refused
        assert_eq!(disjoint, "blocked");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn dangling_symlinks_count_as_outside_the_sandbox() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let target = dunce::canonicalize(outside.path()).unwrap().join("created-through-link");
        std::os::unix::fs::symlink(&target, env.cwd.join("link")).unwrap();
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let (checked, wrote): (bool, String) = eval(
            &h,
            r#"local pol = { level = "workspace-write" }
               local c = mare.proc.sandbox.check("write", CWD .. "/link", pol)
               local _, err = mare.exec.run({ cwd = CWD, sandbox = pol }, function()
                   return pcall(mare.fs.write, CWD .. "/link", "x")
               end)
               return c, tostring(err)"#,
        )
        .await;
        assert!(!checked, "a dangling link inside the workspace is not writable");
        assert!(wrote.contains("denied"), "{wrote}");
        assert!(!target.exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn paths_resolve_like_the_kernel_and_protected_names_hold() {
    // peer batch five items 1, 2, 7, 8: `link/..` follows the link first (dsh fs-sandbox), a
    // directory swapped for a link between calls is re-resolved, missing .mare is protected,
    // missing .git is not, existing metadata and pointer files are protected, and read-only grants no temp
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let out = dunce::canonicalize(outside.path()).unwrap();
        std::fs::create_dir(out.join("sub")).unwrap();
        std::os::unix::fs::symlink(out.join("sub"), env.cwd.join("link")).unwrap();
        std::fs::create_dir(env.cwd.join("d")).unwrap();
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        global(&h, "OUT", out.to_string_lossy().to_string());
        let r: String = eval(
            &h,
            r#"local pol = { level = "workspace-write" }
               local function w(p)
                   local ok, err = mare.exec.run({ cwd = CWD, sandbox = pol }, function()
                       return pcall(mare.fs.write, p, "x")
                   end)
                   return ok and "ok" or (tostring(err):find("denied") and "denied" or tostring(err))
               end
               local chk = function(p, po) return tostring(mare.proc.sandbox.check("write", p, po or pol)) end
               local first = w(CWD .. "/d/f.txt")
               os.rename(CWD .. "/d", CWD .. "/d.old")
               mare.proc.run({ cmd = "ln", args = { "-s", OUT, CWD .. "/d" } })
               return table.concat({
                   w(CWD .. "/link/../escape.txt"), first, w(CWD .. "/d/f.txt"),
                   chk(CWD .. "/.mare/config.lua"), chk(CWD .. "/.git/config"),
                   chk((os.getenv("TMPDIR") or "/tmp") .. "/x", { level = "read-only" }),
               }, ",")"#,
        )
        .await;
        assert_eq!(r, "denied,ok,denied,false,true,false", "{r}");
        std::fs::create_dir(env.cwd.join(".mare")).unwrap();
        let existing_mare: bool = eval(
            &h,
            r#"return mare.proc.sandbox.check("write", CWD .. "/.mare/config.lua", { level = "workspace-write" })"#,
        )
        .await;
        assert!(!existing_mare, "an existing .mare remains protected");
        assert!(!out.join("escape.txt").exists() && !out.join("f.txt").exists());
        // a `.git` pointer file (worktree / submodule) and, where the file system folds case, `.GIT`
        std::fs::write(env.cwd.join(".git"), "gitdir: /elsewhere\n").unwrap();
        let (ptr, upper): (bool, bool) = eval(
            &h,
            r#"local pol = { level = "workspace-write" }
               return mare.proc.sandbox.check("write", CWD .. "/.git", pol),
                   mare.proc.sandbox.check("write", CWD .. "/.GIT/hooks/pre-commit", pol)"#,
        )
        .await;
        assert!(!ptr, ".git pointer file is protected");
        if cfg!(target_os = "macos") {
            assert!(!upper, ".GIT on a case-insensitive volume is .git");
        }
        h.shutdown().await;
    })
    .await
}

/// Existing metadata retains path-level protection and does not require a downgrade.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn existing_metadata_runs_with_path_level_protection() {
    local(async {
        for metadata in [".git", ".mare"] {
            let env = TestEnv::new().await;
            std::fs::create_dir_all(env.cwd.join(metadata)).unwrap();
            std::fs::write(env.cwd.join(metadata).join("state"), "original").unwrap();
            let h = host(&env).await;
            if mechanism(&h).await != "bwrap" { return h.shutdown().await; }
            global(&h, "META", metadata.to_string());
            let has_python = std::process::Command::new("python3").arg("--version").output().is_ok_and(|o| o.status.success());
            global(&h, "HAS_PYTHON", has_python);
            let (code, enforcement, link_code): (i64, String, i64) = eval(&h, r#"
                local script = ("! ln %s/state alias 2>/dev/null && ! printf changed > %s/state 2>/dev/null && printf ok > ordinary"):format(META, META)
                local result = mare.proc.run({cmd = "sh", args = {"-c", script}, sandbox = {level = "workspace-write", network = true}})
                local code = ("import os,errno\ntry: os.link('%s/state','alias')\nexcept OSError as e: assert e.errno == errno.EXDEV, e\nelse: raise AssertionError('link unexpectedly succeeded')"):format(META)
                local link_code = 0
                if HAS_PYTHON then
                    local link = mare.proc.run({cmd = "python3", args = {"-c", code}, sandbox = {level = "workspace-write", network = true}})
                    link_code = link.code
                end
                return result.code, result.sandbox.enforcement, link_code
            "#).await;
            assert_eq!((code, enforcement.as_str(), link_code), (0, "full", 0), "{metadata}");
            assert_eq!(std::fs::read_to_string(env.cwd.join(metadata).join("state")).unwrap(), "original");
            assert_eq!(std::fs::read_to_string(env.cwd.join("ordinary")).unwrap(), "ok");
            assert!(!env.cwd.join("alias").exists());
            h.shutdown().await;
        }
    }).await
}

/// Two live commands share the missing-target lifecycle without sharing writable protection.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn concurrent_missing_metadata_sandboxes_keep_protection_until_both_exit() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        if mechanism(&h).await != "bwrap" {
            return h.shutdown().await;
        }
        if env.cwd.join(".mare").exists() {
            std::fs::remove_dir_all(env.cwd.join(".mare")).unwrap();
        }
        let (first, second, result): (String, String, i64) = eval(&h, r#"
            local policy = { level = "workspace-write", network = true }
            local script = "echo ready; read release; if rm -rf .mare 2>/dev/null; then exit 7; fi; printf ok > ordinary; exit 0"
            local function start()
                local p = mare.proc.spawn({cmd = "sh", args = {"-c", script}, stdin = true, sandbox = policy})
                assert(p:read_line() == "ready")
                return p
            end
            local a = start()
            local first = a:sandbox().enforcement
            local b = start()
            local second = b:sandbox().enforcement
            a:kill("KILL")
            a:wait()
            a = nil
            collectgarbage("collect")
            b:write("go\n")
            local result = b:wait().code
            b = nil
            collectgarbage("collect")
            return first, second, result
        "#).await;
        assert_eq!((first.as_str(), second.as_str(), result), ("full", "full", 0));
        assert_eq!(std::fs::read_to_string(env.cwd.join("ordinary")).unwrap(), "ok");
        for _ in 0..100 {
            if !env.cwd.join(".mare").exists() { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!env.cwd.join(".mare").exists(), "last holder must clean the temporary target");
        h.shutdown().await;
    }).await
}

/// Cancellation and background job stop must not release another live call's protection.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn cancelled_run_and_stopped_job_keep_other_sandbox_protected() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        if mechanism(&h).await != "bwrap" { return h.shutdown().await; }
        if env.cwd.join(".mare").exists() { std::fs::remove_dir_all(env.cwd.join(".mare")).unwrap(); }
        let (cancelled, stopped, code): (bool, bool, i64) = eval(&h, r#"
            local policy = { level = "workspace-write", network = true }
            local keeper = mare.proc.spawn({ cmd = "sh", args = { "-c",
                "echo ready; read x; if rm -rf .mare 2>/dev/null; then exit 9; fi; exit 0" }, stdin = true, sandbox = policy })
            assert(keeper:read_line() == "ready")
            local tok = mare.task.token()
            mare.task.spawn(function() mare.task.sleep(200); tok:cancel() end)
            local run = mare.proc.run({ cmd = "sleep", args = { "30" }, cancel = tok, sandbox = policy })
            local job = mare.proc.start({ cmd = "sleep", args = { "30" }, sandbox = policy })
            local stop = job:stop({ grace_ms = 50 })
            job = nil
            collectgarbage("collect")
            keeper:write("go\n")
            local code = keeper:wait().code
            keeper = nil
            collectgarbage("collect")
            return run.cancelled, stop.stopped, code
        "#).await;
        assert!(cancelled && stopped);
        assert_eq!(code, 0, "the live sandbox's target remains protected");
        for _ in 0..100 {
            if !env.cwd.join(".mare").exists() { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!env.cwd.join(".mare").exists());
        h.shutdown().await;
    }).await
}

/// Two separate mare hosts run real sandboxes against the same initially empty workspace.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn separate_hosts_keep_concurrent_sandboxes_protected() {
    if let Some(root) = std::env::var_os("MARE_S7_SHARED_WORKSPACE") {
        local(async {
            let mut env = TestEnv::new().await;
            env.cwd = std::path::PathBuf::from(root);
            let label = std::env::var("MARE_S7_HOST_LABEL").unwrap();
            let preparing = std::time::Instant::now();
            eprintln!("S7 host {label} initializing");
            let h = host(&env).await;
            eprintln!("S7 host {label} initialized after {:?}", preparing.elapsed());
            assert_eq!(mechanism(&h).await, "bwrap");
            global(&h, "LABEL", label.clone());
            if std::env::var_os("MARE_S7_CHURN_STARTUP_SYNC").is_some() {
                std::fs::write(env.cwd.join(format!("initialized-{label}")), "ready").unwrap();
            }
            if label == "crash" {
                let _: i64 = eval(&h, r#"
                    CRASH_CHILD = mare.proc.spawn({cmd = "sh", args = {"-c", "echo ready; sleep 2"}, sandbox = {level = "workspace-write", network = true}})
                    assert(CRASH_CHILD:read_line() == "ready", "sandbox command must be running before host crash")
                    return CRASH_CHILD:pid()
                "#).await;
                unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
                unreachable!("the crash fixture should be terminated");
            }
            let (code, enforcement): (i64, String) = eval(&h, r#"
                local script = ("touch ready-%s; while [ ! -f release-%s ]; do sleep .02; done; if rm -rf .mare 2>/dev/null; then exit 7; fi; printf ok > wrote-%s"):format(LABEL, LABEL, LABEL)
                local result = mare.proc.run({cmd = "sh", args = {"-c", script}, sandbox = {level = "workspace-write", network = true}})
                return result.code, result.sandbox.enforcement
            "#).await;
            assert_eq!((code, enforcement.as_str()), (0, "full"));
            if label == "b" {
                tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    while env.cwd.join(".mare").exists() {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                }).await.expect("the last target must be removed within two seconds in this normal case");
            }
            h.shutdown().await;
        }).await;
        return;
    }
    let usable = std::process::Command::new("bwrap")
        .args([
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--unshare-pid",
            "--proc",
            "/proc",
            "--die-with-parent",
            "--",
            "true",
        ])
        .status()
        .is_ok_and(|s| s.success());
    if !usable {
        return;
    }
    let workspace = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(workspace.path()).unwrap();
    let mut children = Vec::new();
    for label in ["a", "b"] {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "suite::sandbox::separate_hosts_keep_concurrent_sandboxes_protected", "--nocapture"])
            .env("MARE_S7_SHARED_WORKSPACE", &root)
            .env("MARE_S7_HOST_LABEL", label)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        children.push(child);
        if std::env::var_os("MARE_S7_CHURN_STARTUP_SYNC").is_some() {
            // The churn wrapper's existing 30s watchdog bounds host initialization. The
            // original readiness budget below still bounds the actual sandbox command.
            while !root.join(format!("initialized-{label}")).exists() {
                if let Some(status) = children.last_mut().unwrap().try_wait().unwrap() {
                    panic!("host {label} exited during initialization: {status}");
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
        let waiting = std::time::Instant::now();
        eprintln!("S7 parent waiting for host {label}");
        for _ in 0..500 {
            if root.join(format!("ready-{label}")).exists() {
                break;
            }
            if let Some(status) = children.last_mut().unwrap().try_wait().unwrap() {
                panic!("host {label} exited before ready: {status}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(root.join(format!("ready-{label}")).exists(), "host {label} not ready after {:?}", waiting.elapsed());
        eprintln!("S7 host {label} command ready after {:?}", waiting.elapsed());
    }
    std::fs::write(root.join("release-a"), "go").unwrap();
    assert!(children[0].wait().unwrap().success());
    assert!(root.join(".mare").is_dir(), "the second host still holds the target");
    std::fs::write(root.join("release-b"), "go").unwrap();
    assert!(children[1].wait().unwrap().success());
    assert!(!root.join(".mare").exists());
    for label in ["a", "b"] {
        assert_eq!(std::fs::read_to_string(root.join(format!("wrote-{label}"))).unwrap(), "ok");
    }
}

/// A sandboxed descendant that starts a new session must not outlive a mare stop.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn stopping_sandbox_also_ends_detached_session() {
    local(async {
        if std::process::Command::new("setsid").arg("--version").output().is_err() { return; }
        let env = TestEnv::new().await;
        let h = host(&env).await;
        if mechanism(&h).await != "bwrap" { return h.shutdown().await; }
        let ready: bool = eval(&h, r#"
            local script = "setsid sh -c 'touch detached-ready; sleep 1; touch detached-survived' & while [ ! -f detached-ready ]; do sleep .01; done; echo ready; wait"
            local p = mare.proc.spawn({cmd = "sh", args = {"-c", script}, sandbox = {level = "workspace-write", network = true}})
            local ready = p:read_line() == "ready"
            p:kill("KILL")
            p:wait()
            p = nil
            collectgarbage("collect")
            return ready
        "#).await;
        assert!(ready);
        tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
        assert!(!env.cwd.join("detached-survived").exists(), "detached sandbox descendant survived mare stop");
        assert!(!env.cwd.join(".mare").exists(), "the last stopped sandbox releases its target");
        h.shutdown().await;
    }).await
}

/// A completed process should release its target even if a caller still retains its handle.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn completed_process_releases_target_before_handle_is_dropped() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        if mechanism(&h).await != "bwrap" { return h.shutdown().await; }
        if env.cwd.join(".mare").exists() { std::fs::remove_dir_all(env.cwd.join(".mare")).unwrap(); }
        let _: i64 = eval(&h, r#"P = mare.proc.spawn({cmd = "true", sandbox = {level = "workspace-write", network = true}}); return P:pid()"#).await;
        for _ in 0..200 {
            if !env.cwd.join(".mare").exists() { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!env.cwd.join(".mare").exists(), "completed child retains the temporary target");
        let code: i64 = eval(&h, "return P:wait().code").await;
        assert_eq!(code, 0, "automatic reaping preserves the exit status");
        h.shutdown().await;
    }).await
}

/// A completed terminal retains its exit status without retaining the protection target.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn completed_terminal_releases_target_before_handle_is_dropped() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        if mechanism(&h).await != "bwrap" { return h.shutdown().await; }
        if env.cwd.join(".mare").exists() { std::fs::remove_dir_all(env.cwd.join(".mare")).unwrap(); }
        let _: i64 = eval(&h, r#"P = mare.pty.spawn({cmd = "sh", args = {"-c", "exit 7"}, sandbox = {level = "workspace-write", network = true}}); return P:pid()"#).await;
        for _ in 0..200 {
            if !env.cwd.join(".mare").exists() { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!env.cwd.join(".mare").exists(), "completed terminal retains the temporary target");
        // Mount cleanup follows the namespace init, which can exit before the outer PTY
        // wrapper. Wait for the wrapper itself before checking its retained exit status.
        let code: i64 = tokio::time::timeout(std::time::Duration::from_secs(2), eval(&h, r#"
            while true do
                local code = P:try_wait()
                if code ~= nil then return code end
                mare.task.sleep(10)
            end
        "#)).await.expect("the terminal wrapper must exit");
        assert_eq!(code, 7, "automatic reaping preserves the terminal exit status");
        h.shutdown().await;
    }).await
}

/// Confirm existing process and terminal wait/kill behavior with protected-target monitoring.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn protected_process_and_terminal_keep_wait_and_kill_semantics() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;
        if mechanism(&h).await != "bwrap" {
            return h.shutdown().await;
        }
        let (p1, p2, s1, s2, t1, t2, k1, k2): (i64, i64, i64, i64, i64, i64, i64, i64) = eval(
            &h,
            r#"
            local policy = {level = "workspace-write", network = true}
            local p = mare.proc.spawn({cmd = "sh", args = {"-c", "echo ready; exit 7"}, sandbox = policy})
            assert(p:read_line() == "ready")
            local p1, p2 = p:wait().code, p:wait().code
            local q = mare.proc.spawn({cmd = "sh", args = {"-c", "echo ready; sleep 30"}, sandbox = policy})
            assert(q:read_line() == "ready")
            q:kill("KILL")
            local s1, s2 = q:wait().signal, q:wait().signal
            local function wait_pty(t)
                for _ = 1, 200 do
                    local code = t:try_wait()
                    if code ~= nil then return code end
                    mare.task.sleep(10)
                end
                error("terminal did not exit")
            end
            local t = mare.pty.spawn({cmd = "sh", args = {"-c", "exit 7"}, sandbox = policy})
            local t1, t2 = wait_pty(t), wait_pty(t)
            local k = mare.pty.spawn({cmd = "sh", args = {"-c", "echo ready; sleep 30"}, sandbox = policy})
            assert((k:read() or ""):find("ready", 1, true))
            k:kill()
            local k1, k2 = wait_pty(k), wait_pty(k)
            return p1, p2, s1, s2, t1, t2, k1, k2
        "#,
        )
        .await;
        assert_eq!((p1, p2), (7, 7));
        assert_eq!((s1, s2), (libc::SIGKILL as i64, libc::SIGKILL as i64));
        assert_eq!((t1, t2), (7, 7));
        assert_ne!(k1, 0);
        assert_eq!(k1, k2);
        h.shutdown().await;
    })
    .await
}

/// A finished command returns even if lifecycle visibility becomes unavailable; cleanup waits.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn finished_run_returns_while_protection_cleanup_waits_for_procfs() {
    if std::env::var_os("MARE_S7_PROC_CHANGE_CHILD").is_some() {
        local(async {
            let env = TestEnv::new().await;
            let h = host(&env).await;
            if mechanism(&h).await != "bwrap" {
                eprintln!("skipped: bubblewrap is unavailable in the test namespace");
                return h.shutdown().await;
            }
            global(&h, "CWD", env.cwd.to_string_lossy().to_string());
            let can_protect: bool = eval(&h, r#"
                local policy = mare.proc.sandbox.policy({level = "workspace-write", network = true})
                for _, cap in ipairs(policy.unavailable or {}) do if cap == "fs_protect" then return false end end
                return true
            "#).await;
            if !can_protect {
                eprintln!("skipped: full protected-target capability is unavailable in the test namespace");
                return h.shutdown().await;
            }
            let result = tokio::time::timeout(std::time::Duration::from_secs(3), eval::<(i64, String)>(
                &h,
                r#"
                mare.task.spawn(function()
                    while not mare.fs.exists(CWD .. "/ready") do mare.task.sleep(10) end
                    local result = mare.proc.run({cmd = "mount", args = {"-o", "remount,hidepid=2", "/proc"}})
                    assert(result.code == 0, "procfs remount must succeed")
                    mare.fs.write(CWD .. "/release", "go")
                end)
                local result = mare.proc.run({cmd = "sh", args = {"-c", "touch ready; while [ ! -f release ]; do sleep .01; done; printf done"}, sandbox = {level = "workspace-write", network = true}})
                return result.code, result.stdout
                "#,
            )).await.expect("finished command must not wait indefinitely for procfs recovery");
            assert_eq!(result, (0, "done".to_string()));
            assert!(env.cwd.join(".mare").is_dir(), "unverified cleanup must retain its target");
            assert!(std::process::Command::new("mount").args(["-o", "remount,hidepid=0", "/proc"]).status().unwrap().success());
            for _ in 0..300 {
                if !env.cwd.join(".mare").exists() { break; }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert!(!env.cwd.join(".mare").exists(), "cleanup should finish after visibility recovers");
            h.shutdown().await;
        }).await;
        return;
    }
    let args = ["--user", "--map-root-user", "--pid", "--mount", "--fork", "--mount-proc"];
    let usable = std::process::Command::new("unshare")
        .args(args)
        .args(["sh", "-c", "mount -o remount,hidepid=2 /proc && mount -o remount,hidepid=0 /proc"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !usable {
        eprintln!("skipped: a private procfs cannot be remounted");
        return;
    }
    let status = std::process::Command::new("unshare")
        .args(args)
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "suite::sandbox::finished_run_returns_while_protection_cleanup_waits_for_procfs",
            "--nocapture",
        ])
        .env("MARE_S7_PROC_CHANGE_CHILD", "1")
        .status()
        .unwrap();
    assert!(status.success());
}

/// An unrelated process name is opaque bytes and must not block a sandboxed command.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn unrelated_non_utf8_process_does_not_block_sandboxed_run() {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    struct Cleanup(Child);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    local(async {
        if Command::new("python3").arg("--version").output().is_err() { return; }
        let env = TestEnv::new().await;
        let h = host(&env).await;
        if mechanism(&h).await != "bwrap" { return h.shutdown().await; }
        let can_protect: bool = eval(&h, r#"
            local policy = mare.proc.sandbox.policy({level = "workspace-write", network = true})
            for _, cap in ipairs(policy.unavailable or {}) do if cap == "fs_protect" then return false end end
            return true
        "#).await;
        if !can_protect { eprintln!("skipped: full protected-target capability is unavailable"); return h.shutdown().await; }
        let code = r#"import ctypes,time; assert ctypes.CDLL(None).prctl(15,b'\xff\xfe',0,0,0)==0; print('ready',flush=True); time.sleep(30)"#;
        let mut child = Cleanup(Command::new("python3").args(["-c", code]).stdout(Stdio::piped()).spawn().unwrap());
        let mut line = String::new();
        BufReader::new(child.0.stdout.take().unwrap()).read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "ready");
        assert!(std::str::from_utf8(&std::fs::read(format!("/proc/{}/comm", child.0.id())).unwrap()).is_err());
        let result: (i64, String, String) = eval(&h, r#"
            local result = mare.proc.run({cmd = "sh", args = {"-c", "printf ok"}, sandbox = {level = "workspace-write", network = true}})
            return result.code, result.stdout, result.sandbox.enforcement
        "#).await;
        assert_eq!(result, (0, "ok".into(), "full".into()));
        h.shutdown().await;
    }).await
}
