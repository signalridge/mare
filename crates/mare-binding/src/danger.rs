//! Dangerous-command detection (SPEC §5.9 part 5.5), ported from Codex
//! `shell-command/src/command_safety/is_dangerous_command.rs` and the force-delete rules of
//! `windows_dangerous_commands.rs` (Apache-2.0, see THIRD_PARTY_NOTICES.md). Generic: it only
//! names what matched; the permissions plugin decides what that means (ask even in full-access).
//!
//! Literal commands are found anywhere in a script — inside control flow, pipelines and command
//! substitutions — and shell wrappers (`bash -c`, `sudo`, `env`, `trap`) are followed up to
//! [`MAX_DEPTH`] levels. Non-literal arguments are skipped, a non-literal command name drops that
//! command (Codex `parse_literal_command_from_node`).
//!
//! mare's addition (SPEC §5.9 part 5.5, after Claude Code; Codex has no equivalent): an `rm` whose
//! operand is an unexpanded variable or a command substitution (`rm "$DIR"`, `rm $(cat list)`,
//! ``rm `ls` ``) matches `forced_rm` even without `-f` — what it deletes can't be known up front.
//! Internally such an argument is kept as the [`DYN`] placeholder; [`literal_commands`] drops it.

use tree_sitter::{Node, Parser};

const MAX_DEPTH: usize = 8;
/// Scripts longer than this aren't parsed (bounded work; the permissions plugin still asks for
/// commands it can't analyze).
const MAX_SCRIPT: usize = 64 * 1024;
/// Placeholder for an argument whose value is only known at run time (`$VAR`, `${…}`, `$(…)`,
/// backquotes, `<(…)`). NUL can't occur in a real argv, so it never collides with a literal.
const DYN: &str = "\0dyn";

/// The built-in rule that matched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Match {
    /// `rm` with `-f` / `--force`, or whose operand is an unexpanded variable / substitution
    ForcedRm,
    /// Windows: `Remove-Item … -Force`, `del /f`, `rd /s /q` (cmd or PowerShell)
    WindowsForceDelete,
}

impl Match {
    pub fn name(self) -> &'static str {
        match self {
            Self::ForcedRm => "forced_rm",
            Self::WindowsForceDelete => "windows_force_delete",
        }
    }
}

/// Every literal command in `script` (bash), as argv (non-literal arguments left out).
pub fn literal_commands(script: &str) -> Vec<Vec<String>> {
    let mut cmds = parse_literal(script).unwrap_or_default();
    for c in &mut cmds {
        c.retain(|w| w != DYN);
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
            words.push(DYN.to_string());
        }
    }
    found.then_some(words)
}

