//! M4 event-registry sync checks (SPEC.md:872, 5.8.3):
//! - Every literal kernel/bus emit site in Lua (`crates/mare-plugin/preset/**`) and Rust
//!   (`crates/*/src/**`) must be declared in `protocol_events!` (or listed in the shrinking
//!   in-process `INTERNAL_EMITTED_EVENTS` inventory until ServiceContract `events` lands).
//! - Every `protocol_events!` declaration must have at least one scanned emit site (or a
//!   `host_emitted` Rust site verified on disk), except `PENDING_REMOVAL_API24`.
//! - Dynamic emit sites are enumerated explicitly with reasons.
//! - Generated `docs/{en,ja,zh}/reference/events.md` documents every registered public event.

use mare_protocol::event_registry::PROTOCOL_EVENTS;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap().to_path_buf()
}

fn walk_files(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            walk_files(&path, ext, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some(ext) {
            out.push(path);
        }
    }
}

fn read_first_arg(bytes: &[u8], open_paren: usize) -> Option<String> {
    let mut i = open_paren + 1;
    let len = bytes.len();
    while i < len && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let start = i;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut in_quote: Option<u8> = None;
    let mut escaped = false;
    while i < len {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => in_quote = Some(b),
            b'(' => paren += 1,
            b')' => {
                if paren == 0 && bracket == 0 && brace == 0 {
                    break;
                }
                paren = paren.saturating_sub(1);
            }
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b',' if paren == 0 && bracket == 0 && brace == 0 => break,
            _ => {}
        }
        i += 1;
    }
    String::from_utf8(bytes[start..i].to_vec()).ok().map(|s| s.trim().to_string())
}

fn parse_string_literal(arg: &str, allow_single_quote: bool) -> Option<String> {
    let bytes = arg.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    let q = bytes[0];
    if !(q == b'"' || (allow_single_quote && q == b'\'')) || bytes[bytes.len() - 1] != q {
        return None;
    }
    let mut i = 1;
    let mut out = String::new();
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' {
            if i + 2 >= bytes.len() {
                return None;
            }
            out.push(bytes[i + 1] as char);
            i += 2;
            continue;
        }
        if bytes[i] == q {
            // Quote closed early (e.g. `"agent/" .. rec.kind`), so not a pure literal.
            return None;
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    Some(out)
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[derive(Default)]
struct ScanResult {
    literals: BTreeMap<String, BTreeSet<String>>,
    dynamic: Vec<(String, String)>,
}

fn scan_lua_bus_sites(root: &Path, out: &mut ScanResult) {
    let preset = root.join("crates/mare-plugin/preset");
    let mut files = Vec::new();
    walk_files(&preset, "lua", &mut files);
    files.sort();
    let methods = ["emit_checked", "emit", "bail", "waterfall_checked", "waterfall"];
    for file in files {
        let rel = file.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
        if rel.contains("/tests/") {
            continue;
        }
        let text = std::fs::read_to_string(&file).unwrap();
        let bytes = text.as_bytes();
        let mut idx = 0;
        while let Some(pos) = text[idx..].find("ctx.bus") {
            let abs = idx + pos;
            idx = abs + "ctx.bus".len();
            // Skip Lua line comments.
            let line_start = text[..abs].rfind('\n').map_or(0, |p| p + 1);
            if text[line_start..abs].contains("--") {
                continue;
            }
            let mut p = idx;
            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                p += 1;
            }
            if p >= bytes.len() || bytes[p] != b':' {
                continue;
            }
            p += 1;
            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                p += 1;
            }
            let Some(method) = methods
                .iter()
                .find(|m| text[p..].starts_with(**m) && bytes.get(p + m.len()).is_none_or(|&b| !is_ident_char(b)))
            else {
                continue;
            };
            p += method.len();
            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                p += 1;
            }
            if p >= bytes.len() || bytes[p] != b'(' {
                continue;
            }
            let Some(arg) = read_first_arg(bytes, p) else { continue };
            if let Some(name) = parse_string_literal(&arg, true) {
                out.literals.entry(name).or_default().insert(rel.clone());
            } else {
                out.dynamic.push((rel.clone(), format!("ctx.bus:{method}({arg})")));
            }
        }
    }
}

