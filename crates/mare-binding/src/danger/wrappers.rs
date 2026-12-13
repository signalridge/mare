//! Command-wrapper unwrapping and option scanning for dangerous-command analysis and
//! permission rule parsing.

use super::{MAX_DEPTH, base, extract_bash_c_script, script_operand};

/// Well-precedented execution wrappers shared by dangerous-command analysis and `shell_parse`.
pub(crate) const WRAPPER_NAMES: &[&str] = &[
    "sudo", "doas", "env", "command", "builtin", "exec", "nohup", "nice", "timeout", "xargs", "time", "stdbuf",
    "chronic", "busybox", "su", "chroot", "setsid", "ionice", "watch", "flock", "strace", "ltrace", "nsenter",
    "unshare", "taskset", "rlwrap",
];

pub(crate) fn is_wrapper(cmd: &str) -> bool {
    WRAPPER_NAMES.contains(&cmd)
}

/// Metadata exposed via `mare.text.shell_parse` for each segment's unwrapped inner command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnwrapInfo {
    pub argv: Vec<String>,
    /// 1-based index of the unwrapped executable in the segment's original `argv` (or `1` when
    /// wrapper rewriting like `env -S` / `su -c` replaced `argv`).
    pub command_index: usize,
    pub command_name: Option<String>,
    /// Whether `argv[1]` began with a recognized execution wrapper (including `command -v`).
    pub wrapped: bool,
    pub uncertain: bool,
}

struct UnwrapDiagnostics {
    saw_env_split: bool,
    parse_problem: Option<&'static str>,
}

pub(super) enum WrappedTarget<'a> {
    Exec(&'a [String]),
    ExecOwned(Vec<String>),
    ShellScript(String),
    None,
}

enum NormalizedTarget<'a> {
    Slice(&'a [String]),
    Owned(Vec<String>),
    Shell(String),
    Done,
}

fn normalize_wrapped<'a>(name: &str, args: &'a [String]) -> NormalizedTarget<'a> {
    match analyze_wrapper(name, args) {
        WrappedTarget::Exec(slice) => NormalizedTarget::Slice(slice),
        WrappedTarget::ExecOwned(vec) => NormalizedTarget::Owned(vec),
        WrappedTarget::ShellScript(script) => NormalizedTarget::Shell(script),
        WrappedTarget::None => NormalizedTarget::Done,
    }
}

/// Peel known command wrappers for conservative deny/prompt matching. Never use this for allow rules.
pub fn unwrap_argv(argv: &[String]) -> Vec<String> {
    unwrap_core(argv).0.argv
}

/// Unwrap command wrappers and report the inner command position, normalized name, whether a
/// wrapper was seen, and whether unwrapping was uncertain.
pub fn unwrap_info(argv: &[String]) -> UnwrapInfo {
    unwrap_core(argv).0
}

pub(crate) fn env_has_split_string(argv: &[String]) -> bool {
    unwrap_core(argv).1.saw_env_split
}

/// Detect wrapper constructs whose unrecognized `--option` could consume a separate value token,
/// so `shellparse` marks them not analyzable.
pub(crate) fn wrapper_parse_problem(argv: &[String]) -> Option<&'static str> {
    unwrap_core(argv).1.parse_problem
}

enum StepOutcome {
    Offset(usize),
    Owned(Vec<String>),
    Shell(Vec<String>),
    StopUncertain,
    Done,
}

struct StepCheck {
    outcome: StepOutcome,
    saw_env_split: bool,
    uncertain: bool,
    parse_problem: Option<&'static str>,
}

fn inspect_unwrap_step(cur: &[String]) -> StepCheck {
    let Some(first) = cur.first() else {
        return StepCheck {
            outcome: StepOutcome::StopUncertain,
            saw_env_split: false,
            uncertain: true,
            parse_problem: None,
        };
    };
    let name = base(first);
    if !is_wrapper(&name) {
        return StepCheck { outcome: StepOutcome::Done, saw_env_split: false, uncertain: false, parse_problem: None };
    }
    // `command -v` / `command -V` is a lookup query rather than wrapper execution.
    if name == "command" && cur.len() >= 2 && is_command_query(&cur[1..]) {
        return StepCheck { outcome: StepOutcome::Done, saw_env_split: false, uncertain: false, parse_problem: None };
    }
    if cur.len() < 2 {
        return StepCheck {
            outcome: StepOutcome::StopUncertain,
            saw_env_split: false,
            uncertain: true,
            parse_problem: None,
        };
    }
    let args = &cur[1..];
    let saw_env_split = name == "env" && env_split_string(args).is_some();
    let mut uncertain = saw_env_split;
    let mut parse_problem = None;
    if let Some(sh_spec) = shell_option_spec(&name) {
        let scan = scan_shell_option(args, &sh_spec);
        if scan.unrecognized_long {
            uncertain = true;
            parse_problem = Some("unrecognized wrapper option");
        }
        if scan.unrecognized_short {
            uncertain = true;
        }
    } else if let Some(spec) = wrapper_spec(&name) {
        let scan = scan_wrapper_args(args, &spec);
        if scan.unrecognized_long {
            uncertain = true;
            parse_problem = Some("unrecognized wrapper option");
        }
        if scan.unrecognized_short {
            uncertain = true;
        }
    }
    let outcome = match normalize_wrapped(&name, args) {
        NormalizedTarget::Slice(slice) => StepOutcome::Offset(cur.len() - slice.len()),
        NormalizedTarget::Owned(vec) => StepOutcome::Owned(vec),
        NormalizedTarget::Shell(script) => StepOutcome::Shell(vec!["sh".to_string(), "-c".to_string(), script]),
        NormalizedTarget::Done => StepOutcome::StopUncertain,
    };
    StepCheck { outcome, saw_env_split, uncertain, parse_problem }
}

