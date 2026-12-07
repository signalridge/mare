//! Command-wrapper unwrapping and option scanning for dangerous-command analysis and
//! permission rule parsing.

use super::{
    DYN, DYN_SCRIPT_PREFIX, MAX_DEPTH, OPAQUE_EXPANSION, base, contains_parallel_placeholder, extract_bash_c_script,
    script_operand,
};

/// Wrappers shared by dangerous-command analysis and permission rule parsing.
pub(crate) const WRAPPER_NAMES: &[&str] = &[
    "sudo",
    "doas",
    "env",
    "command",
    "exec",
    "builtin",
    "coproc",
    "nohup",
    "nice",
    "timeout",
    "xargs",
    "time",
    "stdbuf",
    "chronic",
    "busybox",
    "setsid",
    "flock",
    "ionice",
    "taskset",
    "chrt",
    "watch",
    "unshare",
    "systemd-run",
    "parallel",
    "script",
    "su",
    "chroot",
    "strace",
    "ltrace",
    "nsenter",
    "rlwrap",
    "prlimit",
    "setarch",
    "linux64",
    "linux32",
    "x86_64",
    "i386",
    "i686",
    "uname26",
    "setpriv",
    "runuser",
    "pkexec",
    "sg",
    "firejail",
    "bwrap",
    "numactl",
    "fakeroot",
    "eatmydata",
    "dbus-run-session",
    "xvfb-run",
    "caffeinate",
    "cpulimit",
    "faketime",
    "proxychains",
    "proxychains4",
    "torsocks",
    "valgrind",
    "cgexec",
    "ip",
    "systemd-inhibit",
    "chpst",
    "setuidgid",
    "flatpak-spawn",
    "unbuffer",
    "direnv",
    "mise",
    "gdb",
];

pub(crate) fn is_wrapper(cmd: &str) -> bool {
    WRAPPER_NAMES.contains(&cmd)
}

pub(super) enum WrappedTarget<'a> {
    Exec(&'a [String]),
    ExecOwned(Vec<String>),
    ShellScript(String),
    Parallel { before: &'a [String], after: &'a [String] },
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
        WrappedTarget::Parallel { before, after } => {
            if !before.is_empty() {
                if before.len() == 1 && before[0].contains(char::is_whitespace) {
                    NormalizedTarget::Shell(before[0].clone())
                } else {
                    NormalizedTarget::Slice(before)
                }
            } else if !after.is_empty() {
                NormalizedTarget::Shell(after.join(" "))
            } else {
                NormalizedTarget::Done
            }
        }
        WrappedTarget::None => NormalizedTarget::Done,
    }
}

/// Peel known command wrappers for conservative deny/prompt matching. Never use this for allow rules.
pub fn unwrap_argv(argv: &[String]) -> Vec<String> {
    unwrap_argv_core(argv).0
}

pub(crate) fn env_has_split_string(argv: &[String]) -> bool {
    unwrap_argv_core(argv).1
}

fn unwrap_argv_core(argv: &[String]) -> (Vec<String>, bool) {
    let mut owned: Option<Vec<String>> = None;
    let mut rest = argv;
    let mut saw_env_split = false;
    for _ in 0..MAX_DEPTH {
        if let Some(buf) = owned.as_mut() {
            let Some(first) = buf.first() else { break };
            let name = base(first);
            if !is_wrapper(&name) || buf.len() < 2 {
                break;
            }
            if name == "env" && env_split_string(&buf[1..]).is_some() {
                saw_env_split = true;
            }
            let next = match normalize_wrapped(&name, &buf[1..]) {
                NormalizedTarget::Slice(slice) => slice.to_vec(),
                NormalizedTarget::Owned(vec) => vec,
                NormalizedTarget::Shell(script) => {
                    return (vec!["sh".to_string(), "-c".to_string(), script], saw_env_split);
                }
                NormalizedTarget::Done => break,
            };
            *buf = next;
        } else {
            let Some(first) = rest.first() else { break };
            let name = base(first);
            if !is_wrapper(&name) || rest.len() < 2 {
                break;
            }
            if name == "env" && env_split_string(&rest[1..]).is_some() {
                saw_env_split = true;
            }
            match normalize_wrapped(&name, &rest[1..]) {
                NormalizedTarget::Slice(slice) => rest = slice,
                NormalizedTarget::Owned(vec) => owned = Some(vec),
                NormalizedTarget::Shell(script) => {
                    return (vec!["sh".to_string(), "-c".to_string(), script], saw_env_split);
                }
                NormalizedTarget::Done => break,
            }
        }
    }
    (owned.unwrap_or_else(|| rest.to_vec()), saw_env_split)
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

pub(super) struct WrapperSpec<'a> {
    pub(super) short_valued: &'a [char],
    pub(super) short_opt_valued: &'a [char],
    pub(super) long_valued: &'a [&'a str],
    pub(super) long_valued_2: &'a [&'a str],
    pub(super) long_valued_3: &'a [&'a str],
    pub(super) long_all: &'a [&'a str],
    pub(super) env_assignments: bool,
    pub(super) allow_bare_dash: bool,
    pub(super) abort_on_short: &'a [char],
    pub(super) abort_on_long: &'a [&'a str],
    pub(super) record_short: &'a [char],
    pub(super) record_long: &'a [&'a str],
    pub(super) positional_skip: usize,
    pub(super) positional_skip_pred: Option<fn(&str) -> bool>,
    pub(super) stop_tokens: &'a [&'a str],
}

impl<'a> WrapperSpec<'a> {
    const fn empty() -> Self {
        Self {
            short_valued: &[],
            short_opt_valued: &[],
            long_valued: &[],
            long_valued_2: &[],
            long_valued_3: &[],
            long_all: &[],
            env_assignments: false,
            allow_bare_dash: false,
            abort_on_short: &[],
            abort_on_long: &[],
            record_short: &[],
            record_long: &[],
            positional_skip: 0,
            positional_skip_pred: None,
            stop_tokens: &[],
        }
    }
}

struct ScanResult {
    next_index: usize,
    aborted: bool,
    recorded_flag: bool,
    unrecognized_long: bool,
}

fn resolve_long_flag(
    raw_flag: &str,
    long_all: &[&str],
    long_valued: &[&str],
    long_valued_2: &[&str],
    long_valued_3: &[&str],
) -> (Option<String>, bool) {
    let Some(name) = raw_flag.strip_prefix("--") else {
        return (None, false);
    };
    if !long_all.is_empty() {
        return match gnu_long_option(long_all, name) {
            Some(resolved) => (Some(resolved.to_string()), true),
            None => (None, false),
        };
    }
    if long_valued.contains(&name) || long_valued_2.contains(&name) || long_valued_3.contains(&name) {
        return (Some(name.to_string()), true);
    }
    (None, false)
}

pub(super) fn is_setarch_arch(tok: &str) -> bool {
    if matches!(
        tok,
        "uname26"
            | "linux32"
            | "linux64"
            | "i386"
            | "i486"
            | "i586"
            | "i686"
            | "athlon"
            | "x86_64"
            | "x86"
            | "ia64"
            | "m68k"
            | "generic"
            | "32bit"
    ) {
        return true;
    }
    if [
        "arm",
        "aarch64",
        "ppc",
        "powerpc",
        "s390",
        "mips",
        "sparc",
        "riscv",
        "loongarch",
        "alpha",
        "parisc",
        "hppa",
        "tile",
    ]
    .iter()
    .any(|p| tok.starts_with(p))
    {
        return true;
    }
    // SuperH domains (`sh2`, `sh3`, `sh4`, `sh4a`, `sh64`, etc.), never bare `sh` or `shred`.
    tok.strip_prefix("sh").is_some_and(|rest| rest.as_bytes().first().is_some_and(u8::is_ascii_digit))
}