fn scan_rust_emit_sites(root: &Path, out: &mut ScanResult) {
    let crates_dir = root.join("crates");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&crates_dir).unwrap() {
        let src = entry.unwrap().path().join("src");
        if src.is_dir() {
            walk_files(&src, "rs", &mut files);
        }
    }
    files.sort();
    let methods = ["emit_json", "emit_checked", "emit", "bail", "waterfall_checked", "waterfall"];
    for file in files {
        let rel = file.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
        if rel.ends_with("_tests.rs")
            || rel.ends_with("/testkit.rs")
            || rel.contains("/markdown/")
            || rel.ends_with("crates/mare-shared/src/ansi.rs")
        {
            continue;
        }
        let full = std::fs::read_to_string(&file).unwrap();
        let text = match full.find("#[cfg(test)]") {
            Some(cut) => &full[..cut],
            None => full.as_str(),
        };
        let bytes = text.as_bytes();
        for method in methods {
            let needle = format!(".{method}");
            let mut idx = 0;
            while let Some(pos) = text[idx..].find(&needle) {
                let abs = idx + pos;
                idx = abs + needle.len();
                let mut p = idx;
                if bytes.get(p).is_some_and(|&b| is_ident_char(b)) {
                    continue;
                }
                while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                    p += 1;
                }
                if bytes.get(p) != Some(&b'(') {
                    continue;
                }
                // Check receiver before `.` to skip non-event helpers or string methods if any.
                let mut r_end = abs;
                while r_end > 0 && bytes[r_end - 1].is_ascii_whitespace() {
                    r_end -= 1;
                }
                if r_end == 0 {
                    continue;
                }
                // Skip string comments `//` on same line.
                let line_start = text[..abs].rfind('\n').map_or(0, |k| k + 1);
                if text[line_start..abs].trim_start().starts_with("//") {
                    continue;
                }
                let Some(arg) = read_first_arg(bytes, p) else { continue };
                if let Some(name) = parse_string_literal(&arg, false) {
                    out.literals.entry(name).or_default().insert(rel.clone());
                } else {
                    out.dynamic.push((rel.clone(), format!(".{method}({arg})")));
                }
            }
        }
    }
}

/// Non-public internal events currently emitted in-process before M4 moves them to
/// `ServiceContract.events`. New emit sites must NOT be added casually; register public events in
/// `crates/mare-protocol/src/event_registry.rs` (`protocol_events!`).
const INTERNAL_EMITTED_EVENTS: &[&str] = &[
    "agent/activity-changed",
    "agent/approval-queue",
    "agent/child-approval",
    "agent/commit",
    "agent/messages-replaced",
    "agent/persist",
    "agent/queue",
    "agent/request-resumed",
    "agent/settled",
    "agent/step-committed",
    "agent/tool-state",
    "agent/turn-stopping",
    "app/exit_requested",
    "app/ready",
    "app/shutdown",
    "changes/rewound",
    "compact/approaching",
    "compact/before",
    "compact/idle",
    "compact/summary-error",
    "context/report",
    "context/system",
    "context/transform",
    "copy/done",
    "copy/request",
    "doctor",
    "fs/changes-inexact",
    "fs/observed",
    "input/queue-cancel",
    "input/submit",
    "input/transform",
    "jobs/internal-changed",
    "kernel/error",
    "kernel/reloaded",
    "key/interrupt",
    "llm/crash-limit",
    "llm/fallback",
    "llm/login",
    "llm/logout",
    "llm/model-changed",
    "llm/model-changing",
    "llm/params-adjusted",
    "llm/params-changed",
    "llm/providers-changed",
    "llm/rate-limits",
    "llm/usage",
    "login/cli",
    "mcp/changed",
    "mcp/cli",
    "mcp/codemode",
    "mcp/error",
    "mcp/loaded",
    "mcp/ready",
    "net/approval-result",
    "option/apply",
    "option/changed",
    "option/current",
    "output/backends-changed",
    "peer/held",
    "peer/message",
    "peer/rejected",
    "peer/released",
    "permission/parse",
    "pipeline/approval-decided",
    "pipeline/approval-reviewed",
    "pipeline/tool-dispatching",
    "pkg/done",
    "pkg/extra",
    "profile/tools-changed",
    "projection/changed",
    "provider/request",
    "provider/transport",
    "query/changed",
    "reload/done",
    "repeat-guard/reminder",
    "request/build",
    "request/prepare",
    "review/done",
    "sandbox/changed",
    "session/damaged",
    "session/loaded",
    "session/named",
    "session/new",
    "session/retry",
    "session/start",
    "session/switch-complete",
    "session/transition-committed",
    "session/transition-failed",
    "session/transition-finished",
    "status/exit",
    "status/session",
    "theme/changed",
    "theme/palette",
    "tool/after",
    "tool/authorized",
    "tool/program-result",
    "tool/snapshot-void",
    "tools/executors-changed",
    "trust/changed",
    "trust/resolve",
    "ui/background",
    "ui/caps",
    "ui/caps-changed",
    "ui/card",
    "ui/commit:after",
    "ui/commit:before",
    "ui/external_output",
    "ui/presentation-render-done",
    "ui/presenter-changed",
    "ui/ready",
    "ui/reflow",
    "ui/resize",
    "ui/resume",
    "update-check/available",
    "working-directory/change",
    "workspace/changed",
];

