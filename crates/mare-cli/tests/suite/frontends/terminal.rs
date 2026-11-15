//! Real process regressions for terminal.
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::*;

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn wait_theme_snapshot(p: &PtySession, result: &Path, what: &str, pred: impl Fn(&Value, &str) -> bool) -> Value {
    let end = Instant::now() + Duration::from_secs(WAIT_SECS);
    loop {
        let val = std::fs::read_to_string(result)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .unwrap_or(Value::Null);
        let txt = p.text();
        if pred(&val, &txt) {
            return val;
        }
        assert!(
            Instant::now() < end,
            "timed out waiting for {what}; snapshot={val}, output tail: {:?}",
            tail(&txt, 1000)
        );
        std::thread::sleep(Duration::from_millis(20)); // sleep-ok: poll until theme probe predicate matches
    }
}

const THEME_PROBE_LUA: &str = r##"
return {
  name = "theme-probe",
  inject = { "theme", "ui" },
  apply = function(ctx)
    local theme = ctx:inject("theme")
    theme:register({ name="aaa-preview", base="dark", palette={accent="#123456", green="#123456"} })
    ctx.ui:widget("code-sample", {order=-1000, render=function()
      return ui.Markdown("```rust\nfn theme_sample() {}\n```\n```diff\n+syntax addition\n```")
    end})
    local ended = 0
    local function snapshot()
      local value = theme:get()
      value.ended = ended
      assert(mare.fs.write(mare.env("THEME_PTY_RESULT"), mare.json.encode(value)))
    end
    ctx:on("theme/changed", snapshot)
    ctx:on("app/ready", snapshot)
    ctx:on("agent/end", function() ended = ended + 1; snapshot() end)
  end,
}
"##;

#[cfg(unix)]
#[test]
fn theme_pty_preview_cancel_and_persistence() {
    let home = tempfile::tempdir().unwrap();
    let result = home.path().join("theme.json");
    let script = json!([
        { "text": "```rust\nfn history_syntax() {}\n```\nseed complete" },
        { "text": "theme faux complete" }
    ]);

    let mut p = MareCmd::new()
        .home_dir(home.path())
        .arg("--no-session")
        .faux(script.clone())
        .plugin("theme-probe", THEME_PROBE_LUA)
        .env("COLORTERM", "truecolor")
        .env_remove("NO_COLOR")
        .env("THEME_PTY_RESULT", &result)
        .pty(100, 40);

    wait_theme_snapshot(&p, &result, "initial code render", |v, txt| {
        v["preference"] == "auto" && txt.contains("theme_sample")
    });

    p.send(b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\");
    let baseline = wait_theme_snapshot(&p, &result, "actual OSC11 light background", |v, _| {
        v["appearance"] == "light" && v["active"] == "light"
    });

    p.prompt("seed history", "committed syntax history", |s| s.contains("history_syntax"));
    wait_theme_snapshot(&p, &result, "agent end after seed", |v, _| v["ended"].as_u64().unwrap_or(0) >= 1);

    p.send(b"/theme");
    p.wait_screen("/theme", |s| s.contains("/theme"));
    p.send(b"\r");
    wait_theme_snapshot(&p, &result, "picker opened", |v, _| v["preview"] == "auto");

    let before_preview = p.bytes().len();
    p.send(b"\x1b[B");
    wait_theme_snapshot(&p, &result, "highlight preview", |v, _| v["preview"] == "aaa-preview");
    p.wait_raw("existing syntax history replayed", |raw| {
        raw.len() > before_preview
            && find_subslice(&raw[before_preview..], b"\x1b[3J").is_some()
            && find_subslice(&raw[before_preview..], b"history_syntax").is_some()
    });
    p.wait_text("preview actual RGB", |s| s.contains("38;2;18;52;86"));

    p.send(b"\x1b");
    let restored = wait_theme_snapshot(&p, &result, "escape restore", |v, _| {
        v["preview"].is_null() && v["active"] == baseline["active"]
    });
    assert_eq!(restored["preference"], "auto");

    p.send(b"/theme");
    p.wait_screen("/theme", |s| s.contains("/theme"));
    p.send(b"\r");
    wait_theme_snapshot(&p, &result, "picker reopened", |v, _| v["preview"] == "auto");
    p.send(b"\x1b[B");
    wait_theme_snapshot(&p, &result, "second preview", |v, _| v["preview"] == "aaa-preview");
    p.send(b"\r");
    wait_theme_snapshot(&p, &result, "confirmed saved selection", |v, _| {
        v["preview"].is_null() && v["preference"] == "aaa-preview"
    });

    p.prompt("check theme", "faux after selection", |s| s.contains("theme faux complete"));
    p.send(b"\x04");
    p.wait_exit(15);

    let _ = std::fs::remove_file(&result);
    let mut restarted = MareCmd::new()
        .home_dir(home.path())
        .no_init()
        .arg("--no-session")
        .env("COLORTERM", "truecolor")
        .env_remove("NO_COLOR")
        .env("THEME_PTY_RESULT", &result)
        .pty(100, 40);

    wait_theme_snapshot(&restarted, &result, "restart persisted theme", |v, _| {
        v["preference"] == "aaa-preview" && v["active"] == "aaa-preview"
    });
    restarted.send(b"\x04");
    restarted.wait_exit(15);
}

/// Kitty keyboard query-first with one pop, zero bytes while idle, hostile tool output filtered
/// (real PTY; SPEC §6.4.1, §6.5, §8.1).
#[cfg(unix)]
#[test]
fn terminal_kitty_idle_and_hostile_output_under_a_pty() {
    python_helper("pty_terminal.py");
}
