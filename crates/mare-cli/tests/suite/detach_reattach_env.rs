//! Detachable sessions P3: reattaching from a different terminal updates terminal-identity
//! detection (colors, images, hyperlinks, notifications, bell, tmux) and the stable
//! `SSH_AUTH_SOCK` symlink, while keeping the bash tool's startup environment intact.
#![cfg(unix)]

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::common::*;

const READY: &str = "Ask mare anything";
const COLS: u16 = 100;
const ROWS: u16 = 30;

struct Detachable {
    home: tempfile::TempDir,
}

impl Detachable {
    fn new(test: &str) -> Option<Self> {
        let backend = mare_binding::ossandbox::backend().name();
        mare_binding::ossandbox::expect::require(test, backend, &["bwrap", "seatbelt"])
            .then(|| Self { home: tempfile::tempdir().unwrap() })
    }

    fn path(&self) -> &Path {
        self.home.path()
    }

    fn cmd(&self) -> MareCmd {
        MareCmd::new().home_dir(self.path())
    }

    fn sockets(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.path().join("state/attach"))
            .map(|entries| entries.map(|e| e.unwrap().path()).collect())
            .unwrap_or_default()
    }

    fn worker(&self) -> u32 {
        let sockets = self.sockets();
        assert_eq!(sockets.len(), 1, "one attach socket: {sockets:?}");
        sockets[0].file_stem().unwrap().to_str().unwrap().parse().unwrap()
    }

    fn agent_link(&self, pid: u32) -> PathBuf {
        self.path().join("state/agent").join(format!("{pid}.sock"))
    }

    fn run_bg(&self, args: &[&str]) -> std::process::Output {
        let mare = mare_pty_program(&mut Vec::new()).to_string();
        let tmp = self.path().join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        std::process::Command::new(mare)
            .args(args)
            .env("MARE_HOME", self.path())
            .env("TMPDIR", &tmp)
            .env("TMP", &tmp)
            .env("TEMP", &tmp)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    }

    fn attach(&self, pid: u32) -> MareCmd {
        self.cmd().no_init().args(["--set", "plugins.onboarding.plugins=false", "bg", "attach", &pid.to_string()])
    }
}

impl Drop for Detachable {
    fn drop(&mut self) {
        for socket in self.sockets() {
            let pid = socket.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse().ok());
            mare_binding::platform::signal_tree(pid, mare_binding::platform::Signal::Kill);
        }
    }
}

fn clear_term_env(cmd: MareCmd) -> MareCmd {
    // Clear every allowlisted terminal-identity variable so each PTY client presents only its own.
    mare_shared::term_env::ALLOWLIST
        .iter()
        .fold(cmd, |c, k| c.env_remove(k))
        .env_remove("SSH_AUTH_SOCK")
        .env("MARE_NO_TERM_PROBE", "1")
}

fn caps_plugin(caps_file: &Path) -> String {
    let caps_path = caps_file.to_string_lossy();
    format!(
        r#"return {{
    name = "reattach-probe",
    inject = {{ "commands" }},
    apply = function(ctx)
        ctx.commands:register("caps", {{
            local_only = true,
            description = "write caps json",
            run = function()
                local data = mare.ui.caps()
                data.env_ssh_call = mare.env("SSH_CONNECTION")
                data.env_ssh_get = mare.env.get("SSH_CONNECTION")
                local f = assert(io.open({caps_path:?}, "w"))
                f:write(mare.json.encode(data))
                f:close()
            end,
        }})
        ctx.commands:register("ping", {{
            local_only = true,
            description = "send auto notification",
            run = function()
                mare.ui.notify_os("PING", {{ protocol = "auto", bell = true }})
            end,
        }})
        ctx.commands:register("border", {{
            local_only = true,
            description = "toggle border option",
            run = function()
                mare.o.border = mare.o.border == "single" and "rounded" or "single"
            end,
        }})
    end,
}}"#
    )
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(WAIT_SECS);
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        // sleep-ok: polls symlink or file state with no event hook
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn send_slash(p: &mut PtySession, cmd: &str, hint: &str) {
    p.send(cmd.as_bytes());
    p.wait_screen(hint, |s| s.contains(hint));
    p.send(b"\r");
}