fn scan_wrapper_args(rest: &[String], spec: &WrapperSpec<'_>) -> ScanResult {
    let mut i = 0;
    let mut recorded = false;
    let mut unrecognized_long = false;
    let mut seen_dd = false;
    let mut positionals_skipped = 0;
    while let Some(a) = rest.get(i) {
        if spec.stop_tokens.contains(&a.as_str()) {
            break;
        }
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
                let (resolved, known_long) = resolve_long_flag(
                    &full_flag,
                    spec.long_all,
                    spec.long_valued,
                    spec.long_valued_2,
                    spec.long_valued_3,
                );
                let name = resolved.as_deref().unwrap_or(flag_part);
                if inline.is_none() && !known_long {
                    unrecognized_long = true;
                }
                if spec.abort_on_long.contains(&name) {
                    return ScanResult { next_index: i, aborted: true, recorded_flag: recorded, unrecognized_long };
                }
                if spec.record_long.contains(&name) {
                    recorded = true;
                }
                if inline.is_none() && spec.long_valued_3.contains(&name) {
                    i += 4;
                } else if inline.is_none() && spec.long_valued_2.contains(&name) {
                    i += 3;
                } else if inline.is_none() && spec.long_valued.contains(&name) {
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
                    if spec.abort_on_short.contains(&ch) {
                        return ScanResult { next_index: i, aborted: true, recorded_flag: recorded, unrecognized_long };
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
                    // Optional attached argument (`-m/proc/1/ns/mnt`, `-n1024`): consume the rest of this token.
                    if spec.short_opt_valued.contains(&ch) && byte_idx + ch.len_utf8() < short.len() {
                        break;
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
        if positionals_skipped < spec.positional_skip && spec.positional_skip_pred.is_none_or(|pred| pred(a)) {
            positionals_skipped += 1;
            i += 1;
            continue;
        }
        break;
    }
    ScanResult { next_index: i.min(rest.len()), aborted: false, recorded_flag: recorded, unrecognized_long }
}

struct ShellOptionScan {
    script: Option<String>,
    unrecognized_long: bool,
}

pub(super) struct ShellOptionSpec<'a> {
    pub(super) short_valued: &'a [char],
    pub(super) long_valued: &'a [&'a str],
    pub(super) long_all: &'a [&'static str],
    pub(super) cmd_shorts: &'a [char],
    pub(super) cmd_longs: &'a [&'a str],
    pub(super) allow_one_positional_before_cmd: bool,
    pub(super) forward_shell_after_dd: bool,
}

