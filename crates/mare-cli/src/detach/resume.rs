//! Launcher-side `-c` / `-r X` reattach against live detachable workers before host startup.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use mare_store::index::{Kinds, Query};

use super::frame::Info;
use super::relay;
use crate::cli::Cli;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum MatchResult<'a> {
    None,
    One(&'a Info),
    Ambiguous(Vec<&'a Info>),
}

/// Fast path: avoid reading the index or connecting anywhere when `<state>/attach/` has no socket.
pub(super) fn has_socket_entry(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else { return false };
    entries.flatten().any(|e| {
        let p = e.path();
        p.extension().and_then(|ext| ext.to_str()) == Some("sock")
            && p.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<u32>().ok()).is_some()
    })
}

/// Query every socket in `dir`, pruning stale ones and skipping workers that disappear or time out.
fn query_live(dir: &Path) -> Vec<Info> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut sessions = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("sock") {
            continue;
        }
        let Some(pid) = path.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        match relay::query_socket(&path, pid) {
            Ok(Some(info)) => sessions.push(info),
            Ok(None) => {}
            Err(e) => {
                let _ = writeln!(io::stderr(), "mare: warning: {}", relay::format_query_error(pid, &e));
            }
        }
    }
    sessions.sort_by_key(|s| (s.started_at_ms, s.pid));
    sessions
}

fn canonical(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn label(info: &Info) -> String {
    info.name.as_deref().filter(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| info.pid.to_string())
}

/// Match `-r X` against live workers: exact `session_id`, then exact `name`, then unique
/// `session_id` prefix. Does not match by pid (`mare bg attach <pid>` handles that).
pub(super) fn match_resume_worker<'a>(sessions: &'a [Info], target: &str) -> MatchResult<'a> {
    let pick = |matches: Vec<&'a Info>| match matches.len() {
        0 => MatchResult::None,
        1 => MatchResult::One(matches[0]),
        _ => MatchResult::Ambiguous(matches),
    };
    let by_id: Vec<_> = sessions.iter().filter(|s| s.session_id.as_deref() == Some(target)).collect();
    if !by_id.is_empty() {
        return pick(by_id);
    }
    let by_name: Vec<_> = sessions.iter().filter(|s| s.name.as_deref() == Some(target)).collect();
    if !by_name.is_empty() {
        return pick(by_name);
    }
    let by_prefix: Vec<_> =
        sessions.iter().filter(|s| s.session_id.as_deref().is_some_and(|id| id.starts_with(target))).collect();
    pick(by_prefix)
}

/// Match `-c` against detached workers in `cwd`.
/// Returns `One` only when there is exactly one detached worker in `cwd` and, if the session
/// index reports a latest session in `cwd`, it is the same session the worker holds.
pub(super) fn match_continue_worker<'a>(
    sessions: &'a [Info],
    cwd: &Path,
    latest_indexed_session_id: Option<&str>,
) -> MatchResult<'a> {
    let want = canonical(cwd);
    let matches: Vec<_> =
        sessions.iter().filter(|s| !s.attached).filter(|s| canonical(Path::new(&s.cwd)) == want).collect();
    match matches.len() {
        0 => MatchResult::None,
        1 => {
            let worker = matches[0];
            if let Some(latest) = latest_indexed_session_id
                && worker.session_id.as_deref() != Some(latest)
            {
                return MatchResult::None;
            }
            MatchResult::One(worker)
        }
        _ => MatchResult::Ambiguous(matches),
    }
}