fn unwrap_core(argv: &[String]) -> (UnwrapInfo, UnwrapDiagnostics) {
    if argv.is_empty() {
        return (
            UnwrapInfo { argv: Vec::new(), command_index: 1, command_name: None, wrapped: false, uncertain: true },
            UnwrapDiagnostics { saw_env_split: false, parse_problem: None },
        );
    }
    let wrapped = argv.first().is_some_and(|a| is_wrapper(&base(a)));
    let mut owned: Option<Vec<String>> = None;
    let mut rest = argv;
    let mut base_offset = 0usize;
    let mut rewritten = false;
    let mut saw_env_split = false;
    let mut parse_problem = None;
    let mut uncertain = false;
    let mut hops = 0usize;

    for _ in 0..MAX_DEPTH {
        let step = inspect_unwrap_step(owned.as_deref().unwrap_or(rest));
        if step.saw_env_split {
            saw_env_split = true;
        }
        if let Some(problem) = step.parse_problem {
            parse_problem.get_or_insert(problem);
        }
        if step.uncertain {
            uncertain = true;
        }
        match step.outcome {
            StepOutcome::Done => break,
            StepOutcome::StopUncertain => {
                uncertain = true;
                break;
            }
            StepOutcome::Offset(offset) => {
                hops += 1;
                if let Some(buf) = owned.as_mut() {
                    buf.drain(..offset);
                } else {
                    base_offset += offset;
                    rest = &rest[offset..];
                }
            }
            StepOutcome::Owned(vec) => {
                hops += 1;
                rewritten = true;
                uncertain = true;
                owned = Some(vec);
            }
            StepOutcome::Shell(vec) => {
                hops += 1;
                rewritten = true;
                uncertain = true;
                owned = Some(vec);
                break;
            }
        }
    }

    let final_argv = owned.unwrap_or_else(|| rest.to_vec());
    let command_name = final_argv.first().map(|a| base(a));
    if final_argv.is_empty()
        || hops >= MAX_DEPTH
        || command_name.as_deref().is_some_and(|n| {
            matches!(n, "eval" | "source" | ".")
                || (is_wrapper(n) && !(n == "command" && final_argv.len() >= 2 && is_command_query(&final_argv[1..])))
        })
    {
        uncertain = true;
    }
    let command_index = if rewritten { 1 } else { base_offset + 1 };
    (
        UnwrapInfo { argv: final_argv, command_index, command_name, wrapped, uncertain },
        UnwrapDiagnostics { saw_env_split, parse_problem },
    )
}

/// `command -v` / `command -V` (including combined flags like `-pv`) is a lookup/query, not
/// command execution.
fn is_command_query(rest: &[String]) -> bool {
    for a in rest {
        if a == "--" {
            return false;
        }
        if a.starts_with('-') && a.len() > 1 {
            if !a.starts_with("--") && a[1..].contains(['v', 'V']) {
                return true;
            }
        } else {
            return false;
        }
    }
    false
}

/// Resolve a GNU-style `--long` option prefix uniquely against `options`.
pub(super) fn gnu_long_option<'a>(options: &[&'a str], spelled: &str) -> Option<&'a str> {
    if let Some(&exact) = options.iter().find(|&&o| o == spelled) {
        return Some(exact);
    }
    if spelled.is_empty() {
        return None;
    }
    let mut matches = options.iter().copied().filter(|o| o.starts_with(spelled));
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn env_long_flag_matches(flag: &str, full: &str) -> bool {
    flag.starts_with("--") && flag.len() >= 3 && full.starts_with(flag)
}

fn env_long_flag_takes_value(flag: &str) -> bool {
    env_long_flag_matches(flag, "--unset")
        || env_long_flag_matches(flag, "--chdir")
        || env_long_flag_matches(flag, "--argv0")
}

struct WrapperSpec<'a> {
    short_bool: &'a [char],
    short_valued: &'a [char],
    allow_numeric_short: bool,
    long_valued: &'a [&'a str],
    long_all: &'a [&'a str],
    env_assignments: bool,
    allow_bare_dash: bool,
    abort_on_short: &'a [char],
    abort_on_long: &'a [&'a str],
    record_short: &'a [char],
    record_long: &'a [&'a str],
    positional_skip: usize,
}