fn read_caps(p: &mut PtySession, caps_file: &Path) -> Value {
    let _ = std::fs::remove_file(caps_file);
    send_slash(p, "/caps", "write caps json");
    p.wait_file(caps_file)
}

fn send_ping(p: &mut PtySession) {
    send_slash(p, "/ping", "send auto notification");
}

fn send_border(p: &mut PtySession) {
    send_slash(p, "/border", "toggle border option");
}

fn send_detach(p: &mut PtySession) {
    send_slash(p, "/detach", "/detach");
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn read_frame(stream: &mut UnixStream) -> (u8, Vec<u8>) {
    let mut header = [0u8; 5];
    stream.read_exact(&mut header).unwrap();
    let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).unwrap();
    (header[4], payload)
}

#[test]
fn pty_reattach_updates_capabilities_notifications_tmux_and_agent_link() {
    let Some(d) = Detachable::new("pty_reattach_updates_capabilities_notifications_tmux_and_agent_link") else {
        return;
    };
    let agent1 = d.path().join("fake-agent-1.sock");
    let agent2 = d.path().join("fake-agent-2.sock");
    let env_log = d.path().join("bash-env.txt");
    let caps_file = d.path().join("caps.json");
    let script = json!([
        {
            "tool_calls": [{
                "name": "bash",
                "arguments": {
                    "command": format!(
                        "printf 'TERM=%s\\nTP=%s\\nSOCK=%s\\nTARGET=%s\\n' \"$TERM\" \"$TERM_PROGRAM\" \"$SSH_AUTH_SOCK\" \"$(readlink \"$SSH_AUTH_SOCK\" 2>/dev/null || echo none)\" > '{}'; echo BASH_OK",
                        env_log.display()
                    ),
                    "description": "record bash env"
                }
            }]
        },
        { "text": "FIRST_DONE" },
        {
            "tool_calls": [{
                "name": "bash",
                "arguments": {
                    "command": format!(
                        "printf 'TERM=%s\\nTP=%s\\nSOCK=%s\\nTARGET=%s\\n' \"$TERM\" \"$TERM_PROGRAM\" \"$SSH_AUTH_SOCK\" \"$(readlink \"$SSH_AUTH_SOCK\" 2>/dev/null || echo none)\" > '{}'; echo BASH_OK_2",
                        env_log.display()
                    ),
                    "description": "record bash env after reattach"
                }
            }]
        },
        { "text": "SECOND_DONE" }
    ]);

    // 1. First terminal: kitty + truecolor + SSH agent 1.
    let mut p1 = clear_term_env(d.cmd())
        .faux(script)
        .setup("plugins = { permissions = { preset = \"full-access\", untrusted_preset = \"full-access\" } }")
        .plugin("reattach-probe", &caps_plugin(&caps_file))
        .env("MARE_DETACHABLE", "1")
        .env("TERM_PROGRAM", "kitty")
        .env("TERM", "xterm-kitty")
        .env("COLORTERM", "truecolor")
        .env("KITTY_WINDOW_ID", "1")
        .env("SSH_AUTH_SOCK", agent1.to_str().unwrap())
        .pty(COLS, ROWS);
    p1.wait_screen("kitty ready", |s| s.contains(READY));
    let worker = d.worker();
    let link = d.agent_link(worker);
    let agent_dir_mode = std::fs::metadata(d.path().join("state/agent")).unwrap().permissions().mode() & 0o777;
    assert_eq!(agent_dir_mode, 0o700, "agent dir must be 0700");
    assert_eq!(std::fs::read_link(&link).unwrap(), agent1);

    let c1 = read_caps(&mut p1, &caps_file);
    assert_eq!(c1["color_depth"], "truecolor", "{c1}");
    assert_eq!(c1["truecolor"], true, "{c1}");
    assert_eq!(c1["no_color"], false, "{c1}");
    assert_eq!(c1["images"], "kitty", "{c1}");
    assert_eq!(c1["hyperlinks"], true, "{c1}");
    assert_eq!(c1["multiplexer"], "", "{c1}");
    assert_eq!(c1["term_program"], "kitty", "{c1}");
    assert_eq!(c1["term"], "xterm-kitty", "{c1}");
    assert!(c1["env_ssh_call"].is_null(), "{c1}");
    assert!(c1["env_ssh_get"].is_null(), "{c1}");

    let mark1 = p1.bytes().len();
    send_ping(&mut p1);
    p1.wait_raw("kitty osc99 notify", |r| r.get(mark1..).is_some_and(|s| contains_bytes(s, b"\x1b]99;")));

    p1.prompt_screen("check env", "bash finished", |s| s.contains("FIRST_DONE") && s.contains(READY));
    let recorded = std::fs::read_to_string(&env_log).unwrap();
    assert!(recorded.contains("TERM=dumb\n"), "{recorded}");
    assert!(recorded.contains("TP=kitty\n"), "{recorded}");
    assert!(recorded.contains(&format!("SOCK={}\n", link.display())), "{recorded}");
    assert!(recorded.contains(&format!("TARGET={}\n", agent1.display())), "{recorded}");

    send_detach(&mut p1);
    assert_eq!(p1.wait_exit_code(15), Some(0));

    // 2. Second terminal: xterm-256color, no COLORTERM, no TERM_PROGRAM, agent 2, SSH_CONNECTION.
    let ssh_conn = "10.0.0.1 12345 10.0.0.2 22";
    let mut p2 = clear_term_env(d.attach(worker))
        .env("TERM", "xterm-256color")
        .env("SSH_CONNECTION", ssh_conn)
        .env("SSH_AUTH_SOCK", agent2.to_str().unwrap())
        .pty(COLS, ROWS);
    p2.wait_screen("xterm attached", |s| s.contains(READY));
    assert_eq!(std::fs::read_link(&link).unwrap(), agent2);
    let c2 = read_caps(&mut p2, &caps_file);
    assert_eq!(c2["color_depth"], "256", "{c2}");
    assert_eq!(c2["truecolor"], false, "{c2}");
    assert_eq!(c2["no_color"], false, "{c2}");
    assert_eq!(c2["images"], "none", "{c2}");
    assert_eq!(c2["hyperlinks"], false, "{c2}");
    assert_eq!(c2["term_program"], "", "{c2}");
    assert_eq!(c2["term"], "xterm-256color", "{c2}");
    assert_eq!(c2["env_ssh_call"], ssh_conn, "{c2}");
    assert_eq!(c2["env_ssh_get"], ssh_conn, "{c2}");

    // Changing a UI option triggers `apply_shell()` -> `mare.ui.set_color_mode()`, which must
    // keep 256-color mode (no truecolor SGR).
    let border2 = p2.bytes().len();
    send_border(&mut p2);
    p2.wait_raw("256-color border redraw", |r| r.get(border2..).is_some_and(|s| contains_bytes(s, "┌".as_bytes())));
    let border2_bytes = p2.bytes();
    assert!(
        !contains_bytes(&border2_bytes[border2..], b"\x1b[38;2;")
            && !contains_bytes(&border2_bytes[border2..], b"\x1b[48;2;"),
        "option change brought back truecolor SGR on 256-color terminal"
    );

    let mark2 = p2.bytes().len();
    send_ping(&mut p2);
    p2.wait_raw("xterm bel notify", |r| r.get(mark2..).is_some_and(|s| s.contains(&0x07)));
    let slice2 = p2.bytes();
    assert!(!contains_bytes(&slice2[mark2..], b"\x1b]99;"), "old kitty notify leaked");
    p2.prompt_screen("check env 2", "bash finished after reattach", |s| s.contains("SECOND_DONE") && s.contains(READY));
    let recorded2 = std::fs::read_to_string(&env_log).unwrap();
    assert!(recorded2.contains("TERM=dumb\n"), "{recorded2}");
    assert!(recorded2.contains("TP=kitty\n"), "bash tool keeps startup TERM_PROGRAM: {recorded2}");
    assert!(recorded2.contains(&format!("SOCK={}\n", link.display())), "{recorded2}");
    assert!(recorded2.contains(&format!("TARGET={}\n", agent2.display())), "{recorded2}");
    send_detach(&mut p2);
    assert_eq!(p2.wait_exit_code(15), Some(0));

    // 3. Third terminal: TERM=dumb + NO_COLOR=1, no SSH agent (link removed).
    let mut p3 = clear_term_env(d.attach(worker)).env("TERM", "dumb").env("NO_COLOR", "1").pty(COLS, ROWS);
    p3.wait_screen("dumb attached", |s| s.contains(READY));
    assert!(std::fs::symlink_metadata(&link).is_err(), "agent link must be removed when client has no agent");
    let mark3 = p3.bytes().len();
    let c3 = read_caps(&mut p3, &caps_file);
    assert_eq!(c3["color_depth"], "none", "{c3}");
    assert_eq!(c3["truecolor"], false, "{c3}");
    assert_eq!(c3["no_color"], true, "{c3}");
    assert_eq!(c3["images"], "none", "{c3}");
    assert_eq!(c3["hyperlinks"], false, "{c3}");
    assert_eq!(c3["term"], "dumb", "{c3}");
    assert!(c3["env_ssh_call"].is_null(), "absent SSH_CONNECTION must be nil after reattach: {c3}");
    assert!(c3["env_ssh_get"].is_null(), "absent SSH_CONNECTION must be nil after reattach: {c3}");
    let border3 = p3.bytes().len();
    send_border(&mut p3);
    p3.wait_raw("NO_COLOR border redraw", |r| r.get(border3..).is_some_and(|s| contains_bytes(s, "╭".as_bytes())));
    let dumb_bytes = p3.bytes();
    let dumb_slice = &dumb_bytes[mark3..];
    assert!(
        !contains_bytes(dumb_slice, b"\x1b[38;") && !contains_bytes(dumb_slice, b"\x1b[48;"),
        "NO_COLOR frame (including after option change) must not emit RGB/256 color SGR"
    );
    let ping3 = p3.bytes().len();
    send_ping(&mut p3);
    p3.wait_raw("dumb bel notify", |r| r.get(ping3..).is_some_and(|s| s.contains(&0x07)));
    let ping3_bytes = p3.bytes();
    assert!(!contains_bytes(&ping3_bytes[ping3..], b"\x1b]99;"), "old kitty notify leaked");
    send_detach(&mut p3);
    assert_eq!(p3.wait_exit_code(15), Some(0));

    // 4. Fourth terminal: inside tmux with outer kitty markers.
    let mut p4 = clear_term_env(d.attach(worker))
        .env("TERM_PROGRAM", "kitty")
        .env("TERM", "tmux-256color")
        .env("KITTY_WINDOW_ID", "1")
        .env("TMUX", "/tmp/tmux-test/default,1,0")
        .env("TMUX_PANE", "%0")
        .pty(COLS, ROWS);
    p4.wait_screen("tmux attached", |s| s.contains(READY));
    let c4 = read_caps(&mut p4, &caps_file);
    assert_eq!(c4["color_depth"], "truecolor", "{c4}");
    assert_eq!(c4["multiplexer"], "tmux", "{c4}");
    assert_eq!(c4["images"], "none", "{c4}");
    assert_eq!(c4["hyperlinks"], false, "{c4}");
    assert_eq!(c4["term_program"], "kitty", "{c4}");
    assert_eq!(c4["term"], "tmux-256color", "{c4}");

    let mark4 = p4.bytes().len();
    send_ping(&mut p4);
    p4.wait_raw("tmux-wrapped osc99", |r| r.get(mark4..).is_some_and(|s| contains_bytes(s, b"\x1bPtmux;\x1b\x1b]99;")));
    send_detach(&mut p4);
    assert_eq!(p4.wait_exit_code(15), Some(0));

    // 5. Fifth terminal: back outside tmux (Apple_Terminal): tmux markers are unset.
    let mut p5 = clear_term_env(d.attach(worker))
        .env("TERM_PROGRAM", "Apple_Terminal")
        .env("TERM", "xterm-256color")
        .pty(COLS, ROWS);
    p5.wait_screen("outside tmux attached", |s| s.contains(READY));
    let c5 = read_caps(&mut p5, &caps_file);
    assert_eq!(c5["color_depth"], "256", "{c5}");
    assert_eq!(c5["multiplexer"], "", "{c5}");
    assert_eq!(c5["term_program"], "Apple_Terminal", "{c5}");
    assert_eq!(c5["images"], "none", "{c5}");
    assert_eq!(c5["hyperlinks"], false, "{c5}");
    let mark5 = p5.bytes().len();
    send_ping(&mut p5);
    p5.wait_raw("apple terminal bel notify", |r| r.get(mark5..).is_some_and(|s| s.contains(&0x07)));
    let slice5 = p5.bytes();
    assert!(!contains_bytes(&slice5[mark5..], b"\x1bPtmux;"), "old tmux passthrough leaked");
    send_detach(&mut p5);
    assert_eq!(p5.wait_exit_code(15), Some(0));

    // Stop worker cleanly and confirm agent symlink directory stays clean.
    let out = d.run_bg(&["bg", "stop", &worker.to_string()]);
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    wait_until("agent link removed", || std::fs::symlink_metadata(&link).is_err());
}

