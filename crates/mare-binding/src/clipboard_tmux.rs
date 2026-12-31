//! Tmux clipboard helpers (SSH state lookup, client selection, passthrough check, load-buffer).
//!
//! Reads `TMUX_PANE` through [`mare_shared::term_env::var`], and every `tmux` subprocess spawned
//! via [`super::command_output_with_timeout`] / [`super::pipe_to`] receives the attached client's
//! `TMUX` and `TMUX_PANE`.

use std::time::Duration;

use super::{SUBPROCESS_TIMEOUT, TMUX_LOOKUP_TIMEOUT, command_output_with_timeout, pipe_to};

fn tmux_output(args: &[&str]) -> Result<String, String> {
    command_output_with_timeout("tmux", args, SUBPROCESS_TIMEOUT)
}

/// Resolve the tmux session ID for the current pane (bounded).
fn current_tmux_session(timeout: Duration) -> Result<String, String> {
    let pane = mare_shared::term_env::var("TMUX_PANE").filter(|v| !v.is_empty());
    let out = match pane.as_deref() {
        Some(pane) => {
            command_output_with_timeout("tmux", &["display-message", "-p", "-t", pane, "#{session_id}"], timeout)?
        }
        None => command_output_with_timeout("tmux", &["display-message", "-p", "#{session_id}"], timeout)?,
    };
    let session = out.trim();
    if session.is_empty() {
        return Err("tmux returned empty session id".into());
    }
    Ok(session.to_string())
}

/// Interpret `tmux show-environment` output for SSH attachment state.
///
/// Tmux updates its session environment (`update-environment`) when a client attaches or
/// reattaches, whereas the pane process's own environment stays frozen from spawn time.
/// - Any non-empty `SSH_CONNECTION`, `SSH_TTY`, or `SSH_CLIENT` entry means an SSH client attached.
/// - Explicit removal (`-SSH_CONNECTION`, `-SSH_TTY`, `-SSH_CLIENT`, or empty value) with no active
///   SSH entry means a non-SSH client attached.
/// - When tmux does not report any SSH keys, fall back to the pane's environment.
pub(super) fn parse_tmux_ssh_env(output: &str, pane_ssh: bool) -> bool {
    const SSH_KEYS: &[&str] = &["SSH_CONNECTION", "SSH_TTY", "SSH_CLIENT"];
    let mut saw_cleared = false;
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if let Some(removed) = line.strip_prefix('-') {
            if SSH_KEYS.contains(&removed) {
                saw_cleared = true;
            }
            continue;
        }
        if let Some((key, val)) = line.split_once('=')
            && SSH_KEYS.contains(&key)
        {
            if !val.is_empty() {
                return true;
            }
            saw_cleared = true;
        }
    }
    if saw_cleared { false } else { pane_ssh }
}

/// Bounded lookup of live SSH attachment state in the current tmux session.
pub(super) fn detect_tmux_ssh(pane_ssh: bool, timeout: Duration) -> bool {
    let env_out = match current_tmux_session(timeout) {
        Ok(session) => command_output_with_timeout("tmux", &["show-environment", "-t", &session], timeout),
        Err(_) => command_output_with_timeout("tmux", &["show-environment"], timeout),
    };
    match env_out {
        Ok(out) => parse_tmux_ssh_env(&out, pane_ssh),
        Err(_) => pane_ssh,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TmuxClient {
    activity: u64,
    focused: bool,
    name: String,
}

/// Parse `tmux list-clients -t <session> -F "#{client_activity}\t#{client_flags}\t#{client_name}"`
/// and deterministically select the target client:
/// 1. Single attached client → target that client.
/// 2. Multiple clients with a uniquely focused client → target that focused client.
/// 3. Multiple clients with a strictly most recently active candidate → target that client.
/// 4. Tie among multiple candidates → return a deterministic ambiguity error so callers fall back
///    to OSC 52 rather than guessing an arbitrary client.
pub(super) fn select_tmux_client(list_clients_output: &str) -> Result<String, String> {
    let clients: Vec<TmuxClient> = list_clients_output
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let activity = parts.next()?.trim().parse::<u64>().ok()?;
            let flags = parts.next()?.trim();
            let name = parts.next()?.trim();
            if name.is_empty() {
                return None;
            }
            let focused = flags.split(',').any(|flag| flag.trim() == "focused");
            Some(TmuxClient { activity, focused, name: name.to_string() })
        })
        .collect();

    if clients.is_empty() {
        return Err("tmux clipboard forwarding is unavailable: no attached client".into());
    }
    if clients.len() == 1 {
        return Ok(clients[0].name.clone());
    }

    let focused: Vec<&TmuxClient> = clients.iter().filter(|c| c.focused).collect();
    if focused.len() == 1 {
        return Ok(focused[0].name.clone());
    }

    let candidates: Vec<&TmuxClient> = if focused.len() > 1 { focused } else { clients.iter().collect() };
    let max_activity = candidates.iter().map(|c| c.activity).max().unwrap_or(0);
    let mut top: Vec<&str> =
        candidates.iter().filter(|c| c.activity == max_activity).map(|c| c.name.as_str()).collect();
    if top.len() == 1 {
        return Ok(top[0].to_string());
    }
    top.sort_unstable();
    Err(format!("tmux clipboard target is ambiguous across multiple attached clients ({})", top.join(", ")))
}