impl<'a> WrapperSpec<'a> {
    const fn empty() -> Self {
        Self {
            short_bool: &[],
            short_valued: &[],
            allow_numeric_short: false,
            long_valued: &[],
            long_all: &[],
            env_assignments: false,
            allow_bare_dash: false,
            abort_on_short: &[],
            abort_on_long: &[],
            record_short: &[],
            record_long: &[],
            positional_skip: 0,
        }
    }
}

struct ScanResult {
    next_index: usize,
    aborted: bool,
    recorded_flag: bool,
    unrecognized_long: bool,
    unrecognized_short: bool,
}

fn resolve_long_flag(raw_flag: &str, long_all: &[&str], long_valued: &[&str]) -> (Option<String>, bool) {
    let Some(name) = raw_flag.strip_prefix("--") else {
        return (None, false);
    };
    if !long_all.is_empty() {
        return match gnu_long_option(long_all, name) {
            Some(resolved) => (Some(resolved.to_string()), true),
            None => (None, false),
        };
    }
    if long_valued.contains(&name) {
        return (Some(name.to_string()), true);
    }
    (None, false)
}

fn scan_wrapper_args(rest: &[String], spec: &WrapperSpec<'_>) -> ScanResult {
    let mut i = 0;
    let mut recorded = false;
    let mut unrecognized_long = false;
    let mut unrecognized_short = false;
    let mut seen_dd = false;
    let mut positionals_skipped = 0;
    while let Some(a) = rest.get(i) {
        if !seen_dd {
            if a == "--" {
                seen_dd = true;
                i += 1;
                if spec.positional_skip == 0 {
                    break;
                }
                continue;
            }
            if a == "-" && spec.allow_bare_dash {
                i += 1;
                continue;
            }
            if let Some(long) = a.strip_prefix("--") {
                let (flag_part, inline) = match long.split_once('=') {
                    Some((f, v)) => (f, Some(v)),
                    None => (long, None),
                };
                let full_flag = format!("--{flag_part}");
                let (resolved, known_long) = resolve_long_flag(&full_flag, spec.long_all, spec.long_valued);
                let name = resolved.as_deref().unwrap_or(flag_part);
                if inline.is_none() && !known_long {
                    unrecognized_long = true;
                }
                if spec.abort_on_long.contains(&name) {
                    return ScanResult {
                        next_index: i,
                        aborted: true,
                        recorded_flag: recorded,
                        unrecognized_long,
                        unrecognized_short,
                    };
                }
                if spec.record_long.contains(&name) {
                    recorded = true;
                }
                if inline.is_none() && spec.long_valued.contains(&name) {
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if a.starts_with('-') && a.len() > 1 {
                let short = &a[1..];
                if spec.allow_numeric_short && short.bytes().all(|b| b.is_ascii_digit()) {
                    i += 1;
                    continue;
                }
                let mut advance = 1;
                for (byte_idx, ch) in short.char_indices() {
                    if spec.abort_on_short.contains(&ch) {
                        return ScanResult {
                            next_index: i,
                            aborted: true,
                            recorded_flag: recorded,
                            unrecognized_long,
                            unrecognized_short,
                        };
                    }
                    if spec.record_short.contains(&ch) {
                        recorded = true;
                    }
                    if spec.short_valued.contains(&ch) {
                        if byte_idx + ch.len_utf8() == short.len() {
                            advance = 2;
                        }
                        break;
                    }
                    if !spec.short_bool.contains(&ch) && !spec.record_short.contains(&ch) {
                        unrecognized_short = true;
                    }
                }
                i += advance;
                continue;
            }
            if spec.env_assignments && a.split_once('=').is_some_and(|(n, _)| !n.is_empty()) {
                i += 1;
                continue;
            }
        }
        if positionals_skipped < spec.positional_skip {
            positionals_skipped += 1;
            i += 1;
            continue;
        }
        break;
    }
    ScanResult {
        next_index: i.min(rest.len()),
        aborted: false,
        recorded_flag: recorded,
        unrecognized_long,
        unrecognized_short,
    }
}

struct ShellOptionScan {
    script: Option<String>,
    unrecognized_long: bool,
    unrecognized_short: bool,
}

struct ShellOptionSpec<'a> {
    short_bool: &'a [char],
    short_valued: &'a [char],
    long_valued: &'a [&'a str],
    long_all: &'a [&'static str],
    cmd_shorts: &'a [char],
    cmd_longs: &'a [&'a str],
    allow_one_positional_before_cmd: bool,
    forward_shell_after_dd: bool,
}