#[test]
fn pty_older_client_without_term_env_still_attaches_and_bg_agent_lifecycle() {
    let Some(d) = Detachable::new("pty_older_client_without_term_env_still_attaches_and_bg_agent_lifecycle") else {
        return;
    };
    let tmp = d.path().join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let mare = mare_pty_program(&mut Vec::new()).to_string();
    let out = std::process::Command::new(mare)
        .args(["--bg", "--trust", "--set", "plugins.onboarding.plugins=false"])
        .env("MARE_HOME", d.path())
        .env("TMPDIR", &tmp)
        .env("TMP", &tmp)
        .env("TEMP", &tmp)
        .env_remove("SSH_AUTH_SOCK")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let worker = d.worker();
    let link = d.agent_link(worker);
    let agent_dir_mode = std::fs::metadata(d.path().join("state/agent")).unwrap().permissions().mode() & 0o777;
    assert_eq!(agent_dir_mode, 0o700);
    assert!(std::fs::symlink_metadata(&link).is_err(), "no link when --bg launched without agent");

    // Older client omits `term_env` and `ssh_auth_sock` completely.
    let sock = d.path().join("state/attach").join(format!("{worker}.sock"));
    let mut stream = UnixStream::connect(&sock).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let hello = br#"{"v":1,"purpose":"attach","cols":100,"rows":30,"xpixel":0,"ypixel":0,"takeover":true}"#;
    stream.write_all(&(hello.len() as u32).to_be_bytes()).unwrap();
    stream.write_all(&[0x01]).unwrap();
    stream.write_all(hello).unwrap();
    let (kind, payload) = read_frame(&mut stream);
    assert_eq!(kind, 0x81, "expected Welcome frame, got {kind:#x}: {}", String::from_utf8_lossy(&payload));
    let welcome: Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(welcome["pid"].as_u64(), Some(u64::from(worker)));
    drop(stream);

    // Attach with an agent creates the symlink; stopping removes it.
    let agent = d.path().join("bg-agent.sock");
    let mut p = clear_term_env(d.attach(worker))
        .env("TERM", "xterm-256color")
        .env("SSH_AUTH_SOCK", agent.to_str().unwrap())
        .pty(COLS, ROWS);
    p.wait_screen("attached to bg", |s| s.contains(READY));
    assert_eq!(std::fs::read_link(&link).unwrap(), agent);
    // Use Ctrl+Z so the detach does not depend on whether a first-run picker is open.
    p.send(&[0x1a]);
    assert_eq!(p.wait_exit_code(15), Some(0));

    let stop = d.run_bg(&["bg", "stop", &worker.to_string()]);
    assert!(stop.status.success(), "stderr={}", String::from_utf8_lossy(&stop.stderr));
    wait_until("agent link removed on stop", || std::fs::symlink_metadata(&link).is_err());
}