/// Empty realtime stub events kept on `main@773488e5` until `api-24-realtime-removal` merges.
const PENDING_REMOVAL_API24: &[&str] =
    &["realtime/started", "realtime/audio-delta", "realtime/transcript-delta", "realtime/error", "realtime/closed"];

/// Dynamic emit calls where the event name is computed at runtime rather than a literal.
const DYNAMIC_EMIT_SITES: &[(&str, &str, &str)] = &[
    (
        "crates/mare-plugin/preset/plugins/lua/agent/persist.lua",
        "ctx.bus:bail(\"agent/\" .. rec.kind)",
        "internal persistence dispatch across record kinds request, request-end, request-aborted, run-end",
    ),
    (
        "crates/mare-kernel/src/dispatch/events.rs",
        ".emit(event)",
        "Kernel::emit_json forwards dynamic event name to kernel emit",
    ),
    (
        "crates/mare-kernel/src/dispatch/events.rs",
        ".bail(event)",
        "Kernel::bail_json forwards dynamic event name to kernel bail",
    ),
    (
        "crates/mare-kernel/src/plugins/prims.rs",
        ".emit(event)",
        "ctx.bus native dispatch primitive forwards caller event name",
    ),
    (
        "crates/mare-kernel/src/plugins/prims.rs",
        ".emit_checked(event)",
        "ctx.bus native dispatch primitive forwards caller event name",
    ),
    (
        "crates/mare-kernel/src/plugins/prims.rs",
        ".bail(event)",
        "ctx.bus native dispatch primitive forwards caller event name",
    ),
    (
        "crates/mare-kernel/src/plugins/prims.rs",
        ".waterfall(event)",
        "ctx.bus native dispatch primitive forwards caller event name",
    ),
    (
        "crates/mare-kernel/src/plugins/prims.rs",
        ".waterfall_checked(event)",
        "ctx.bus native dispatch primitive forwards caller event name",
    ),
    ("crates/mare-host/src/frontend.rs", ".bail(event)", "Host::frontend dispatches internal frontend/* events"),
    ("crates/mare-host/src/frontend.rs", ".emit_json(event)", "Host::emit_json forwards dynamic event name to kernel"),
    (
        "crates/mare-host/src/ui_wait.rs",
        ".emit(&event)",
        "ui_wait forwards internal dialog response events (ui/select, ui/confirm, etc.)",
    ),
    ("crates/mare-cli/src/app/mod.rs", ".emit_json(event)", "App::emit wrapper dispatches internal TUI events"),
    (
        "crates/mare-cli/src/app/input/keymap.rs",
        ".emit_json(&event)",
        "TUI keymap action dispatches bound internal action event names",
    ),
    (
        "crates/mare-cli/src/app/input/keys.rs",
        ".emit(event)",
        "TUI editor scrolls dispatch internal input/scroll-* action names",
    ),
    (
        "crates/mare-cli/src/app/input/submit.rs",
        ".emit(event)",
        "TUI submit dispatches internal input/submit or input/steer",
    ),
];