fn scan_shell_option(rest: &[String], spec: &ShellOptionSpec<'_>) -> ShellOptionScan {
    let mut i = 0;
    let mut skipped_pos = false;
    let mut unrecognized_long = false;
    let mut unrecognized_short = false;
    while let Some(raw) = rest.get(i) {
        let a = script_operand(raw);
        if a == "--" {
            if spec.forward_shell_after_dd {
                let tail = &rest[i + 1..];
                let shell_args =
                    if !skipped_pos && tail.first().is_some_and(|u| !u.starts_with('-')) { &tail[1..] } else { tail };
                let script = extract_bash_c_script(shell_args).map(|s| script_operand(s).to_string());
                return ShellOptionScan { script, unrecognized_long, unrecognized_short };
            }
            break;
        }
        if a == "-" && spec.allow_one_positional_before_cmd {
            i += 1;
            continue;
        }
        if let Some(long) = a.strip_prefix("--") {
            let (flag_part, inline) = match long.split_once('=') {
                Some((f, v)) => (f, Some(v)),
                None => (long, None),
            };
            let resolved_opt = gnu_long_option(spec.long_all, flag_part);
            if inline.is_none() && resolved_opt.is_none() {
                unrecognized_long = true;
            }
            let resolved = resolved_opt.unwrap_or(flag_part);
            if spec.cmd_longs.contains(&resolved) {
                let script = if let Some(v) = inline {
                    Some(v.to_string())
                } else {
                    rest.get(i + 1).map(|s| script_operand(s).to_string())
                };
                return ShellOptionScan { script, unrecognized_long, unrecognized_short };
            }
            if inline.is_none() && spec.long_valued.contains(&resolved) {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if a.starts_with('-') && a.len() > 1 {
            let short = &a[1..];
            let mut advance = 1;
            for (byte_idx, ch) in short.char_indices() {
                if spec.cmd_shorts.contains(&ch) {
                    let after = byte_idx + ch.len_utf8();
                    let script = if after < short.len() {
                        Some(short[after..].to_string())
                    } else {
                        rest.get(i + 1).map(|s| script_operand(s).to_string())
                    };
                    return ShellOptionScan { script, unrecognized_long, unrecognized_short };
                }
                if spec.short_valued.contains(&ch) {
                    if byte_idx + ch.len_utf8() == short.len() {
                        advance = 2;
                    }
                    break;
                }
                if !spec.short_bool.contains(&ch) {
                    unrecognized_short = true;
                }
            }
            i += advance;
            continue;
        }
        if spec.allow_one_positional_before_cmd && !skipped_pos {
            skipped_pos = true;
            i += 1;
            continue;
        }
        break;
    }
    ShellOptionScan { script: None, unrecognized_long, unrecognized_short }
}

const FLOCK_LONG: &[&str] = &[
    "shared",
    "exclusive",
    "unlock",
    "nonblock",
    "timeout",
    "conflict-exit-code",
    "close",
    "command",
    "no-fork",
    "verbose",
    "help",
    "version",
];

const SU_LONG: &[&str] = &[
    "preserve-environment",
    "whitelist-environment",
    "group",
    "supp-group",
    "login",
    "command",
    "session-command",
    "fast",
    "shell",
    "pty",
    "help",
    "version",
];

fn shell_option_spec(wrapper: &str) -> Option<ShellOptionSpec<'static>> {
    match wrapper {
        "flock" => Some(ShellOptionSpec {
            short_bool: &['s', 'x', 'e', 'u', 'n', 'o', 'F', 'v'],
            short_valued: &['w', 'E', 'c'],
            long_valued: &["timeout", "conflict-exit-code", "command"],
            long_all: FLOCK_LONG,
            cmd_shorts: &['c'],
            cmd_longs: &["command"],
            allow_one_positional_before_cmd: true,
            forward_shell_after_dd: false,
        }),
        "su" => Some(ShellOptionSpec {
            short_bool: &['m', 'p', 'l', 'P', 'f'],
            short_valued: &['w', 'g', 'G', 'c', 's'],
            long_valued: &["whitelist-environment", "group", "supp-group", "command", "session-command", "shell"],
            long_all: SU_LONG,
            cmd_shorts: &['c'],
            cmd_longs: &["command", "session-command"],
            allow_one_positional_before_cmd: true,
            forward_shell_after_dd: true,
        }),
        _ => None,
    }
}

fn wrapper_spec(wrapper: &str) -> Option<WrapperSpec<'static>> {
    match wrapper {
        "command" => Some(WrapperSpec { short_bool: &['p', 'v', 'V'], ..WrapperSpec::empty() }),
        "chronic" => Some(WrapperSpec { short_bool: &['e', 'v'], ..WrapperSpec::empty() }),
        "busybox" | "builtin" => Some(WrapperSpec::empty()),
        "nohup" => Some(WrapperSpec { long_all: &["help", "version"], ..WrapperSpec::empty() }),
        "setsid" => Some(WrapperSpec {
            short_bool: &['c', 'f', 'w'],
            long_all: &["ctty", "fork", "help", "version", "wait"],
            ..WrapperSpec::empty()
        }),
        "env" => Some(env_wrapper_spec()),
        "sudo" => Some(WrapperSpec {
            short_bool: &['A', 'b', 'B', 'E', 'H', 'i', 'k', 'K', 'l', 'n', 'P', 's', 'S', 'v', 'V', 'e'],
            short_valued: &['u', 'g', 'U', 'C', 'D', 'h', 'p', 'r', 't', 'T', 'R', 'c'],
            long_valued: &[
                "user",
                "group",
                "other-user",
                "close-from",
                "chdir",
                "host",
                "prompt",
                "role",
                "type",
                "command-timeout",
                "chroot",
                "login-class",
            ],
            long_all: &[
                "askpass",
                "background",
                "bell",
                "chdir",
                "chroot",
                "close-from",
                "command-timeout",
                "edit",
                "group",
                "help",
                "host",
                "list",
                "login",
                "login-class",
                "non-interactive",
                "other-user",
                "preserve-env",
                "preserve-groups",
                "prompt",
                "remove-timestamp",
                "reset-timestamp",
                "role",
                "set-home",
                "shell",
                "stdin",
                "type",
                "user",
                "validate",
                "version",
            ],
            env_assignments: true,
            ..WrapperSpec::empty()
        }),
        "doas" => Some(WrapperSpec { short_bool: &['L', 'n', 's'], short_valued: &['u', 'C'], ..WrapperSpec::empty() }),
        "nice" => Some(WrapperSpec {
            short_valued: &['n'],
            allow_numeric_short: true,
            long_valued: &["adjustment"],
            long_all: &["adjustment", "help", "version"],
            ..WrapperSpec::empty()
        }),
        "timeout" => Some(WrapperSpec {
            short_bool: &['v'],
            short_valued: &['s', 'k'],
            long_valued: &["signal", "kill-after"],
            long_all: &["preserve-status", "foreground", "kill-after", "signal", "verbose", "help", "version"],
            ..WrapperSpec::empty()
        }),
        "xargs" => Some(WrapperSpec {
            short_bool: &['0', 'e', 'o', 'p', 'r', 't', 'x'],
            short_valued: &['I', 'L', 'n', 'P', 's', 'd', 'E', 'a'],
            long_valued: &[
                "arg-file",
                "delimiter",
                "max-args",
                "max-chars",
                "max-lines",
                "max-procs",
                "process-slot-var",
            ],
            long_all: &[
                "arg-file",
                "delimiter",
                "eof",
                "exit",
                "help",
                "interactive",
                "max-args",
                "max-chars",
                "max-lines",
                "max-procs",
                "no-run-if-empty",
                "null",
                "open-tty",
                "process-slot-var",
                "replace",
                "show-limits",
                "verbose",
                "version",
            ],
            ..WrapperSpec::empty()
        }),
        "exec" => Some(WrapperSpec { short_bool: &['c', 'l'], short_valued: &['a'], ..WrapperSpec::empty() }),
        "stdbuf" => Some(WrapperSpec {
            short_valued: &['i', 'o', 'e'],
            long_valued: &["input", "output", "error"],
            long_all: &["error", "help", "input", "output", "version"],
            ..WrapperSpec::empty()
        }),
        "time" => Some(WrapperSpec {
            short_bool: &['a', 'p', 'q', 'v'],
            short_valued: &['f', 'o'],
            long_valued: &["format", "output"],
            long_all: &["append", "format", "help", "output", "portability", "quiet", "verbose", "version"],
            ..WrapperSpec::empty()
        }),
        "flock" => Some(WrapperSpec {
            short_bool: &['s', 'x', 'e', 'u', 'n', 'o', 'F', 'v'],
            short_valued: &['w', 'E', 'c'],
            long_valued: &["timeout", "conflict-exit-code", "command"],
            long_all: FLOCK_LONG,
            positional_skip: 1,
            ..WrapperSpec::empty()
        }),
        "ionice" => Some(WrapperSpec {
            short_bool: &['t'],
            short_valued: &['c', 'n', 'p', 'P', 'u'],
            long_valued: &["class", "classdata", "pid", "pgid", "uid"],
            long_all: &["class", "classdata", "pid", "pgid", "ignore", "uid", "help", "version"],
            abort_on_short: &['p', 'P', 'u'],
            abort_on_long: &["pid", "pgid", "uid"],
            ..WrapperSpec::empty()
        }),
        "watch" => Some(WrapperSpec {
            short_bool: &['b', 'c', 'C', 'd', 'e', 'g', 'p', 'r', 't', 'w', 'x'],
            short_valued: &['n'],
            long_valued: &["interval"],
            long_all: &[
                "beep",
                "chgexit",
                "color",
                "differences",
                "errexit",
                "exec",
                "help",
                "interval",
                "no-title",
                "no-wrap",
                "precise",
                "version",
            ],
            record_short: &['x'],
            record_long: &["exec"],
            ..WrapperSpec::empty()
        }),
        "chroot" => Some(WrapperSpec {
            long_valued: &["userspec", "groups"],
            long_all: &["groups", "help", "skip-chdir", "userspec", "version"],
            positional_skip: 1,
            ..WrapperSpec::empty()
        }),
        "strace" => Some(WrapperSpec {
            short_bool: &[
                'A', 'C', 'D', 'c', 'd', 'f', 'h', 'i', 'k', 'n', 'q', 'r', 't', 'T', 'v', 'V', 'w', 'x', 'y', 'Y',
                'z', 'Z',
            ],
            short_valued: &['a', 'b', 'e', 'E', 'I', 'o', 'O', 'p', 'P', 's', 'S', 'u', 'U', 'X'],
            long_valued: &[
                "abbrev",
                "attach",
                "columns",
                "const-print-style",
                "decode-pids",
                "detach-on",
                "env",
                "fault",
                "inject",
                "interruptible",
                "kvm",
                "output",
                "raw",
                "read",
                "signal",
                "status",
                "string-limit",
                "summary-columns",
                "summary-sort-by",
                "summary-syscall-overhead",
                "trace",
                "trace-path",
                "user",
                "verbose",
                "write",
            ],
            long_all: &[
                "abbrev",
                "absolute-timestamps",
                "attach",
                "columns",
                "const-print-style",
                "daemonize",
                "debug",
                "decode-fds",
                "decode-pids",
                "detach-on",
                "env",
                "failed-only",
                "fault",
                "follow-forks",
                "help",
                "inject",
                "instruction-pointer",
                "interruptible",
                "kvm",
                "no-abbrev",
                "output",
                "output-append-mode",
                "output-separately",
                "pidns-translation",
                "quiet",
                "raw",
                "read",
                "relative-timestamps",
                "seccomp-bpf",
                "silence",
                "silent",
                "stack-traces",
                "status",
                "string-limit",
                "strings-in-hex",
                "successful-only",
                "summary",
                "summary-columns",
                "summary-only",
                "summary-sort-by",
                "summary-syscall-overhead",
                "summary-wall-clock",
                "syscall-number",
                "syscall-times",
                "timestamps",
                "trace",
                "trace-path",
                "user",
                "verbose",
                "version",
                "write",
            ],
            ..WrapperSpec::empty()
        }),
        "ltrace" => Some(WrapperSpec {
            short_bool: &['b', 'c', 'C', 'f', 'h', 'i', 'L', 'r', 'S', 't', 'T', 'V'],
            short_valued: &['a', 'A', 'd', 'D', 'e', 'F', 'l', 'n', 'o', 'p', 's', 'u', 'w', 'x'],
            long_valued: &["align", "config", "debug", "indent", "library", "max-depth", "output", "where"],
            long_all: &[
                "align",
                "config",
                "debug",
                "demangle",
                "help",
                "indent",
                "library",
                "max-depth",
                "no-signals",
                "output",
                "version",
                "where",
            ],
            ..WrapperSpec::empty()
        }),
        "nsenter" => Some(WrapperSpec {
            short_bool: &['a', 'e', 'm', 'u', 'i', 'n', 'p', 'C', 'U', 'T', 'r', 'w', 'F', 'Z', 'h', 'V'],
            short_valued: &['t', 'S', 'G'],
            long_valued: &["target", "setuid", "setgid"],
            long_all: &[
                "all",
                "cgroup",
                "env",
                "follow-context",
                "help",
                "ipc",
                "mount",
                "net",
                "no-fork",
                "pid",
                "preserve-credentials",
                "root",
                "setgid",
                "setuid",
                "target",
                "time",
                "user",
                "uts",
                "version",
                "wd",
            ],
            ..WrapperSpec::empty()
        }),
        "unshare" => Some(WrapperSpec {
            short_bool: &['m', 'u', 'i', 'n', 'p', 'U', 'C', 'T', 'f', 'r', 'c', 'h', 'V'],
            short_valued: &['R', 'w', 'S', 'G'],
            long_valued: &[
                "boottime",
                "map-group",
                "map-user",
                "monotonic",
                "propagation",
                "root",
                "setgid",
                "setgroups",
                "setuid",
                "wd",
            ],
            long_all: &[
                "boottime",
                "cgroup",
                "fork",
                "help",
                "ipc",
                "keep-caps",
                "kill-child",
                "map-current-user",
                "map-group",
                "map-root-user",
                "map-user",
                "monotonic",
                "mount",
                "mount-proc",
                "net",
                "pid",
                "propagation",
                "root",
                "setgid",
                "setgroups",
                "setuid",
                "time",
                "user",
                "uts",
                "version",
                "wd",
            ],
            ..WrapperSpec::empty()
        }),
        "taskset" => Some(WrapperSpec {
            short_bool: &['a', 'p', 'c', 'h', 'V'],
            long_all: &["all-tasks", "pid", "cpu-list", "help", "version"],
            abort_on_short: &['p'],
            abort_on_long: &["pid"],
            positional_skip: 1,
            ..WrapperSpec::empty()
        }),
        "rlwrap" => Some(WrapperSpec {
            short_bool: &['a', 'A', 'c', 'h', 'i', 'I', 'm', 'n', 'N', 'o', 'p', 'r', 'R', 'U', 'v', 'W'],
            short_valued: &['b', 'C', 'D', 'e', 'f', 'g', 'H', 'l', 'M', 'O', 'P', 'q', 's', 'S', 't', 'w', 'z'],
            long_valued: &[
                "break-chars",
                "command-name",
                "extra-char-after-completion",
                "file",
                "filter",
                "forget-matching",
                "histsize",
                "history-filename",
                "history-no-dupes",
                "logfile",
                "multi-line-ext",
                "only-cook",
                "pre-given",
                "quote-characters",
                "set-term-name",
                "substitute-prompt",
                "wait-before-prompt",
            ],
            long_all: &[
                "always-readline",
                "ansi-colour-aware",
                "break-chars",
                "case-insensitive",
                "command-name",
                "complete-filenames",
                "extra-char-after-completion",
                "file",
                "filter",
                "forget-matching",
                "help",
                "histsize",
                "history-filename",
                "history-no-dupes",
                "logfile",
                "mirror-arguments",
                "multi-line",
                "multi-line-ext",
                "no-children",
                "no-warnings",
                "one-shot",
                "only-cook",
                "pass-sigint-as-sigterm",
                "polling",
                "pre-given",
                "prompt-colour",
                "quote-characters",
                "remember",
                "renice",
                "set-term-name",
                "substitute-prompt",
                "version",
                "wait-before-prompt",
            ],
            ..WrapperSpec::empty()
        }),
        _ => None,
    }
}