#[test]
fn pty_reattach_clipboard_follows_attached_tmux_and_ssh() {
    let Some(d) = Detachable::new("pty_reattach_clipboard_follows_attached_tmux_and_ssh") else { return };
    let fake_bin = d.path().join("fake-bin");
    std::fs::create_dir_all(&fake_bin).unwrap();
    let tmux_log = d.path().join("tmux.log");
    let copy_res = d.path().join("copy.json");
    let fake_tmux = fake_bin.join("tmux");
    let script = format!(
        r#"#!/bin/sh
printf 'TMUX=%s PANE=%s ARGS=%s\n' "${{TMUX:-}}" "${{TMUX_PANE:-}}" "$*" >> {log:?}
case "$1" in
  display-message) echo '$1' ;;
  show-environment) exit 0 ;;
  show-options)
    case "$*" in
      *set-clipboard*) echo 'on' ;;
      *allow-passthrough*) echo 'on' ;;
    esac
    ;;
  list-clients) printf '100\tfocused\t/dev/pts/1\n' ;;
  show-messages) printf 'Ms: (string) \\033]52;c;%%p1%%s\\007\n' ;;
  load-buffer) cat >/dev/null ;;
esac
exit 0
"#,
        log = tmux_log
    );
    std::fs::write(&fake_tmux, script).unwrap();
    std::fs::set_permissions(&fake_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path_env = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap_or_default());

    let plugin = format!(
        r#"return {{
    name = "clip-probe",
    inject = {{ "commands" }},
    apply = function(ctx)
        ctx.commands:register("copya", {{
            local_only = true,
            description = "copy payload A",
            run = function()
                local res = mare.clipboard.copy("FROM_A")
                local f = assert(io.open({copy_res:?}, "w"))
                f:write(mare.json.encode(res))
                f:close()
            end,
        }})
        ctx.commands:register("copyssh", {{
            local_only = true,
            description = "copy payload SSH",
            run = function()
                local res = mare.clipboard.copy("OUT_SSH")
                local f = assert(io.open({copy_res:?}, "w"))
                f:write(mare.json.encode(res))
                f:close()
            end,
        }})
        ctx.commands:register("copyb", {{
            local_only = true,
            description = "copy payload B",
            run = function()
                local res = mare.clipboard.copy("FROM_B")
                local f = assert(io.open({copy_res:?}, "w"))
                f:write(mare.json.encode(res))
                f:close()
            end,
        }})
    end,
}}"#
    );

    let run_copy = |p: &mut PtySession, cmd: &str, hint: &str| -> Value {
        let _ = std::fs::remove_file(&copy_res);
        send_slash(p, cmd, hint);
        p.wait_file(&copy_res)
    };

    // 1. Start inside tmux A.
    let mut p1 = clear_term_env(d.cmd())
        .faux(json!([{ "text": "OK" }]))
        .plugin("clip-probe", &plugin)
        .env("PATH", &path_env)
        .env("MARE_DETACHABLE", "1")
        .env("TERM", "tmux-256color")
        .env("TMUX", "/tmp/tmux-A/default,1,0")
        .env("TMUX_PANE", "%1")
        .pty(COLS, ROWS);
    p1.wait_screen("tmux A ready", |s| s.contains(READY));
    let worker = d.worker();
    let r1 = run_copy(&mut p1, "/copya", "copy payload A");
    assert_eq!(r1["ok"], true, "{r1}");
    assert_eq!(r1["method"], "tmux", "{r1}");
    let log1 = std::fs::read_to_string(&tmux_log).unwrap_or_default();
    assert!(log1.contains("TMUX=/tmp/tmux-A/default,1,0 PANE=%1"), "expected tmux A in log: {log1}");
    assert!(log1.contains("load-buffer"), "expected load-buffer in log: {log1}");
    send_detach(&mut p1);
    assert_eq!(p1.wait_exit_code(15), Some(0));

    // 2. Reattach outside tmux over SSH: OSC 52 on the terminal, nothing sent to fake tmux.
    let _ = std::fs::remove_file(&tmux_log);
    let mut p2 = clear_term_env(d.attach(worker))
        .env("PATH", &path_env)
        .env("TERM", "xterm-256color")
        .env("SSH_CONNECTION", "10.0.0.1 12345 10.0.0.2 22")
        .env("SSH_TTY", "/dev/pts/9")
        .pty(COLS, ROWS);
    p2.wait_screen("ssh attached", |s| s.contains(READY));
    let mark_ssh = p2.bytes().len();
    let r2 = run_copy(&mut p2, "/copyssh", "copy payload SSH");
    assert_eq!(r2["ok"], true, "{r2}");
    assert_eq!(r2["method"], "osc52", "{r2}");
    p2.wait_raw("OSC 52 on ssh terminal", |r| r.get(mark_ssh..).is_some_and(|s| contains_bytes(s, b"\x1b]52;c;")));
    let log2 = std::fs::read_to_string(&tmux_log).unwrap_or_default();
    assert!(log2.is_empty(), "outside tmux over SSH must not call tmux: {log2}");
    send_detach(&mut p2);
    assert_eq!(p2.wait_exit_code(15), Some(0));

    // 3. Reattach inside tmux B: fake tmux gets B's TMUX and TMUX_PANE (never A's).
    let _ = std::fs::remove_file(&tmux_log);
    let mut p3 = clear_term_env(d.attach(worker))
        .env("PATH", &path_env)
        .env("TERM", "tmux-256color")
        .env("TMUX", "/tmp/tmux-B/default,2,0")
        .env("TMUX_PANE", "%2")
        .env("SSH_CONNECTION", "10.0.0.1 12345 10.0.0.2 22")
        .pty(COLS, ROWS);
    p3.wait_screen("tmux B attached", |s| s.contains(READY));
    let r3 = run_copy(&mut p3, "/copyb", "copy payload B");
    assert_eq!(r3["ok"], true, "{r3}");
    assert_eq!(r3["method"], "tmux", "{r3}");
    let log3 = std::fs::read_to_string(&tmux_log).unwrap_or_default();
    assert!(log3.contains("TMUX=/tmp/tmux-B/default,2,0 PANE=%2"), "expected tmux B in log: {log3}");
    assert!(!log3.contains("tmux-A"), "must not talk to old tmux A: {log3}");
    assert!(log3.contains("load-buffer"), "expected load-buffer in log: {log3}");
    send_detach(&mut p3);
    assert_eq!(p3.wait_exit_code(15), Some(0));

    let stop = d.run_bg(&["bg", "stop", &worker.to_string()]);
    assert!(stop.status.success(), "stderr={}", String::from_utf8_lossy(&stop.stderr));
}