fn scan_shell_option(rest: &[String], spec: &ShellOptionSpec<'_>) -> ShellOptionScan {
    let mut i = 0;
    let mut skipped_pos = false;
    let mut unrecognized_long = false;
    while let Some(raw) = rest.get(i) {
        let a = script_operand(raw);
        if a == "--" {
            if spec.forward_shell_after_dd {
                let tail = &rest[i + 1..];
                let shell_args =
                    if !skipped_pos && tail.first().is_some_and(|u| !u.starts_with('-')) { &tail[1..] } else { tail };
                let script = extract_bash_c_script(shell_args).map(|s| script_operand(s).to_string());
                return ShellOptionScan { script, unrecognized_long };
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
                return ShellOptionScan { script, unrecognized_long };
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
                    return ShellOptionScan { script, unrecognized_long };
                }
                if spec.short_valued.contains(&ch) {
                    if byte_idx + ch.len_utf8() == short.len() {
                        advance = 2;
                    }
                    break;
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
    ShellOptionScan { script: None, unrecognized_long }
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

const SCRIPT_LONG: &[&str] = &[
    "log-in",
    "log-out",
    "log-io",
    "log-timing",
    "timing",
    "logging-format",
    "append",
    "command",
    "return",
    "flush",
    "force",
    "echo",
    "output-limit",
    "quiet",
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

const RUNUSER_LONG: &[&str] = &[
    "user",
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

pub(super) fn shell_option_spec(wrapper: &str) -> Option<ShellOptionSpec<'static>> {
    match wrapper {
        "flock" => Some(ShellOptionSpec {
            short_valued: &['w', 'E', 'c'],
            long_valued: &["timeout", "conflict-exit-code", "command"],
            long_all: FLOCK_LONG,
            cmd_shorts: &['c'],
            cmd_longs: &["command"],
            allow_one_positional_before_cmd: true,
            forward_shell_after_dd: false,
        }),
        "script" => Some(ShellOptionSpec {
            short_valued: &['I', 'O', 'B', 'T', 'm', 'E', 'o', 'c'],
            long_valued: &[
                "log-in",
                "log-out",
                "log-io",
                "log-timing",
                "logging-format",
                "echo",
                "output-limit",
                "command",
            ],
            long_all: SCRIPT_LONG,
            cmd_shorts: &['c'],
            cmd_longs: &["command"],
            allow_one_positional_before_cmd: true,
            forward_shell_after_dd: false,
        }),
        "su" => Some(ShellOptionSpec {
            short_valued: &['w', 'g', 'G', 'c', 's'],
            long_valued: &["whitelist-environment", "group", "supp-group", "command", "session-command", "shell"],
            long_all: SU_LONG,
            cmd_shorts: &['c'],
            cmd_longs: &["command", "session-command"],
            allow_one_positional_before_cmd: true,
            forward_shell_after_dd: true,
        }),
        "runuser" => Some(ShellOptionSpec {
            short_valued: &['u', 'w', 'g', 'G', 'c', 's'],
            long_valued: &[
                "user",
                "whitelist-environment",
                "group",
                "supp-group",
                "command",
                "session-command",
                "shell",
            ],
            long_all: RUNUSER_LONG,
            cmd_shorts: &['c'],
            cmd_longs: &["command", "session-command"],
            allow_one_positional_before_cmd: true,
            forward_shell_after_dd: true,
        }),
        _ => None,
    }
}

pub(super) fn wrapper_spec(wrapper: &str) -> Option<WrapperSpec<'static>> {
    match wrapper {
        "command" | "chronic" | "busybox" | "builtin" | "coproc" | "eatmydata" => Some(WrapperSpec::empty()),
        "nohup" => Some(WrapperSpec { long_all: &["help", "version"], ..WrapperSpec::empty() }),
        "setsid" => {
            Some(WrapperSpec { long_all: &["ctty", "fork", "help", "version", "wait"], ..WrapperSpec::empty() })
        }
        "env" => Some(env_wrapper_spec()),
        "sudo" => Some(WrapperSpec {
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
        "doas" => Some(WrapperSpec { short_valued: &['u', 'C'], ..WrapperSpec::empty() }),
        "nice" => Some(WrapperSpec {
            short_valued: &['n'],
            long_valued: &["adjustment"],
            long_all: &["adjustment", "help", "version"],
            ..WrapperSpec::empty()
        }),
        "timeout" => Some(WrapperSpec {
            short_valued: &['s', 'k'],
            long_valued: &["signal", "kill-after"],
            long_all: &["preserve-status", "foreground", "kill-after", "signal", "verbose", "help", "version"],
            ..WrapperSpec::empty()
        }),
        "xargs" => Some(WrapperSpec {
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
        "exec" => Some(WrapperSpec { short_valued: &['a'], ..WrapperSpec::empty() }),
        "stdbuf" => Some(WrapperSpec {
            short_valued: &['i', 'o', 'e'],
            long_valued: &["input", "output", "error"],
            long_all: &["error", "help", "input", "output", "version"],
            ..WrapperSpec::empty()
        }),
        "time" => Some(WrapperSpec {
            short_valued: &['f', 'o'],
            long_valued: &["format", "output"],
            long_all: &["append", "format", "help", "output", "portability", "quiet", "verbose", "version"],
            ..WrapperSpec::empty()
        }),
        "flock" => Some(WrapperSpec {
            short_valued: &['w', 'E', 'c'],
            long_valued: &["timeout", "conflict-exit-code", "command"],
            long_all: FLOCK_LONG,
            positional_skip: 1,
            ..WrapperSpec::empty()
        }),
        "ionice" => Some(WrapperSpec {
            short_valued: &['c', 'n', 'p', 'P', 'u'],
            long_valued: &["class", "classdata", "pid", "pgid", "uid"],
            long_all: &["class", "classdata", "pid", "pgid", "ignore", "uid", "help", "version"],
            abort_on_short: &['p', 'P', 'u'],
            abort_on_long: &["pid", "pgid", "uid"],
            ..WrapperSpec::empty()
        }),
        "taskset" => Some(WrapperSpec {
            long_all: &["all-tasks", "cpu-list", "help", "pid", "raw", "version"],
            abort_on_short: &['p'],
            abort_on_long: &["pid"],
            positional_skip: 1,
            ..WrapperSpec::empty()
        }),
        "chrt" => Some(WrapperSpec {
            short_valued: &['T', 'P', 'D'],
            long_valued: &["sched-runtime", "sched-period", "sched-deadline"],
            long_all: &[
                "all-tasks",
                "batch",
                "deadline",
                "fifo",
                "help",
                "idle",
                "max",
                "other",
                "pid",
                "reset-on-fork",
                "rr",
                "sched-deadline",
                "sched-period",
                "sched-runtime",
                "verbose",
                "version",
            ],
            abort_on_short: &['p', 'm'],
            abort_on_long: &["pid", "max"],
            positional_skip: 1,
            ..WrapperSpec::empty()
        }),
        "watch" => Some(WrapperSpec {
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
        "unshare" => Some(WrapperSpec {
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
        "systemd-run" => Some(WrapperSpec {
            short_valued: &['H', 'M', 'u', 'p', 'E'],
            long_valued: &[
                "description",
                "gid",
                "host",
                "machine",
                "nice",
                "on-active",
                "on-boot",
                "on-calendar",
                "on-startup",
                "on-unit-active",
                "on-unit-inactive",
                "path-property",
                "property",
                "service-type",
                "setenv",
                "slice",
                "socket-property",
                "timer-property",
                "uid",
                "unit",
                "working-directory",
            ],
            long_all: &[
                "collect",
                "description",
                "gid",
                "help",
                "host",
                "machine",
                "nice",
                "no-ask-password",
                "no-block",
                "on-active",
                "on-boot",
                "on-calendar",
                "on-clock-change",
                "on-startup",
                "on-timezone-change",
                "on-unit-active",
                "on-unit-inactive",
                "path-property",
                "pipe",
                "property",
                "pty",
                "quiet",
                "remain-after-exit",
                "same-dir",
                "scope",
                "send-sighup",
                "service-type",
                "setenv",
                "shell",
                "slice",
                "slice-inherit",
                "socket-property",
                "system",
                "timer-property",
                "uid",
                "unit",
                "user",
                "version",
                "wait",
                "working-directory",
            ],
            ..WrapperSpec::empty()
        }),
        "chroot" => Some(WrapperSpec {
            long_valued: &["userspec", "groups"],
            long_all: &["groups", "help", "skip-chdir", "userspec", "version"],
            positional_skip: 1,
            ..WrapperSpec::empty()
        }),
        "parallel" => Some(WrapperSpec {
            short_valued: &['j', 'P', 'n', 'N', 'L', 'I', 'J', 'E', 'S', 'C', 'd', 'a'],
            long_valued: &[
                "jobs",
                "max-procs",
                "max-args",
                "max-lines",
                "sshlogin",
                "sshloginfile",
                "slf",
                "workdir",
                "wd",
                "results",
                "res",
                "tagstring",
                "colsep",
                "delimiter",
                "tmux",
                "eta",
                "joblog",
                "retries",
                "delay",
                "timeout",
                "memfree",
                "limit",
                "load",
                "noswap",
                "nice",
                "arg-file",
                "basefile",
                "bf",
                "transferfile",
                "tf",
                "return",
                "cleanup",
                "env",
                "filter",
                "header",
                "pipepart",
                "block",
                "blocksize",
                "recstart",
                "recend",
                "rpl",
            ],
            long_all: &[
                "arg-file",
                "bar",
                "basefile",
                "bf",
                "bibtex",
                "block",
                "blocksize",
                "citation",
                "cleanup",
                "colsep",
                "delay",
                "delimiter",
                "dry-run",
                "env",
                "eta",
                "filter",
                "gnu",
                "group",
                "halt",
                "halt-on-error",
                "header",
                "help",
                "joblog",
                "jobs",
                "keep-order",
                "limit",
                "line-buffer",
                "linebuffer",
                "load",
                "max-args",
                "max-lines",
                "max-procs",
                "memfree",
                "nice",
                "no-run-if-empty",
                "noswap",
                "null",
                "pipe",
                "pipepart",
                "progress",
                "quiet",
                "quote",
                "recend",
                "recstart",
                "res",
                "results",
                "retries",
                "return",
                "rpl",
                "silent",
                "slf",
                "sshlogin",
                "sshloginfile",
                "tag",
                "tagstring",
                "tf",
                "timeout",
                "tmux",
                "tollefson",
                "transferfile",
                "tty",
                "ungroup",
                "use-cpus-instead-of-cores",
                "verbose",
                "version",
                "wd",
                "will-cite",
                "workdir",
                "xapply",
                "xargs",
            ],
            stop_tokens: &[":::", "::::"],
            ..WrapperSpec::empty()
        }),
        "strace" => Some(WrapperSpec {
            short_valued: &['a', 'b', 'e', 'E', 'I', 'O', 'o', 'p', 'P', 's', 'S', 'u', 'U', 'X'],
            long_valued: &[
                "attach",
                "columns",
                "const-print-style",
                "detach-on",
                "env",
                "fault",
                "inject",
                "interruptible",
                "output",
                "signal",
                "status",
                "string-limit",
                "summary-columns",
                "summary-sort-by",
                "summary-syscall-overhead",
                "trace",
                "trace-path",
                "user",
            ],
            long_all: &[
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
                "no-abbrev",
                "output",
                "output-append-mode",
                "output-separately",
                "quiet",
                "relative-timestamps",
                "seccomp-bpf",
                "signal",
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
                "trace",
                "trace-path",
                "user",
                "version",
            ],
            ..WrapperSpec::empty()
        }),
        "ltrace" => Some(WrapperSpec {
            short_valued: &['a', 'A', 'D', 'e', 'F', 'l', 'n', 'o', 'p', 's', 'u', 'w', 'x'],
            long_valued: &[
                "align", "arraylen", "config", "debug", "expr", "filter", "indent", "library", "output", "pid",
                "strsize", "username", "where",
            ],
            long_all: &[
                "align",
                "arraylen",
                "config",
                "debug",
                "demangle",
                "expr",
                "filter",
                "help",
                "indent",
                "instruction-pointer",
                "library",
                "no-signals",
                "output",
                "pid",
                "strsize",
                "syscalls",
                "username",
                "version",
                "where",
            ],
            ..WrapperSpec::empty()
        }),
        "nsenter" => Some(WrapperSpec {
            short_valued: &['t', 'S', 'G'],
            short_opt_valued: &['m', 'u', 'i', 'n', 'p', 'C', 'U', 'T', 'r', 'w'],
            long_valued: &["target", "setuid", "setgid"],
            long_all: &[
                "all",
                "cgroup",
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
        "rlwrap" => Some(WrapperSpec {
            short_valued: &['b', 'C', 'D', 'f', 'g', 'H', 'l', 'M', 'O', 'P', 'q', 's', 'S', 't', 'w', 'z'],
            long_valued: &[
                "break-chars",
                "command-name",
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
                "prompt-colour",
                "quote-characters",
                "set-term-name",
                "substitute-prompt",
                "wait-before-prompt",
            ],
            long_all: &[
                "always-readline",
                "ansi-color-aware",
                "break-chars",
                "case-insensitive",
                "command-name",
                "complete-filenames",
                "file",
                "filter",
                "forget-matching",
                "help",
                "histsize",
                "history-filename",
                "history-no-dupes",
                "logfile",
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
        "prlimit" => Some(WrapperSpec {
            short_valued: &['p', 'o'],
            short_opt_valued: &['c', 'd', 'e', 'f', 'i', 'l', 'm', 'n', 'q', 'r', 's', 't', 'u', 'v', 'x', 'y'],
            long_valued: &["pid", "output"],
            long_all: &[
                "as",
                "core",
                "cpu",
                "data",
                "fsize",
                "help",
                "locks",
                "memlock",
                "msgqueue",
                "nice",
                "nofile",
                "noheadings",
                "nproc",
                "output",
                "pid",
                "raw",
                "rss",
                "rtprio",
                "rttime",
                "sigpending",
                "stack",
                "verbose",
                "version",
            ],
            abort_on_short: &['p'],
            abort_on_long: &["pid"],
            ..WrapperSpec::empty()
        }),
        "setarch" | "linux64" | "linux32" | "x86_64" | "i386" | "i686" | "uname26" => Some(WrapperSpec {
            long_all: &[
                "32bit",
                "3gb",
                "4gb",
                "addr-compat-layout",
                "addr-no-randomize",
                "fdpic-funcptrs",
                "help",
                "list",
                "mmap-page-zero",
                "read-implies-exec",
                "short-inode",
                "sticky-timeouts",
                "uname-2.6",
                "verbose",
                "version",
                "whole-seconds",
            ],
            abort_on_long: &["list"],
            positional_skip: usize::from(wrapper == "setarch"),
            positional_skip_pred: (wrapper == "setarch").then_some(is_setarch_arch as fn(&str) -> bool),
            ..WrapperSpec::empty()
        }),
        "setpriv" => Some(WrapperSpec {
            long_valued: &[
                "ambient-caps",
                "apparmor-profile",
                "bounding-set",
                "egid",
                "euid",
                "groups",
                "inh-caps",
                "pdeathsig",
                "regid",
                "reuid",
                "rgid",
                "ruid",
                "securebits",
                "selinux-label",
            ],
            long_all: &[
                "ambient-caps",
                "apparmor-profile",
                "bounding-set",
                "clear-groups",
                "dump",
                "egid",
                "euid",
                "groups",
                "help",
                "inh-caps",
                "init-groups",
                "keep-groups",
                "nnp",
                "no-new-privs",
                "pdeathsig",
                "regid",
                "reset-env",
                "reuid",
                "rgid",
                "ruid",
                "securebits",
                "selinux-label",
                "version",
            ],
            abort_on_short: &['d'],
            abort_on_long: &["dump"],
            ..WrapperSpec::empty()
        }),
        "runuser" => Some(WrapperSpec {
            short_valued: &['u', 'w', 'g', 'G', 'c', 's'],
            long_valued: &[
                "user",
                "whitelist-environment",
                "group",
                "supp-group",
                "command",
                "session-command",
                "shell",
            ],
            long_all: RUNUSER_LONG,
            allow_bare_dash: true,
            ..WrapperSpec::empty()
        }),
        "pkexec" => Some(WrapperSpec {
            long_valued: &["user"],
            long_all: &["disable-internal-agent", "help", "keep-cwd", "user", "version"],
            ..WrapperSpec::empty()
        }),
        "firejail" => Some(WrapperSpec {
            long_all: &[
                "allow-debuggers",
                "allusers",
                "apparmor",
                "caps",
                "dbus-system",
                "dbus-user",
                "debug",
                "deterministic-exit-code",
                "disable-mnt",
                "help",
                "ignore",
                "ipc-namespace",
                "machine-id",
                "memory-deny-write-execute",
                "netfilter",
                "no3d",
                "noblacklist",
                "nodbus",
                "nodvd",
                "nogroups",
                "nonewprivs",
                "noprofile",
                "noroot",
                "nosound",
                "notv",
                "nou2f",
                "novideo",
                "nowheel",
                "overlay",
                "overlay-tmpfs",
                "private",
                "private-bin",
                "private-cwd",
                "private-dev",
                "private-etc",
                "private-home",
                "private-lib",
                "private-opt",
                "private-srv",
                "private-tmp",
                "quiet",
                "read-only",
                "read-write",
                "seccomp",
                "shell",
                "tracelog",
                "version",
                "writable-etc",
                "writable-run-user",
                "writable-var",
                "writable-var-log",
                "x11",
            ],
            ..WrapperSpec::empty()
        }),
        "bwrap" => Some(WrapperSpec {
            long_valued: &[
                "add-seccomp",
                "args",
                "block-fd",
                "cap-add",
                "cap-drop",
                "chdir",
                "dev",
                "dir",
                "exec-label",
                "file-label",
                "gid",
                "hostname",
                "info-fd",
                "json-status-fd",
                "lock-file",
                "mqueue",
                "overlay-src",
                "perms",
                "pidns",
                "proc",
                "remount-ro",
                "ro-overlay",
                "seccomp",
                "size",
                "sync-fd",
                "tmp-overlay",
                "tmpfs",
                "uid",
                "unsetenv",
                "userns",
                "userns-block-fd",
                "userns2",
            ],
            long_valued_2: &[
                "bind",
                "bind-data",
                "bind-fd",
                "bind-try",
                "chmod",
                "dev-bind",
                "dev-bind-try",
                "file",
                "ro-bind",
                "ro-bind-data",
                "ro-bind-fd",
                "ro-bind-try",
                "setenv",
                "symlink",
            ],
            long_valued_3: &["overlay"],
            long_all: &[
                "add-seccomp",
                "args",
                "as-pid-1",
                "assert-userns-disabled",
                "bind",
                "bind-data",
                "bind-fd",
                "bind-try",
                "block-fd",
                "cap-add",
                "cap-drop",
                "chdir",
                "chmod",
                "clearenv",
                "dev",
                "dev-bind",
                "dev-bind-try",
                "die-with-parent",
                "dir",
                "disable-userns",
                "exec-label",
                "file",
                "file-label",
                "gid",
                "help",
                "hostname",
                "info-fd",
                "json-status-fd",
                "level-prefix",
                "lock-file",
                "mqueue",
                "new-session",
                "overlay",
                "overlay-src",
                "perms",
                "pidns",
                "proc",
                "remount-ro",
                "ro-bind",
                "ro-bind-data",
                "ro-bind-fd",
                "ro-bind-try",
                "ro-overlay",
                "seccomp",
                "setenv",
                "share-net",
                "size",
                "symlink",
                "sync-fd",
                "tmp-overlay",
                "tmpfs",
                "uid",
                "unshare-all",
                "unshare-cgroup",
                "unshare-cgroup-try",
                "unshare-ipc",
                "unshare-net",
                "unshare-pid",
                "unshare-user",
                "unshare-user-try",
                "unshare-uts",
                "unsetenv",
                "userns",
                "userns-block-fd",
                "userns2",
                "version",
            ],
            ..WrapperSpec::empty()
        }),
        "numactl" => Some(WrapperSpec {
            short_valued: &['C', 'N', 'i', 'm', 'p'],
            long_valued: &[
                "cpunodebind",
                "file",
                "interleave",
                "length",
                "membind",
                "offset",
                "physcpubind",
                "preferred",
                "shm",
            ],
            long_all: &[
                "all",
                "balancing",
                "cpunodebind",
                "dump",
                "dump-nodes",
                "file",
                "hardware",
                "help",
                "huge",
                "interleave",
                "length",
                "localalloc",
                "membind",
                "offset",
                "physcpubind",
                "preferred",
                "shm",
                "show",
                "strict",
                "touch",
                "verify",
                "version",
            ],
            abort_on_short: &['H', 's'],
            abort_on_long: &["hardware", "show"],
            ..WrapperSpec::empty()
        }),
        "fakeroot" => Some(WrapperSpec {
            short_valued: &['l', 'f', 'i', 's', 'b'],
            long_valued: &["faked", "fd-base", "lib"],
            long_all: &["faked", "fd-base", "help", "lib", "unknown-is-real", "version"],
            ..WrapperSpec::empty()
        }),
        "dbus-run-session" => Some(WrapperSpec {
            long_valued: &["config-file", "dbus-daemon"],
            long_all: &["config-file", "dbus-daemon", "help", "version"],
            ..WrapperSpec::empty()
        }),
        "xvfb-run" => Some(WrapperSpec {
            short_valued: &['e', 'f', 'n', 'p', 's', 'w'],
            long_valued: &["auth-file", "error-file", "server-args", "server-num", "wait", "xauth-protocol"],
            long_all: &[
                "auth-file",
                "auto-display",
                "auto-servernum",
                "error-file",
                "help",
                "listen-tcp",
                "server-args",
                "server-num",
                "wait",
                "xauth-protocol",
            ],
            ..WrapperSpec::empty()
        }),
        "caffeinate" => Some(WrapperSpec { short_valued: &['t', 'w'], ..WrapperSpec::empty() }),
        "cpulimit" => Some(WrapperSpec {
            short_valued: &['l', 'p', 'e', 'P', 'c'],
            long_valued: &["cpu", "exe", "limit", "path", "pid"],
            long_all: &[
                "background",
                "cpu",
                "exe",
                "help",
                "include-children",
                "lazy",
                "limit",
                "monitor-forks",
                "path",
                "pid",
                "quiet",
                "verbose",
            ],
            abort_on_short: &['p', 'e', 'P'],
            abort_on_long: &["exe", "path", "pid"],
            ..WrapperSpec::empty()
        }),
        "faketime" => Some(WrapperSpec {
            long_all: &["exclude-monotonic", "follow-clock", "help", "multithreading", "verbose", "version"],
            positional_skip: 1,
            ..WrapperSpec::empty()
        }),
        "proxychains" | "proxychains4" => Some(WrapperSpec { short_valued: &['f'], ..WrapperSpec::empty() }),
        "torsocks" => Some(WrapperSpec {
            short_valued: &['u', 'p', 'a', 'P', 'c'],
            long_valued: &["address", "config", "pass", "port", "user"],
            long_all: &["address", "config", "debug", "help", "isolate", "pass", "port", "shell", "user", "version"],
            ..WrapperSpec::empty()
        }),
        "valgrind" => Some(WrapperSpec {
            long_all: &[
                "error-exitcode",
                "fair-sched",
                "help",
                "help-debug",
                "help-dyn-options",
                "leak-check",
                "quiet",
                "show-leak-kinds",
                "time-stamp",
                "trace-children",
                "track-fds",
                "track-origins",
                "undef-value-errors",
                "verbose",
                "version",
            ],
            ..WrapperSpec::empty()
        }),
        "cgexec" => Some(WrapperSpec {
            short_valued: &['g'],
            long_all: &["cancel-sticky", "help", "sticky"],
            ..WrapperSpec::empty()
        }),
        "systemd-inhibit" => Some(WrapperSpec {
            long_valued: &["what", "who", "why", "mode"],
            long_all: &["help", "list", "mode", "no-legend", "no-pager", "version", "what", "who", "why"],
            abort_on_long: &["list"],
            ..WrapperSpec::empty()
        }),
        "chpst" => Some(WrapperSpec {
            short_valued: &['u', 'U', 'b', 'e', 'm', 'd', 'o', 'p', 'f', 'c', 't', 'n', '/', 'C', 'l', 'L'],
            ..WrapperSpec::empty()
        }),
        "setuidgid" => Some(WrapperSpec { positional_skip: 1, ..WrapperSpec::empty() }),
        "flatpak-spawn" => Some(WrapperSpec {
            long_valued: &[
                "directory",
                "env",
                "env-fd",
                "unset-env",
                "forward-fd",
                "sandbox-expose",
                "sandbox-expose-ro",
                "sandbox-expose-path",
                "sandbox-expose-path-ro",
                "sandbox-a11y-own-name",
                "sandbox-flag",
            ],
            long_all: &[
                "clear-env",
                "directory",
                "env",
                "env-fd",
                "forward-fd",
                "help",
                "host",
                "latest-version",
                "no-network",
                "sandbox",
                "sandbox-a11y-own-name",
                "sandbox-expose",
                "sandbox-expose-path",
                "sandbox-expose-path-ro",
                "sandbox-expose-ro",
                "sandbox-flag",
                "unset-env",
                "verbose",
                "watch-bus",
            ],
            ..WrapperSpec::empty()
        }),
        "unbuffer" => Some(WrapperSpec::empty()),
        _ => None,
    }
}

enum IpFlag {
    Valued,
    Bool { is_all: bool },
}

fn ip_flag_kind(flag: &str) -> Option<IpFlag> {
    if flag.is_empty() {
        return None;
    }
    if matches!(flag, "4" | "6" | "M" | "B" | "0") {
        return Some(IpFlag::Bool { is_all: false });
    }
    if "all".starts_with(flag) {
        return Some(IpFlag::Bool { is_all: true });
    }
    if "netns".starts_with(flag) {
        return Some(IpFlag::Valued);
    }
    if "family".starts_with(flag) || "batch".starts_with(flag) || "loops".starts_with(flag) {
        return Some(IpFlag::Valued);
    }
    if flag.len() >= 2 && "rcvbuf".starts_with(flag) {
        return Some(IpFlag::Valued);
    }
    if "force".starts_with(flag)
        || "brief".starts_with(flag)
        || "resolve".starts_with(flag)
        || (flag.len() >= 2 && "tshort".starts_with(flag))
        || "timestamp".starts_with(flag)
        || "Version".starts_with(flag)
        || "statistics".starts_with(flag)
        || "stats".starts_with(flag)
        || "details".starts_with(flag)
        || "human-readable".starts_with(flag)
        || "iec".starts_with(flag)
        || "json".starts_with(flag)
        || "pretty".starts_with(flag)
        || "oneline".starts_with(flag)
        || "Numeric".starts_with(flag)
        || "color".starts_with(flag)
    {
        return Some(IpFlag::Bool { is_all: false });
    }
    None
}

fn is_ip_netns_obj(s: &str) -> bool {
    matches!(s, "ne" | "net" | "netn" | "netns")
}

fn is_ip_exec_cmd(s: &str) -> bool {
    matches!(s, "e" | "ex" | "exe" | "exec")
}

/// Skip optional `ip` flags and unwrap `ip [flags] netns exec [NAME] <cmd...>`.
pub(super) fn analyze_ip_netns_exec(rest: &[String]) -> Result<Option<usize>, &'static str> {
    let mut i = 0;
    let mut all_ns = false;
    while let Some(a) = rest.get(i) {
        if a == "--" {
            i += 1;
            break;
        }
        let Some(raw) = a.strip_prefix("--").or_else(|| a.strip_prefix('-')) else {
            break;
        };
        if raw.is_empty() {
            break;
        }
        let (flag, inline) = match raw.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (raw, None),
        };
        match ip_flag_kind(flag) {
            Some(IpFlag::Valued) => {
                i += if inline.is_some() { 1 } else { 2 };
            }
            Some(IpFlag::Bool { is_all }) => {
                if is_all {
                    all_ns = true;
                }
                i += 1;
            }
            None => return Err("unrecognized wrapper option"),
        }
    }
    if rest.get(i).is_some_and(|w| is_ip_netns_obj(w)) && rest.get(i + 1).is_some_and(|w| is_ip_exec_cmd(w)) {
        let cmd_idx = if all_ns { i + 2 } else { i + 3 };
        if rest.get(cmd_idx).is_some() {
            return Ok(Some(cmd_idx));
        }
    }
    Ok(None)
}

fn is_ast_grep_flag(tok: &str) -> bool {
    if let Some(long) = tok.strip_prefix("--") {
        let name = long.split_once('=').map_or(long, |(f, _)| f);
        return matches!(
            name,
            "pattern"
                | "selector"
                | "strictness"
                | "kind"
                | "rewrite"
                | "lang"
                | "debug-query"
                | "config"
                | "follow"
                | "custom-languages"
                | "no-ignore"
                | "stdin"
                | "globs"
                | "json"
                | "heading"
                | "color"
                | "format"
                | "report-style"
                | "rule"
                | "inline-rules"
                | "filter"
                | "interactive"
                | "update-all"
                | "context"
                | "before"
                | "after"
                | "threads"
                | "files"
                | "skip-snapshot-tests"
                | "snapshot-dir"
                | "include-metadata"
                | "inspect"
                | "help"
                | "version"
        );
    }
    if let Some(short) = tok.strip_prefix('-')
        && let Some(first) = short.chars().next()
    {
        return matches!(first, 'p' | 'l' | 'r' | 'k' | 'i' | 'U' | 'A' | 'B' | 'C' | 'h' | 'V');
    }
    false
}

/// Detect `ast-grep` (`sg`) CLI invocations so they are not unwrapped as shadow-utils `sg`.
pub(crate) fn is_ast_grep_invocation(rest: &[String]) -> bool {
    let Some(first) = rest.first().map(|s| script_operand(s)) else {
        return false;
    };
    if matches!(first, "run" | "scan" | "test" | "new" | "lsp" | "outline" | "completions" | "help") {
        return true;
    }
    if is_ast_grep_flag(first) {
        return true;
    }
    // `sg <path> --pattern ...` / `sg <path> -p ...` (single positional path before ast-grep flag, never `-c`).
    if !first.starts_with('-')
        && let Some(second) = rest.get(1).map(|s| script_operand(s))
        && is_ast_grep_flag(second)
    {
        return true;
    }
    false
}

/// Parse shadow-utils `sg [-] [group [[-c] command]]`, returning `Ok(None)` for `ast-grep` or
/// interactive subshell forms without a command operand.
pub(super) fn analyze_sg(rest: &[String]) -> Result<Option<String>, &'static str> {
    if is_ast_grep_invocation(rest) {
        return Ok(None);
    }
    let mut i = 0;
    let mut skipped_group = false;
    while let Some(raw) = rest.get(i) {
        let a = script_operand(raw);
        if a == "-" && !skipped_group {
            i += 1;
            continue;
        }
        if a == "-c" {
            return Ok(rest.get(i + 1).map(|s| script_operand(s).to_string()));
        }
        if let Some(inline) = a.strip_prefix("-c")
            && !inline.is_empty()
        {
            return Ok(Some(inline.to_string()));
        }
        if a.starts_with("--") {
            return Err("unrecognized wrapper option");
        }
        if a.starts_with('-') && a.len() > 1 {
            i += 1;
            continue;
        }
        if !skipped_group {
            skipped_group = true;
            i += 1;
            continue;
        }
        let joined = rest[i..].iter().map(|s| script_operand(s)).collect::<Vec<_>>().join(" ");
        return Ok(Some(joined));
    }
    Ok(None)
}

/// Skip optional flags and unwrap `direnv exec <dir> <cmd...>`.
pub(super) fn analyze_direnv_exec(rest: &[String]) -> Result<Option<usize>, &'static str> {
    let mut i = 0;
    if let Some(raw) = rest.get(i) {
        let a = script_operand(raw);
        if a == "--" {
            i += 1;
        } else if matches!(a, "--version" | "--help" | "-h") {
            return Ok(None);
        } else if a.starts_with('-') && a.len() > 1 {
            return Err("unrecognized wrapper option");
        }
    }
    if rest.get(i).is_some_and(|w| w == "exec") && rest.get(i + 1).is_some() && rest.get(i + 2).is_some() {
        return Ok(Some(i + 2));
    }
    Ok(None)
}

pub(super) enum MiseTarget {
    Exec(usize),
    ShellScript(String),
}

fn scan_mise_short_flags(
    rest: &[String],
    i: usize,
    short: &str,
    allow_cmd: bool,
) -> Result<Result<usize, Option<String>>, &'static str> {
    let mut advance = 1;
    for (byte_idx, ch) in short.char_indices() {
        if ch == 'c' {
            if allow_cmd {
                let after = byte_idx + ch.len_utf8();
                let script = if after < short.len() {
                    Some(short[after..].to_string())
                } else {
                    rest.get(i + 1).map(|s| script_operand(s).to_string())
                };
                return Ok(Err(script));
            }
            // Before `exec`/`x`, `-c` is `--continue-on-error`.
            continue;
        }
        if matches!(ch, 'C' | 'E' | 'j' | 'P') || (!allow_cmd && matches!(ch, 't' | 's')) {
            if byte_idx + ch.len_utf8() == short.len() {
                advance = 2;
            }
            break;
        }
        if !matches!(ch, 'q' | 'v' | 'y' | 'h') && !(!allow_cmd && matches!(ch, 'V' | 'f' | 'n')) {
            return Err("unrecognized wrapper option");
        }
    }
    Ok(Ok(i + advance))
}

/// Unwrap `mise [global-flags] exec|x [exec-flags] [TOOL@VERSION]... -- <cmd...>` or `-c <script>`.
pub(super) fn analyze_mise_exec(rest: &[String]) -> Result<Option<MiseTarget>, &'static str> {
    let mut i = 0;
    while let Some(raw) = rest.get(i) {
        let a = script_operand(raw);
        if a == "--" {
            i += 1;
            break;
        }
        if let Some(long) = a.strip_prefix("--") {
            let (flag, inline) = long.split_once('=').map_or((long, None), |(f, v)| (f, Some(v)));
            if matches!(flag, "cd" | "env" | "jobs" | "profile" | "log-level" | "tool" | "shell" | "output") {
                i += if inline.is_some() { 1 } else { 2 };
            } else if matches!(
                flag,
                "quiet"
                    | "verbose"
                    | "yes"
                    | "no-config"
                    | "no-env"
                    | "no-hooks"
                    | "raw"
                    | "locked"
                    | "silent"
                    | "help"
                    | "debug"
                    | "trace"
                    | "version"
                    | "continue-on-error"
                    | "force"
                    | "dry-run"
                    | "timings"
                    | "timing"
                    | "no-timings"
                    | "no-timing"
            ) {
                i += 1;
            } else {
                return Err("unrecognized wrapper option");
            }
            continue;
        }
        if let Some(short) = a.strip_prefix('-')
            && !short.is_empty()
        {
            match scan_mise_short_flags(rest, i, short, false)? {
                Ok(next_i) => i = next_i,
                Err(_) => unreachable!("global mise flags do not accept -c"),
            }
            continue;
        }
        break;
    }

    if !rest.get(i).is_some_and(|w| matches!(w.as_str(), "exec" | "x")) {
        return Ok(None);
    }
    i += 1;

    while let Some(raw) = rest.get(i) {
        let a = script_operand(raw);
        if a == "--" {
            return Ok(rest.get(i + 1).map(|_| MiseTarget::Exec(i + 1)));
        }
        if let Some(long) = a.strip_prefix("--") {
            let (flag, inline) = long.split_once('=').map_or((long, None), |(f, v)| (f, Some(v)));
            if flag == "command" {
                let script =
                    inline.map(str::to_string).or_else(|| rest.get(i + 1).map(|s| script_operand(s).to_string()));
                return Ok(script.map(MiseTarget::ShellScript));
            }
            if matches!(
                flag,
                "cd" | "env"
                    | "jobs"
                    | "profile"
                    | "log-level"
                    | "allow-env"
                    | "allow-net"
                    | "allow-connect-port"
                    | "allow-read"
                    | "allow-write"
                    | "allow-unix"
                    | "secrets"
            ) {
                i += if inline.is_some() { 1 } else { 2 };
            } else if matches!(
                flag,
                "deny-all"
                    | "deny-env"
                    | "deny-net"
                    | "deny-read"
                    | "deny-write"
                    | "deny-unix"
                    | "fresh-env"
                    | "no-deps"
                    | "raw"
                    | "secrets-all"
                    | "quiet"
                    | "verbose"
                    | "yes"
                    | "no-config"
                    | "no-env"
                    | "no-hooks"
                    | "locked"
                    | "silent"
                    | "help"
                    | "debug"
                    | "trace"
            ) {
                i += 1;
            } else {
                return Err("unrecognized wrapper option");
            }
            continue;
        }
        if let Some(short) = a.strip_prefix('-')
            && !short.is_empty()
        {
            match scan_mise_short_flags(rest, i, short, true)? {
                Ok(next_i) => i = next_i,
                Err(script) => return Ok(script.map(MiseTarget::ShellScript)),
            }
            continue;
        }
        // `[TOOL@VERSION]` positional before `--` or `-c`
        i += 1;
    }
    Ok(None)
}

/// Skip leading `gdb` options and unwrap `gdb [options] --args <cmd...>`.
pub(super) fn analyze_gdb_args(rest: &[String]) -> Result<Option<usize>, &'static str> {
    let mut i = 0;
    while let Some(raw) = rest.get(i) {
        let a = script_operand(raw);
        if matches!(a, "--args" | "-args") {
            return Ok(rest.get(i + 1).map(|_| i + 1));
        }
        if a == "--" {
            break;
        }
        // `gdb` uses `getopt_long_only`, so long options accept both `--flag` and `-flag` (with or without `=`).
        if let Some(opt) = a.strip_prefix("--").or_else(|| a.strip_prefix('-'))
            && !opt.is_empty()
        {
            let is_double = a.starts_with("--");
            let (flag, inline) = opt.split_once('=').map_or((opt, None), |(f, v)| (f, Some(v)));
            if matches!(
                flag,
                "core"
                    | "exec"
                    | "pid"
                    | "directory"
                    | "se"
                    | "symbols"
                    | "command"
                    | "init-command"
                    | "eval-command"
                    | "init-eval-command"
                    | "interpreter"
                    | "tty"
                    | "cd"
                    | "data-directory"
                    | "ex"
                    | "ix"
                    | "iex"
                    | "x"
            ) {
                i += if inline.is_some() { 1 } else { 2 };
            } else if matches!(
                flag,
                "nh" | "nx"
                    | "fullname"
                    | "nw"
                    | "tui"
                    | "dbx"
                    | "q"
                    | "quiet"
                    | "silent"
                    | "batch"
                    | "batch-silent"
                    | "return-child-result"
                    | "configuration"
                    | "help"
                    | "version"
                    | "readnow"
                    | "readnever"
                    | "write"
            ) {
                i += 1;
            } else if !is_double && inline.is_none() {
                let mut advance = 1;
                for (byte_idx, ch) in opt.char_indices() {
                    if matches!(ch, 'c' | 'e' | 'p' | 'd' | 's' | 'x' | 'b' | 'l' | 'D') {
                        if byte_idx + ch.len_utf8() == opt.len() {
                            advance = 2;
                        }
                        break;
                    }
                    if !matches!(ch, 'q' | 'w' | 'h' | 'v') {
                        return Err("unrecognized wrapper option");
                    }
                }
                i += advance;
            } else {
                return Err("unrecognized wrapper option");
            }
            continue;
        }
        break;
    }
    Ok(None)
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
        "coproc" => {
            let tail = if rest.first().is_some_and(|a| a == "{") {
                &rest[1..]
            } else if rest.get(1).is_some_and(|a| a == "{") {
                &rest[2..]
            } else {
                rest
            };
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
        "flock" | "runuser" => {
            let scan = scan_shell_option(rest, &shell_option_spec(wrapper).unwrap());
            if let Some(script) = scan.script {
                return WrappedTarget::ShellScript(script);
            }
            let spec = wrapper_spec(wrapper).unwrap();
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
        "script" | "su" => match scan_shell_option(rest, &shell_option_spec(wrapper).unwrap()).script {
            Some(script) => WrappedTarget::ShellScript(script),
            None => WrappedTarget::None,
        },
        "sg" => match analyze_sg(rest) {
            Ok(Some(script)) => WrappedTarget::ShellScript(script),
            Ok(None) | Err(_) => WrappedTarget::None,
        },
        "ip" => match analyze_ip_netns_exec(rest) {
            Ok(Some(idx)) => WrappedTarget::Exec(&rest[idx..]),
            Ok(None) | Err(_) => WrappedTarget::None,
        },
        "direnv" => match analyze_direnv_exec(rest) {
            Ok(Some(idx)) => WrappedTarget::Exec(&rest[idx..]),
            Ok(None) | Err(_) => WrappedTarget::None,
        },
        "mise" => match analyze_mise_exec(rest) {
            Ok(Some(MiseTarget::Exec(idx))) => WrappedTarget::Exec(&rest[idx..]),
            Ok(Some(MiseTarget::ShellScript(script))) => WrappedTarget::ShellScript(script),
            Ok(None) | Err(_) => WrappedTarget::None,
        },
        "gdb" => match analyze_gdb_args(rest) {
            Ok(Some(idx)) => WrappedTarget::Exec(&rest[idx..]),
            Ok(None) | Err(_) => WrappedTarget::None,
        },
        "parallel" => {
            let spec = wrapper_spec("parallel").unwrap();
            let r = scan_wrapper_args(rest, &spec);
            let rem = &rest[r.next_index..];
            if let Some(sep) = rem.iter().position(|a| matches!(a.as_str(), ":::" | "::::")) {
                WrappedTarget::Parallel { before: &rem[..sep], after: &rem[sep + 1..] }
            } else {
                WrappedTarget::Parallel { before: rem, after: &[] }
            }
        }
        other => {
            let Some(spec) = wrapper_spec(other) else {
                return WrappedTarget::None;
            };
            let r = scan_wrapper_args(rest, &spec);
            if r.aborted { WrappedTarget::None } else { WrappedTarget::Exec(&rest[r.next_index..]) }
        }
    }
}

enum WrapperStep {
    Owned(Vec<String>),
    Advance(usize),
    Done,
}

fn check_wrapper_step(cur: &[String]) -> Result<WrapperStep, &'static str> {
    let Some(first) = cur.first() else {
        return Ok(WrapperStep::Done);
    };
    let cmd = base(first);
    let args = &cur[1..];
    if cmd == "parallel"
        && args.iter().any(|a| matches!(a.as_str(), ":::" | "::::") || contains_parallel_placeholder(a))
    {
        return Err("`parallel` builds commands at run time");
    }
    if !is_wrapper(&cmd) || args.is_empty() {
        return Ok(WrapperStep::Done);
    }
    if matches!(cmd.as_str(), "ip" | "direnv" | "gdb") {
        let res = match cmd.as_str() {
            "ip" => analyze_ip_netns_exec(args),
            "direnv" => analyze_direnv_exec(args),
            "gdb" => analyze_gdb_args(args),
            _ => unreachable!(),
        };
        return match res {
            Ok(Some(idx)) => Ok(WrapperStep::Advance(1 + idx)),
            Ok(None) => Ok(WrapperStep::Done),
            Err(reason) => Err(reason),
        };
    }
    if cmd == "mise" {
        return match analyze_mise_exec(args) {
            Ok(Some(MiseTarget::Exec(idx))) => Ok(WrapperStep::Advance(1 + idx)),
            Ok(Some(MiseTarget::ShellScript(_))) | Ok(None) => Ok(WrapperStep::Done),
            Err(reason) => Err(reason),
        };
    }
    if cmd == "sg" {
        return analyze_sg(args).map(|_| WrapperStep::Done);
    }
    if let Some(sh_spec) = shell_option_spec(&cmd) {
        let scan = scan_shell_option(args, &sh_spec);
        if scan.unrecognized_long {
            return Err("unrecognized wrapper option");
        }
        if !matches!(cmd.as_str(), "flock" | "runuser") || scan.script.is_some() {
            return Ok(WrapperStep::Done);
        }
    } else if let Some(spec) = wrapper_spec(&cmd)
        && scan_wrapper_args(args, &spec).unrecognized_long
    {
        return Err("unrecognized wrapper option");
    }
    Ok(match analyze_wrapper(&cmd, args) {
        WrappedTarget::Exec(slice) => WrapperStep::Advance(cur.len() - slice.len()),
        WrappedTarget::ExecOwned(vec) => WrapperStep::Owned(vec),
        WrappedTarget::ShellScript(_) | WrappedTarget::Parallel { .. } | WrappedTarget::None => WrapperStep::Done,
    })
}

/// Detect wrapper constructs whose target commands are rewritten dynamically at run time (such as
/// GNU `parallel` with `:::`/`::::` or replacement placeholders) or whose unrecognized `--option`
/// could consume a separate value token, so `shellparse` marks them not analyzable.
pub(crate) fn wrapper_parse_problem(argv: &[String]) -> Option<&'static str> {
    let mut owned: Option<Vec<String>> = None;
    let mut rest = argv;
    for _ in 0..MAX_DEPTH {
        let step = match check_wrapper_step(owned.as_deref().unwrap_or(rest)) {
            Ok(s) => s,
            Err(reason) => return Some(reason),
        };
        match step {
            WrapperStep::Done => return None,
            WrapperStep::Owned(vec) => owned = Some(vec),
            WrapperStep::Advance(offset) => {
                if let Some(buf) = owned.as_mut() {
                    buf.drain(..offset);
                } else {
                    rest = &rest[offset..];
                }
            }
        }
    }
    None
}

/// Split GNU `env -S` / `--split-string` payload into arguments following coreutils rules
/// (whitespace and unquoted `\_` separate arguments; double quotes turn `\_` into spaces;
/// single quotes are literal; `\c` stops processing; unquoted `#` at word start begins a comment;
/// unquoted/double-quoted `$` marks dynamic expansion).
pub(super) fn split_env_split_string(payload: &str) -> Vec<String> {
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

pub(super) fn env_wrapper_spec() -> WrapperSpec<'static> {
    WrapperSpec {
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

/// Inspect leading `env` options for `-S` / `--split-string` (including GNU long-option prefix
/// abbreviations such as `--s` / `--split` and bundled short flags such as `-iS` or `-vS...`,
/// while ignoring non-`-S` value-taking flags like `-uS` or `--unset` and stopping at `--` or the
/// first operand/`NAME=VAL`). Returns `Some((payload_opt, tail_start_idx))` when `-S` appears
/// (`tail_start_idx` indexes trailing `env` args after the `-S` payload), or `None` when no
/// split-string option precedes the wrapped command.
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

/// Inspect leading `env` options for `-S` / `--split-string`, returning `Some(Some(payload))`,
/// `Some(None)` when `-S` has an empty/missing payload, or `None` when absent.
pub(crate) fn env_split_string(rest: &[String]) -> Option<Option<String>> {
    env_split_string_parts(rest).map(|(payload, _)| payload)
}