pub(super) fn analyze_wrapper<'a>(wrapper: &str, rest: &'a [String]) -> WrappedTarget<'a> {
    match wrapper {
        "command" => {
            if is_command_query(rest) {
                return WrappedTarget::None;
            }
            let r = scan_wrapper_args(rest, &WrapperSpec::empty());
            WrappedTarget::Exec(&rest[r.next_index..])
        }
        "builtin" => {
            let tail = if rest.first().is_some_and(|a| a == "--") { &rest[1..] } else { rest };
            if tail.is_empty() { WrappedTarget::None } else { WrappedTarget::Exec(tail) }
        }
        "env" => {
            let spec = env_wrapper_spec();
            if let Some((payload, tail_idx)) = env_split_string_parts(rest) {
                let mut combined = Vec::new();
                if let Some(p) = payload {
                    combined.extend(split_env_split_string(&p));
                }
                combined.extend(rest[tail_idx..].iter().cloned());
                if combined.is_empty() {
                    return WrappedTarget::None;
                }
                if env_split_string_parts(&combined).is_some() {
                    let env_argv: Vec<String> = std::iter::once("env".to_string()).chain(combined).collect();
                    return WrappedTarget::ExecOwned(env_argv);
                }
                let r = scan_wrapper_args(&combined, &spec);
                let tail = &combined[r.next_index..];
                return if tail.is_empty() { WrappedTarget::None } else { WrappedTarget::ExecOwned(tail.to_vec()) };
            }
            let r = scan_wrapper_args(rest, &spec);
            WrappedTarget::Exec(&rest[r.next_index..])
        }
        "timeout" => {
            let spec = wrapper_spec("timeout").unwrap();
            let r = scan_wrapper_args(rest, &spec);
            let mut idx = r.next_index;
            if let Some(a) = rest.get(idx)
                && a.trim_end_matches(['s', 'm', 'h', 'd']).parse::<f64>().is_ok()
            {
                idx += 1;
            }
            WrappedTarget::Exec(&rest[idx.min(rest.len())..])
        }
        "flock" => {
            let scan = scan_shell_option(rest, &shell_option_spec("flock").unwrap());
            if let Some(script) = scan.script {
                return WrappedTarget::ShellScript(script);
            }
            let spec = wrapper_spec("flock").unwrap();
            let r = scan_wrapper_args(rest, &spec);
            WrappedTarget::Exec(&rest[r.next_index..])
        }
        "watch" => {
            let spec = wrapper_spec("watch").unwrap();
            let r = scan_wrapper_args(rest, &spec);
            let tail = &rest[r.next_index..];
            if tail.is_empty() {
                WrappedTarget::None
            } else if r.recorded_flag {
                WrappedTarget::Exec(tail)
            } else {
                WrappedTarget::ShellScript(tail.iter().map(|a| script_operand(a)).collect::<Vec<_>>().join(" "))
            }
        }
        "su" => match scan_shell_option(rest, &shell_option_spec("su").unwrap()).script {
            Some(script) => WrappedTarget::ShellScript(script),
            None => WrappedTarget::None,
        },
        other => {
            let Some(spec) = wrapper_spec(other) else {
                return WrappedTarget::None;
            };
            let r = scan_wrapper_args(rest, &spec);
            if r.aborted { WrappedTarget::None } else { WrappedTarget::Exec(&rest[r.next_index..]) }
        }
    }
}