#[test]
fn event_registry_emitters_match_declarations() {
    let root = repo_root();
    let mut scan = ScanResult::default();
    scan_lua_bus_sites(&root, &mut scan);
    scan_rust_emit_sites(&root, &mut scan);

    let registry_names: BTreeSet<&str> = PROTOCOL_EVENTS.iter().map(|d| d.name).collect();
    let internal_names: BTreeSet<&str> = INTERNAL_EMITTED_EVENTS.iter().copied().collect();
    assert_eq!(
        internal_names.len(),
        INTERNAL_EMITTED_EVENTS.len(),
        "INTERNAL_EMITTED_EVENTS contains duplicate entries"
    );

    let overlap: Vec<&str> = registry_names.intersection(&internal_names).copied().collect();
    assert!(overlap.is_empty(), "events in both protocol_events! and INTERNAL_EMITTED_EVENTS: {overlap:?}");

    // Check (a): every emitted literal event must be declared in protocol_events! (or explicitly internal).
    let mut undeclared = Vec::new();
    for (name, sites) in &scan.literals {
        if !registry_names.contains(name.as_str()) && !internal_names.contains(name.as_str()) {
            undeclared.push((name.clone(), sites.iter().cloned().collect::<Vec<_>>()));
        }
    }
    assert!(
        undeclared.is_empty(),
        "emitted event(s) neither declared in protocol_events! nor listed in INTERNAL_EMITTED_EVENTS: {undeclared:?}"
    );

    // Keep INTERNAL_EMITTED_EVENTS free of stale names that no longer have any emit site.
    let stale_internal: Vec<&str> =
        internal_names.iter().copied().filter(|name| !scan.literals.contains_key(*name)).collect();
    assert!(
        stale_internal.is_empty(),
        "INTERNAL_EMITTED_EVENTS has stale name(s) with no emit site: {stale_internal:?}"
    );

    // Check (b): every declaration in protocol_events! must have at least one emit site, a verified
    // host_emitted site, or an explicit pending-removal entry.
    let pending: BTreeSet<&str> = PENDING_REMOVAL_API24.iter().copied().collect();
    let mut unemitted = Vec::new();
    for def in PROTOCOL_EVENTS {
        let emitted_sites = scan.literals.get(def.name);
        if let Some(host_site) = def.host_emitted {
            assert!(
                emitted_sites.is_some_and(|sites| sites.contains(host_site)),
                "host_emitted site `{host_site}` for `{}` does not contain a literal emit for it (found: {:?})",
                def.name,
                emitted_sites
            );
            continue;
        }
        if pending.contains(def.name) {
            assert!(
                emitted_sites.is_none(),
                "PENDING_REMOVAL_API24 event `{}` now has emit site(s) {emitted_sites:?}; remove it from PENDING_REMOVAL_API24",
                def.name
            );
            continue;
        }
        if emitted_sites.is_none() {
            unemitted.push(def.name);
        }
    }
    assert!(
        unemitted.is_empty(),
        "declared event(s) in protocol_events! have no emit site and no host_emitted annotation: {unemitted:?}"
    );

    // Every dynamic emit site must be accounted for with a reason.
    let mut unmatched_dynamic = Vec::new();
    for (file, call) in &scan.dynamic {
        let matched = DYNAMIC_EMIT_SITES.iter().any(|(f, pat, _reason)| f == file && call == pat);
        if !matched {
            unmatched_dynamic.push((file.clone(), call.clone()));
        }
    }
    assert!(
        unmatched_dynamic.is_empty(),
        "undocumented dynamic emit site(s) found (document in DYNAMIC_EMIT_SITES or emit a literal): {unmatched_dynamic:?}"
    );
    for (expected_file, expected_pat, _reason) in DYNAMIC_EMIT_SITES {
        assert!(
            scan.dynamic.iter().any(|(f, call)| f == expected_file && call == expected_pat),
            "stale DYNAMIC_EMIT_SITES entry: ({expected_file}, {expected_pat})"
        );
    }
}

#[test]
fn event_registry_docs_cover_every_declared_event() {
    let root = repo_root();
    for lang in ["en", "ja", "zh"] {
        let events_doc = root.join(format!("docs/{lang}/reference/events.md"));
        let text = std::fs::read_to_string(&events_doc)
            .unwrap_or_else(|e| panic!("missing generated {}: {e}", events_doc.display()));
        for def in PROTOCOL_EVENTS {
            assert!(
                text.contains(&format!("### `{}`", def.name)),
                "{} is missing heading for `{}`",
                events_doc.display(),
                def.name
            );
        }
        for page in [
            root.join(format!("docs/{lang}/integrate/json-stream.md")),
            root.join(format!("docs/{lang}/extend/services-and-events.md")),
        ] {
            let content = std::fs::read_to_string(&page).unwrap();
            assert!(
                content.contains("../reference/events.md"),
                "{} must link to ../reference/events.md",
                page.display()
            );
        }
    }
}