/// Options that a running worker cannot take over when attaching.
fn unapplicable_reasons(cli: &Cli, resume_worker: Option<&Info>) -> Vec<&'static str> {
    let Cli {
        prompt,
        model,
        agent,
        effort,
        tools,
        exclude_tools,
        add_dir,
        append_system_prompt,
        session_id,
        name,
        no_session,
        max_turns,
        timeout,
        permission,
        approval_policy,
        yolo,
        peer,
        web_listen,
        no_web_ui,
        set,
        strict_config,
        trust,
        no_trust,
        approve_mcps,
        clean,
        startuptime,
        profile_startup,
        no_alt_screen,
        cwd,
        // Handled before `unapplicable_reasons`: non-TUI modes (`resolve_mode`), subcommands /
        // `--bg` (`launch`), and session-selection flags (`try_attach`).
        print: _,
        mode: _,
        json: _,
        stream_deltas: _,
        output_schema: _,
        rpc: _,
        web: _,
        command: _,
        bg: _,
        continue_: _,
        resume: _,
        all: _,
        fork_session: _,
    } = cli;
    let mut out = Vec::new();
    if prompt.iter().any(|s| !s.is_empty()) {
        out.push("prompt");
    }
    if model.is_some() {
        out.push("--model");
    }
    if effort.is_some() {
        out.push("--effort");
    }
    if agent.is_some() {
        out.push("--agent");
    }
    if tools.is_some() {
        out.push("--tools");
    }
    if !exclude_tools.is_empty() {
        out.push("--exclude-tools");
    }
    if !add_dir.is_empty() {
        out.push("--add-dir");
    }
    if append_system_prompt.is_some() {
        out.push("--append-system-prompt");
    }
    if session_id.is_some() {
        out.push("--session-id");
    }
    if name.is_some() {
        out.push("--name");
    }
    if *no_session {
        out.push("--no-session");
    }
    if max_turns.is_some() {
        out.push("--max-turns");
    }
    if timeout.is_some() {
        out.push("--timeout");
    }
    if permission.is_some() {
        out.push("--permission");
    }
    if approval_policy.is_some() {
        out.push("--approval-policy");
    }
    if *yolo {
        out.push("--yolo");
    }
    if *peer {
        out.push("--peer");
    }
    if web_listen.is_some() {
        out.push("--web-listen");
    }
    if *no_web_ui {
        out.push("--no-web-ui");
    }
    if set.iter().any(|(k, _)| k != super::OPTION) {
        out.push("--set");
    }
    if *strict_config {
        out.push("--strict-config");
    }
    if *trust {
        out.push("--trust");
    }
    if *no_trust {
        out.push("--no-trust");
    }
    if *approve_mcps {
        out.push("--approve-mcps");
    }
    if *clean {
        out.push("--clean");
    }
    if *no_alt_screen {
        out.push("--no-alt-screen");
    }
    if startuptime.is_some() {
        out.push("--startuptime");
    }
    if *profile_startup {
        out.push("--profile-startup");
    }
    if let (Some(c), Some(w)) = (cwd, resume_worker) {
        let want = dunce::canonicalize(c).ok();
        let have = canonical(Path::new(&w.cwd));
        if want.as_deref() != Some(have.as_path()) {
            out.push("-C");
        }
    }
    out
}

fn is_negative_index(target: &str) -> bool {
    target.parse::<i64>().is_ok_and(|n| n < 0)
}

fn is_path_like(target: &str) -> bool {
    target.contains('/') || target.contains('\\') || target.ends_with(".jsonl") || target.ends_with(".jsonl.gz")
}

fn latest_tui_session_id(cwd: &Path) -> Option<String> {
    let q = Query {
        kinds: Kinds::Sessions,
        archived: Some(false),
        cwd: Some(mare_store::index::norm(cwd)),
        nonempty: true,
        origins: Some(vec!["tui".into(), String::new()]),
        limit: Some(20),
        ..Default::default()
    };
    mare_store::index::latest_session_id_readonly(&mare_shared::paths::sessions_dir(), &q)
}

fn report_multiple(context: &str, matches: &[&Info]) {
    let mut err = io::stderr();
    let names: Vec<String> = matches.iter().map(|s| format!("{} (pid {})", label(s), s.pid)).collect();
    let _ = writeln!(err, "mare: {context}: {}; use `mare bg attach <target>`", names.join(", "));
}