/// Split GNU `env -S` / `--split-string` payload into arguments following coreutils rules.
pub(super) fn split_env_split_string(payload: &str) -> Vec<String> {
    use super::{DYN, DYN_SCRIPT_PREFIX, OPAQUE_EXPANSION};

    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut has_dyn = false;
    let mut chars = payload.chars().peekable();
    let flush = |args: &mut Vec<String>, cur: &mut String, in_word: &mut bool, has_dyn: &mut bool| {
        if *in_word {
            let text = std::mem::take(cur);
            if *has_dyn {
                if text.is_empty() || text == OPAQUE_EXPANSION {
                    args.push(DYN.to_string());
                } else {
                    args.push(format!("{DYN_SCRIPT_PREFIX}{text}"));
                }
            } else {
                args.push(text);
            }
            *in_word = false;
            *has_dyn = false;
        }
    };
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' | '\r' => {
                flush(&mut args, &mut cur, &mut in_word, &mut has_dyn);
            }
            '#' if !in_word => {
                for ch in chars.by_ref() {
                    if ch == '\n' {
                        break;
                    }
                }
            }
            '\'' => {
                in_word = true;
                for ch in chars.by_ref() {
                    if ch == '\'' {
                        break;
                    }
                    cur.push(ch);
                }
            }
            '"' => {
                in_word = true;
                while let Some(ch) = chars.next() {
                    if ch == '"' {
                        break;
                    }
                    if ch == '\\' {
                        match chars.next() {
                            Some('_') => cur.push(' '),
                            Some('t') => cur.push('\t'),
                            Some('n') => cur.push('\n'),
                            Some('r') => cur.push('\r'),
                            Some('f') => cur.push('\x0c'),
                            Some('v') => cur.push('\x0b'),
                            Some('c') => {
                                flush(&mut args, &mut cur, &mut in_word, &mut has_dyn);
                                return args;
                            }
                            Some(other @ ('\\' | '"' | '\'' | '$' | '#')) => cur.push(other),
                            Some(other) => {
                                cur.push('\\');
                                cur.push(other);
                            }
                            None => cur.push('\\'),
                        }
                    } else if ch == '$' {
                        has_dyn = true;
                        cur.push('$');
                    } else {
                        cur.push(ch);
                    }
                }
            }
            '\\' => match chars.next() {
                Some('_') => {
                    flush(&mut args, &mut cur, &mut in_word, &mut has_dyn);
                }
                Some('t') => {
                    in_word = true;
                    cur.push('\t');
                }
                Some('n') => {
                    in_word = true;
                    cur.push('\n');
                }
                Some('r') => {
                    in_word = true;
                    cur.push('\r');
                }
                Some('f') => {
                    in_word = true;
                    cur.push('\x0c');
                }
                Some('v') => {
                    in_word = true;
                    cur.push('\x0b');
                }
                Some('c') => {
                    flush(&mut args, &mut cur, &mut in_word, &mut has_dyn);
                    return args;
                }
                Some(other @ ('#' | '$' | '\\' | '"' | '\'')) => {
                    in_word = true;
                    cur.push(other);
                }
                Some(other) => {
                    in_word = true;
                    cur.push(other);
                }
                None => {
                    in_word = true;
                    cur.push('\\');
                }
            },
            '$' => {
                in_word = true;
                has_dyn = true;
                cur.push('$');
            }
            other => {
                in_word = true;
                cur.push(other);
            }
        }
    }
    flush(&mut args, &mut cur, &mut in_word, &mut has_dyn);
    args
}