fn literal_word(node: Node, src: &str) -> Option<String> {
    let text = || node.utf8_text(src.as_bytes()).ok().map(str::to_owned);
    match node.kind() {
        "word" | "number" => {
            let mut c = node.walk();
            node.named_children(&mut c).next().is_none().then(text).flatten()
        }
        "string" => {
            let mut c = node.walk();
            if node.named_children(&mut c).any(|p| p.kind() != "string_content") {
                return None;
            }
            Some(text()?.strip_prefix('"')?.strip_suffix('"')?.to_string())
        }
        "raw_string" => Some(text()?.strip_prefix('\'')?.strip_suffix('\'')?.to_string()),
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

/// An argument whose value comes from an expansion or substitution (redirects and other
/// non-argument children are not arguments).
fn dynamic(node: Node) -> bool {
    match node.kind() {
        "simple_expansion" | "expansion" | "command_substitution" | "process_substitution" => true,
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

/// The first built-in rule a command (as written for `shell`, "bash" or "powershell") matches.
/// `windows` turns on the Windows force-delete rules (on Windows, or for PowerShell).
pub fn dangerous(command: &str, powershell: bool, windows: bool) -> Option<Match> {
    if powershell {
        let words: Vec<String> =
            shlex::split(command).unwrap_or_else(|| command.split_whitespace().map(str::to_string).collect());
        return force_delete_cmdlet(&words).then_some(Match::WindowsForceDelete);
    }
    match parse_literal(command) {
        Some(cmds) => cmds.iter().find_map(|argv| exec_match(argv, 0, windows)),
        None => word_scan(command, windows),
    }
}

/// Evaluate the built-in dangerous-command rules against an already split `argv` vector.
pub fn dangerous_argv(argv: &[String], windows: bool) -> Option<Match> {
    exec_match(argv, 0, windows)
}

/// Fail-closed fallback for scripts that are too long or don't parse: plain words, split on
/// whitespace, quotes and shell punctuation, with no grammar. A forced delete is reported when
/// its pieces appear in the same `;`/`&`/`|`/newline-separated stretch; quoting can only make
/// this over-report, never hide a command.
fn word_scan(script: &str, windows: bool) -> Option<Match> {
    let head = &script[..script.floor_char_boundary(MAX_SCRIPT * 4)];
    // a backquote ends the segment before it: leave a `$` there so `rm `ls`` still shows an
    // expanded operand
    let head = head.replace('`', " $`");
    head.split([';', '&', '|', '\n', '\r', '(', ')', '`', '{', '}']).find_map(|seg| {
        let words: Vec<String> = seg
            .split(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '<' | '>'))
            .filter(|w| !w.is_empty())
            .map(|w| if w.contains('$') { DYN.to_string() } else { w.to_string() })
            .collect();
        (0..words.len()).find_map(|i| {
            exec_match(&words[i..], MAX_DEPTH, windows).filter(|_| {
                // only from a word that could be a command name
                i == 0 || !words[i - 1].starts_with('-')
            })
        })
    })
}

fn script_match(script: &str, depth: usize, windows: bool) -> Option<Match> {
    match parse_literal(script) {
        Some(cmds) => cmds.iter().find_map(|c| exec_match(c, depth + 1, windows)),
        None => word_scan(script, windows),
    }
}

fn exec_match(argv: &[String], depth: usize, windows: bool) -> Option<Match> {
    if depth > MAX_DEPTH || argv.is_empty() {
        return None;
    }
    let cmd = base(&argv[0]);
    let rest = &argv[1..];
    match cmd.as_str() {
        "rm" if rm_forced(rest) => return Some(Match::ForcedRm),
        // wrappers that run their operand: skip their own options (and option values), then
        // check the wrapped command
        _ if is_wrapper(&cmd) => {
            if let Some(i) = wrapped_start(&cmd, rest) {
                return exec_match(&rest[i.min(rest.len())..], depth + 1, windows);
            }
        }
        // find … -delete, find … -exec[dir] <cmd> … ;|+
        "find" => {
            if rest.iter().any(|a| a == "-delete") {
                return Some(Match::ForcedRm);
            }
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                if matches!(a.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir") {
                    let inner: Vec<String> =
                        it.by_ref().take_while(|w| !matches!(w.as_str(), ";" | "\\;" | "+")).cloned().collect();
                    if let Some(m) = exec_match(&inner, depth + 1, windows) {
                        return Some(m);
                    }
                }
            }
        }
        // trap [--] '<action>' …: the action is shell source
        "trap" => {
            let i = usize::from(rest.first().is_some_and(|a| a == "--"));
            let action = rest.get(i).filter(|a| !a.starts_with('-'))?;
            return script_match(action, depth, windows);
        }
        // bash -c / -lc / -c -- / -c -l '<script>' (and sh, zsh, …)
        "bash" | "sh" | "zsh" | "dash" | "ksh" | "ash" => {
            let mut saw_c = false;
            let mut script = None;
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                if a == "--" {
                    script = it.next();
                    break;
                }
                if a.starts_with('-') && a.len() > 1 {
                    if !a.starts_with("--") && a.contains('c') {
                        saw_c = true;
                    }
                    continue;
                }
                script = Some(a);
                break;
            }
            if saw_c && let Some(s) = script {
                return script_match(s, depth, windows);
            }
        }
        // pwsh / powershell run cross-platform (Linux/macOS/Windows) and support `-Force` deletes
        "pwsh" | "powershell" => {
            let script = rest
                .iter()
                .position(|a| matches!(a.to_ascii_lowercase().as_str(), "-command" | "-c"))
                .map(|p| rest[p + 1..].join(" "))
                .unwrap_or_else(|| rest.join(" "));
            let words =
                shlex::split(&script).unwrap_or_else(|| script.split_whitespace().map(str::to_string).collect());
            if force_delete_cmdlet(&words) {
                return Some(Match::WindowsForceDelete);
            }
        }
        _ => {}
    }
    if windows {
        if cmd == "cmd" && cmd_force_delete(rest) {
            return Some(Match::WindowsForceDelete);
        }
        let flag = |f: &str| rest.iter().any(|a| a.eq_ignore_ascii_case(f));
        if matches!(cmd.as_str(), "del" | "erase") && flag("/f") {
            return Some(Match::WindowsForceDelete);
        }
        if matches!(cmd.as_str(), "rd" | "rmdir") && flag("/s") && flag("/q") {
            return Some(Match::WindowsForceDelete);
        }
    }
    None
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

/// Index of the wrapped command in a wrapper's arguments: its options, the values of options
/// that take one, `NAME=value` (env) and the duration (timeout) are skipped. Returns `None` when
/// the invocation is not a command-execution wrapper (e.g. `command -v` / `command -V`).
fn wrapped_start(wrapper: &str, rest: &[String]) -> Option<usize> {
    if wrapper == "command" && is_command_query(rest) {
        return None;
    }
    let takes_value: &[&str] = match wrapper {
        "sudo" => &["-u", "-g", "-U", "-C", "-D", "-h", "-p", "-r", "-t", "-T", "--user", "--group"],
        "doas" => &["-u", "-C"],
        "env" => &["-u", "--unset", "-C", "--chdir", "-S", "--split-string"],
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
        if takes_value.contains(&a.as_str()) {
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

/// `-f` / `--force` before `--`, or any operand that is an unexpanded variable / substitution.
fn rm_forced(args: &[String]) -> bool {
    args.iter().any(|a| a == DYN)
        || args
            .iter()
            .take_while(|a| a.as_str() != "--")
            .any(|a| a == "--force" || a.strip_prefix('-').is_some_and(|f| !f.starts_with('-') && f.contains('f')))
}

/// `cmd /c del /f …`, `cmd /c rd /s /q …` (Codex `is_dangerous_cmd`, force-delete part).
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
    let body: Vec<String> = it.cloned().collect();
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

/// A delete cmdlet with `-Force` in the same segment (Codex `has_force_delete_cmdlet`).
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
            trimmed.eq_ignore_ascii_case("-force")
                || trimmed.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("-force:"))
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

    /// SPEC §5.9 part 5.5: a delete target that can't be resolved up front asks even without -f.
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
    }
}
