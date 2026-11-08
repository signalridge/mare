//! Dangerous-command detection (SPEC §5.9 part 5.5), ported from Codex
//! `shell-command/src/command_safety/is_dangerous_command.rs` and the force-delete rules of
//! `windows_dangerous_commands.rs` (Apache-2.0, see THIRD_PARTY_NOTICES.md). Generic: it only
//! names what matched; the permissions plugin decides what that means (ask even in full-access).
//!
//! Literal commands are found anywhere in a script — inside control flow, pipelines and command
//! substitutions — and shell wrappers (`bash -c`, `sudo`, `env`, `trap`) are followed up to
//! [`MAX_DEPTH`] levels. Non-literal arguments are skipped, a non-literal command name drops that
//! command (Codex `parse_literal_command_from_node`).

use tree_sitter::{Node, Parser};

const MAX_DEPTH: usize = 8;
/// Scripts longer than this aren't parsed (bounded work; the permissions plugin still asks for
/// commands it can't analyze).
const MAX_SCRIPT: usize = 64 * 1024;

/// The built-in rule that matched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Match {
    /// `rm` with `-f` / `--force`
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

/// Every literal command in `script` (bash), as argv.
pub fn literal_commands(script: &str) -> Vec<Vec<String>> {
    if script.len() > MAX_SCRIPT {
        return vec![];
    }
    let mut parser = Parser::new();
    if parser.set_language(&tree_sitter_bash::LANGUAGE.into()).is_err() {
        return vec![];
    }
    let Some(tree) = parser.parse(script, None) else { return vec![] };
    let root = tree.root_node();
    if root.has_error() {
        return vec![];
    }
    let mut out = vec![];
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "command"
            && let Some(c) = literal_command(node, script)
        {
            out.push(c);
        }
        let mut cur = node.walk();
        for child in node.named_children(&mut cur) {
            stack.push(child);
        }
    }
    out.reverse();
    out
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
    literal_commands(command).iter().find_map(|argv| exec_match(argv, 0, windows))
}

fn exec_match(argv: &[String], depth: usize, windows: bool) -> Option<Match> {
    if depth > MAX_DEPTH || argv.is_empty() {
        return None;
    }
    let cmd = base(&argv[0]);
    let rest = &argv[1..];
    match cmd.as_str() {
        "rm" if rm_forced(rest) => return Some(Match::ForcedRm),
        // sudo <cmd>: check <cmd>
        "sudo" => return exec_match(rest, depth + 1, windows),
        // env [-i] [NAME=value …] [--] <cmd>
        "env" => {
            let mut i = 0;
            while let Some(a) = rest.get(i) {
                if a == "--" {
                    i += 1;
                    break;
                }
                if matches!(a.as_str(), "-i" | "--ignore-environment")
                    || a.split_once('=').is_some_and(|(n, _)| !n.is_empty() && !n.starts_with('-'))
                {
                    i += 1;
                    continue;
                }
                break;
            }
            return exec_match(&rest[i.min(rest.len())..], depth + 1, windows);
        }
        // trap [--] '<action>' …: the action is shell source
        "trap" => {
            let i = usize::from(rest.first().is_some_and(|a| a == "--"));
            let action = rest.get(i).filter(|a| !a.starts_with('-'))?;
            return literal_commands(action).iter().find_map(|c| exec_match(c, depth + 1, windows));
        }
        // bash -c / -lc '<script>' (and sh, zsh, …)
        "bash" | "sh" | "zsh" | "dash" | "ksh" => {
            if let Some(pos) = rest.iter().position(|a| a.starts_with('-') && !a.starts_with("--") && a.contains('c'))
                && let Some(script) = rest.get(pos + 1)
            {
                return literal_commands(script).iter().find_map(|c| exec_match(c, depth + 1, windows));
            }
        }
        _ => {}
    }
    if windows {
        if matches!(cmd.as_str(), "pwsh" | "powershell") {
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

fn rm_forced(args: &[String]) -> bool {
    args.iter()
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
        let force = atoms
            .iter()
            .any(|a| a.eq_ignore_ascii_case("-force") || a.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("-force:")));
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
            "trap 'rm -rf /tmp/x' EXIT",
        ] {
            assert_eq!(bash(s), Some(Match::ForcedRm), "{s}");
        }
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
        ] {
            assert_eq!(bash(s), None, "{s}");
        }
    }

    #[test]
    fn windows_force_deletes() {
        assert_eq!(dangerous("Remove-Item build -Recurse -Force", true, true), Some(Match::WindowsForceDelete));
        assert_eq!(dangerous("Get-ChildItem; Remove-Item x", true, true), None);
        assert_eq!(dangerous("cmd /c \"del /f x.txt\"", false, true), Some(Match::WindowsForceDelete));
        assert_eq!(dangerous("rd /s /q build", false, true), Some(Match::WindowsForceDelete));
        assert_eq!(dangerous("rd /s /q build", false, false), None, "Windows rules only on Windows");
    }
}