/// If a live detachable session matches `-c` or `-r X`, attach to it and return the relay exit code.
/// Returns `None` to continue with the normal startup path.
pub(super) fn try_attach(cli: &Cli) -> Option<i32> {
    let resume_target = cli.resume.as_deref().filter(|s| !s.is_empty());
    if !cli.continue_ && resume_target.is_none() {
        return None;
    }
    if cli.fork_session {
        return None;
    }
    if cli.continue_ && cli.all {
        return None;
    }
    if let Some(target) = resume_target
        && (is_negative_index(target) || is_path_like(target))
    {
        return None;
    }
    let dir = mare_shared::paths::attach_dir();
    if !has_socket_entry(&dir) {
        return None;
    }
    let sessions = query_live(&dir);
    if sessions.is_empty() {
        return None;
    }
    let (worker, is_resume) = if let Some(target) = resume_target {
        match match_resume_worker(&sessions, target) {
            MatchResult::One(w) => (w, true),
            MatchResult::Ambiguous(matches) => {
                report_multiple(&format!("{target:?} matches multiple background sessions"), &matches);
                return None;
            }
            MatchResult::None => return None,
        }
    } else {
        let cwd = match &cli.cwd {
            Some(c) => dunce::canonicalize(c).ok()?,
            None => std::env::current_dir().ok()?,
        };
        let cwd = canonical(&cwd);
        let matches: Vec<_> =
            sessions.iter().filter(|s| !s.attached).filter(|s| canonical(Path::new(&s.cwd)) == cwd).collect();
        if matches.len() > 1 {
            report_multiple("multiple detached sessions in this directory", &matches);
            return None;
        }
        if matches.is_empty() {
            return None;
        }
        let latest = latest_tui_session_id(&cwd);
        match match_continue_worker(&sessions, &cwd, latest.as_deref()) {
            MatchResult::One(w) => (w, false),
            MatchResult::Ambiguous(ms) => {
                report_multiple("multiple detached sessions in this directory", &ms);
                return None;
            }
            MatchResult::None => return None,
        }
    };
    let name = label(worker);
    if std::env::var(super::SELF_ENV).is_ok_and(|own| own == worker.pid.to_string()) {
        eprintln!("mare: cannot attach a session to itself");
        return None;
    }
    let reasons = unapplicable_reasons(cli, is_resume.then_some(worker));
    if !reasons.is_empty() {
        eprintln!(
            "mare: not attaching to background session {name}: {} cannot be applied to a running session",
            reasons.join(", ")
        );
        return None;
    }
    let sock = super::socket_path(worker.pid);
    let stream = match relay::connect_socket(&sock, worker.pid) {
        Ok(stream) => stream,
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
            // The worker just exited between `query` and `connect`; fall back to normal startup.
            return None;
        }
        Err(e) => {
            eprintln!("mare: cannot attach to background session {name}: {e}");
            return None;
        }
    };
    eprintln!("attaching to {name}");
    Some(relay::run(stream, worker.pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(pid: u32, name: Option<&str>, cwd: &str, session_id: Option<&str>, attached: bool) -> Info {
        Info {
            name: name.map(str::to_string),
            pid,
            cwd: cwd.to_string(),
            session_id: session_id.map(str::to_string),
            title: None,
            status: "idle".into(),
            attached,
            started_at_ms: 0,
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }

    #[test]
    fn has_socket_entry_ignores_non_socket_and_non_pid_files() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!has_socket_entry(&dir.path().join("missing")));
        assert!(!has_socket_entry(dir.path()));
        std::fs::write(dir.path().join("not-a-pid.sock"), "").unwrap();
        std::fs::write(dir.path().join("123.json"), "").unwrap();
        assert!(!has_socket_entry(dir.path()));
        std::fs::write(dir.path().join("123.sock"), "").unwrap();
        assert!(has_socket_entry(dir.path()));
    }

    #[test]
    fn match_resume_worker_matches_id_name_and_unique_prefix_only() {
        let sessions = vec![
            info(111, Some("alpha"), "/a", Some("sess-aaaa-1111"), false),
            info(222, Some("dup"), "/b", Some("sess-bbbb-2222"), true),
            info(333, Some("dup"), "/c", Some("sess-bbbb-3333"), false),
        ];
        assert_eq!(match_resume_worker(&sessions, "111"), MatchResult::None);
        assert_eq!(match_resume_worker(&sessions, "sess-aaaa-1111"), MatchResult::One(&sessions[0]));
        assert_eq!(match_resume_worker(&sessions, "alpha"), MatchResult::One(&sessions[0]));
        assert_eq!(match_resume_worker(&sessions, "sess-a"), MatchResult::One(&sessions[0]));
        assert_eq!(match_resume_worker(&sessions, "sess-bbbb-2"), MatchResult::One(&sessions[1]));
        assert_eq!(match_resume_worker(&sessions, "dup"), MatchResult::Ambiguous(vec![&sessions[1], &sessions[2]]));
        assert_eq!(
            match_resume_worker(&sessions, "sess-bbbb"),
            MatchResult::Ambiguous(vec![&sessions[1], &sessions[2]])
        );
        assert_eq!(match_resume_worker(&sessions, "missing"), MatchResult::None);
    }

    #[test]
    fn match_continue_worker_respects_cwd_detached_count_and_latest_index() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let a = dir_a.path().to_string_lossy().into_owned();
        let b = dir_b.path().to_string_lossy().into_owned();

        let one = vec![info(10, Some("a"), &a, Some("s1"), false), info(20, Some("b"), &a, Some("s2"), true)];
        assert_eq!(match_continue_worker(&one, dir_a.path(), Some("s1")), MatchResult::One(&one[0]));
        assert_eq!(match_continue_worker(&one, dir_a.path(), None), MatchResult::One(&one[0]));
        assert_eq!(match_continue_worker(&one, dir_a.path(), Some("s-newer")), MatchResult::None);
        assert_eq!(match_continue_worker(&one, dir_b.path(), None), MatchResult::None);

        let attached_only = vec![info(20, Some("b"), &a, Some("s2"), true)];
        assert_eq!(match_continue_worker(&attached_only, dir_a.path(), Some("s2")), MatchResult::None);

        let two = vec![info(10, Some("a"), &a, Some("s1"), false), info(30, Some("c"), &a, Some("s3"), false)];
        assert_eq!(
            match_continue_worker(&two, dir_a.path(), Some("s1")),
            MatchResult::Ambiguous(vec![&two[0], &two[1]])
        );

        let other = vec![info(40, Some("d"), &b, Some("s4"), false)];
        assert_eq!(match_continue_worker(&other, dir_a.path(), Some("s4")), MatchResult::None);
    }

    #[test]
    fn unapplicable_reasons_lists_flags_and_allows_matching_cwd_and_detachable_set() {
        use clap::Parser;
        let parse = |args: &[&str]| Cli::try_parse_from(args).unwrap();
        let w = info(1, Some("x"), env!("CARGO_MANIFEST_DIR"), Some("s1"), false);

        assert!(unapplicable_reasons(&parse(&["mare", "-c"]), None).is_empty());
        assert!(unapplicable_reasons(&parse(&["mare", "-c", "--set", "detachable=true"]), None).is_empty());
        assert!(unapplicable_reasons(&parse(&["mare", "-c", "-C", env!("CARGO_MANIFEST_DIR")]), None).is_empty());
        assert!(
            unapplicable_reasons(&parse(&["mare", "-r", "x", "-C", env!("CARGO_MANIFEST_DIR")]), Some(&w)).is_empty()
        );

        let r = unapplicable_reasons(
            &parse(&["mare", "-r", "x", "--model", "m", "--set", "foo=1", "-C", "/", "hello"]),
            Some(&w),
        );
        assert_eq!(r, vec!["prompt", "--model", "--set", "-C"]);

        assert_eq!(unapplicable_reasons(&parse(&["mare", "-c", "--peer"]), None), vec!["--peer"]);
        assert_eq!(
            unapplicable_reasons(
                &parse(&["mare", "-c", "--timeout", "10s", "--web-listen", "127.0.0.1:0", "--no-web-ui"]),
                None,
            ),
            vec!["--timeout", "--web-listen", "--no-web-ui"]
        );
    }
}