fn tmux_client_has_ms(show_messages_output: &str) -> bool {
    show_messages_output.lines().any(|line| {
        !line.contains("Ms: [missing]")
            && line.split_once("Ms: (string) ").is_some_and(|(_, seq)| !seq.trim().is_empty())
    })
}

/// Resolve and verify the target tmux client for clipboard forwarding (`set-clipboard` enabled,
/// unambiguous attached client in the current session, and `Ms` capability present).
pub fn tmux_clipboard_target(
    set_clipboard: Result<String, String>,
    list_clients: impl FnOnce() -> Result<String, String>,
    client_info: impl FnOnce(&str) -> Result<String, String>,
) -> Result<String, String> {
    if set_clipboard?.trim() == "off" {
        return Err("tmux clipboard forwarding is disabled (set -g set-clipboard on)".into());
    }
    let client = select_tmux_client(&list_clients()?)?;
    let info = client_info(&client)?;
    if !tmux_client_has_ms(&info) {
        return Err("tmux clipboard forwarding is unavailable: missing Ms capability".into());
    }
    Ok(client)
}

pub(super) fn parse_tmux_allow_passthrough(output: Result<String, String>) -> Result<(), String> {
    match output {
        Ok(val) => match val.trim() {
            "on" | "all" => Ok(()),
            "off" => Err("tmux allow-passthrough is disabled (set -g allow-passthrough on)".into()),
            "" => Err("tmux allow-passthrough check returned empty output".into()),
            other => Err(format!("tmux allow-passthrough is {other:?} (set -g allow-passthrough on)")),
        },
        // Pre-3.3 tmux has no `allow-passthrough` option and forwards `DCS tmux;` unconditionally.
        Err(err)
            if (err.contains("invalid option:") || err.contains("unknown option:"))
                && err.contains("allow-passthrough") =>
        {
            Ok(())
        }
        Err(err) => Err(format!("tmux allow-passthrough check failed ({err})")),
    }
}

/// Check whether tmux allows `DCS tmux;` passthrough for the current pane (`on` or `all`).
pub(super) fn tmux_passthrough_ready() -> Result<(), String> {
    let pane = mare_shared::term_env::var("TMUX_PANE").filter(|v| !v.is_empty());
    let out = match pane.as_deref() {
        Some(pane) => command_output_with_timeout(
            "tmux",
            &["show-options", "-Apv", "-t", pane, "allow-passthrough"],
            TMUX_LOOKUP_TIMEOUT,
        ),
        None => {
            command_output_with_timeout("tmux", &["show-options", "-Apv", "allow-passthrough"], TMUX_LOOKUP_TIMEOUT)
        }
    };
    parse_tmux_allow_passthrough(out)
}

/// `tmux load-buffer -w -t <client> -`: a tmux paste buffer plus the resolved attached client's
/// outer terminal clipboard.
pub fn tmux_copy(text: &str) -> Result<(), String> {
    let client = tmux_clipboard_target(
        tmux_output(&["show-options", "-gv", "set-clipboard"]),
        || {
            let session = current_tmux_session(TMUX_LOOKUP_TIMEOUT)?;
            command_output_with_timeout(
                "tmux",
                &["list-clients", "-t", &session, "-F", "#{client_activity}\t#{client_flags}\t#{client_name}"],
                TMUX_LOOKUP_TIMEOUT,
            )
        },
        |client| command_output_with_timeout("tmux", &["show-messages", "-T", "-t", client], TMUX_LOOKUP_TIMEOUT),
    )?;
    pipe_to("tmux", &["load-buffer", "-w", "-t", &client, "-"], text)
}