fn env_wrapper_spec() -> WrapperSpec<'static> {
    WrapperSpec {
        short_bool: &['i', '0', 'v', 'h', 'V'],
        short_valued: &['u', 'C', 'P', 'a'],
        long_valued: &["unset", "chdir", "argv0"],
        long_all: &[
            "ignore-environment",
            "null",
            "unset",
            "chdir",
            "split-string",
            "block-signal",
            "default-signal",
            "ignore-signal",
            "list-signal-handling",
            "debug",
            "help",
            "version",
            "argv0",
        ],
        env_assignments: true,
        allow_bare_dash: true,
        ..WrapperSpec::empty()
    }
}

/// Inspect leading `env` options for `-S` / `--split-string`, returning `Some((payload_opt, tail_start_idx))`
/// when `-S` appears, or `None` when absent.
fn env_split_string_parts(rest: &[String]) -> Option<(Option<String>, usize)> {
    let mut i = 0;
    while i < rest.len() {
        let raw = script_operand(&rest[i]);
        if raw == "--" {
            return None;
        }
        if raw.starts_with("--") {
            let (flag, inline) = match raw.split_once('=') {
                Some((f, v)) => (f, Some(v)),
                None => (raw, None),
            };
            if env_long_flag_matches(flag, "--split-string") {
                return if let Some(v) = inline {
                    Some(((!v.is_empty()).then(|| v.to_string()), i + 1))
                } else {
                    let payload = rest.get(i + 1).map(|s| script_operand(s).to_string()).filter(|s| !s.is_empty());
                    Some((payload, (i + 2).min(rest.len())))
                };
            }
            if inline.is_none() && env_long_flag_takes_value(flag) {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if raw.starts_with('-') && raw.len() > 1 {
            if matches!(raw, "-u" | "-C" | "-P" | "-a") {
                i += 2;
                continue;
            }
            let short = &raw[1..];
            for (byte_idx, ch) in short.char_indices() {
                if matches!(ch, 'u' | 'C' | 'P' | 'a') {
                    if byte_idx + ch.len_utf8() == short.len() {
                        i += 1;
                    }
                    break;
                }
                if ch == 'S' {
                    let after = byte_idx + 1;
                    if after < short.len() {
                        return Some((Some(short[after..].to_string()), i + 1));
                    }
                    let payload = rest.get(i + 1).map(|s| script_operand(s).to_string()).filter(|s| !s.is_empty());
                    return Some((payload, (i + 2).min(rest.len())));
                }
            }
            i += 1;
            continue;
        }
        return None;
    }
    None
}

/// Inspect leading `env` options for `-S` / `--split-string`.
pub(crate) fn env_split_string(rest: &[String]) -> Option<Option<String>> {
    env_split_string_parts(rest).map(|(payload, _)| payload)
}
