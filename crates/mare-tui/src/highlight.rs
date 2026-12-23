//! Syntax highlighting for code blocks and diffs (syntect, pure-Rust regex).

use std::sync::{Arc, OnceLock};

use rustc_hash::FxHashMap;
#[cfg(test)]
use rustc_hash::FxHashSet;
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme as SynTheme};
#[cfg(test)]
use syntect::parsing::syntax_definition::{Context, ContextReference, MatchOperation, MatchPattern, Pattern};
#[cfg(test)]
use syntect::parsing::{Regex as SynRegex, SyntaxDefinition};
use syntect::parsing::{SyntaxReference, SyntaxSet};

use super::style::*;

/// Curated grammars.
/// Regenerate with `cargo test gen_syntax_assets -- --ignored`.
const SYNTAX_DUMP: &[u8] = include_bytes!("../assets/syntaxes.packdump");
const THEME_DUMP: &[u8] = include_bytes!("../assets/theme.themedump");
/// The light flavor's syntax colors: `InspiredGitHub`, one of two_face's (bat's)
/// light themes, which syntect also bundles — dark-on-light colors with readable contrast on the
/// light `code_bg`. Regenerate with `cargo test gen_light_theme_asset -- --ignored`.
const LIGHT_THEME_DUMP: &[u8] = include_bytes!("../assets/theme-light.themedump");

/// Load the syntax set + theme ahead of time (called in the background at `ui/ready`), so the
/// first highlighted code block doesn't pay for deserialization.
pub fn preload() {
    let _ = syntax_set();
    let _ = default_syn_theme(false);
}

fn syntax_set() -> &'static SyntaxSet {
    static SS: OnceLock<SyntaxSet> = OnceLock::new();
    SS.get_or_init(|| syntect::dumps::from_uncompressed_data(SYNTAX_DUMP).expect("curated syntax dump"))
}

fn default_syn_theme(light: bool) -> Arc<SynTheme> {
    static TH: OnceLock<Arc<SynTheme>> = OnceLock::new();
    static LIGHT: OnceLock<Arc<SynTheme>> = OnceLock::new();
    if light {
        LIGHT.get_or_init(|| Arc::new(syntect::dumps::from_binary(LIGHT_THEME_DUMP))).clone()
    } else {
        TH.get_or_init(|| Arc::new(syntect::dumps::from_binary(THEME_DUMP))).clone()
    }
}

/// Whether the theme is a light flavor: code sits on a light card (`md.code_block`, else
/// `code_bg`), so syntax colors must be dark. Decided from the color itself, so any theme pack
/// (not only theme-default's 薄暮 Latte) gets the light syntax colors.
pub fn is_light(theme: &Theme) -> bool {
    let bg = theme.style("md.code_block").bg.or(theme.style("code_bg").bg);
    match bg {
        Some(Color::Rgb(r, g, b)) => {
            // relative luminance (sRGB weights, no gamma: enough to tell dark from light)
            0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32 > 140.0
        }
        _ => false,
    }
}

/// syntect's complete default grammar set (embedded compressed; loaded only for languages the
/// curated set doesn't cover).
fn full_syntax_set() -> &'static SyntaxSet {
    static FULL: OnceLock<SyntaxSet> = OnceLock::new();
    FULL.get_or_init(SyntaxSet::load_defaults_newlines)
}

fn find_in_full(lang: &str) -> Option<&'static SyntaxReference> {
    let token = lang.trim().split(|c: char| c.is_whitespace() || c == ',' || c == '{').next()?.trim_start_matches('.');
    if token.is_empty() {
        return None;
    }
    let ss = full_syntax_set();
    ss.find_syntax_by_token(token).or_else(|| ss.find_syntax_by_extension(&token.to_ascii_lowercase()))
}

#[cfg(test)]
fn substitute_backrefs(pat: &str, non_empty_mask: u16) -> String {
    let mut out = String::with_capacity(pat.len());
    let mut esc = false;
    for c in pat.chars() {
        if esc && c.is_ascii_digit() {
            let d = c.to_digit(10).expect("ascii digit") as u16;
            if (non_empty_mask & (1 << d)) != 0 {
                out.push('a');
            }
        } else if esc {
            out.push('\\');
            out.push(c);
        } else if c != '\\' {
            out.push(c);
        }
        esc = c == '\\' && !esc;
    }
    if esc {
        out.push('\\');
    }
    out
}

#[cfg(test)]
fn pattern_compiles(m: &MatchPattern) -> bool {
    let raw = m.regex.regex_str();
    if !m.has_captures {
        return SynRegex::try_compile(raw).is_none();
    }
    let mut digits = Vec::new();
    let mut esc = false;
    for c in raw.chars() {
        if esc && c.is_ascii_digit() {
            let d = c.to_digit(10).expect("ascii digit") as u16;
            if !digits.contains(&d) {
                digits.push(d);
            }
        }
        esc = c == '\\' && !esc;
    }
    for bits in 0..(1u32 << digits.len()) {
        let mut mask = 0u16;
        for (bit, &d) in digits.iter().enumerate() {
            if (bits & (1 << bit)) != 0 {
                mask |= 1 << d;
            }
        }
        if SynRegex::try_compile(&substitute_backrefs(raw, mask)).is_some() {
            return false;
        }
    }
    true
}

#[cfg(test)]
fn syntax_patterns_valid<'a>(ss: &'a SyntaxSet, defs: &'a [SyntaxDefinition], idx: usize) -> bool {
    let Some(def) = defs.get(idx) else {
        return false;
    };
    let mut stack: Vec<&'a Context> = def.contexts.values().collect();
    let mut seen_resolved = FxHashSet::default();
    fn enqueue<'a>(ss: &'a SyntaxSet, r: &ContextReference, stack: &mut Vec<&'a Context>, seen: &mut FxHashSet<usize>) {
        if let Ok(ctx) = r.resolve(ss)
            && seen.insert(ctx as *const Context as usize)
        {
            stack.push(ctx);
        }
    }
    while let Some(ctx) = stack.pop() {
        for pat in &ctx.patterns {
            match pat {
                Pattern::Match(m) => {
                    if !pattern_compiles(m) {
                        return false;
                    }
                    match &m.operation {
                        MatchOperation::Push(refs) | MatchOperation::Set(refs) => {
                            for r in refs {
                                enqueue(ss, r, &mut stack, &mut seen_resolved);
                            }
                        }
                        MatchOperation::Pop | MatchOperation::None => {}
                    }
                    if let Some(r) = &m.with_prototype {
                        enqueue(ss, r, &mut stack, &mut seen_resolved);
                    }
                }
                Pattern::Include(r) => enqueue(ss, r, &mut stack, &mut seen_resolved),
            }
        }
    }
    true
}

#[cfg(test)]
static VALIDATED_SYNTAXES: std::sync::Mutex<Option<FxHashMap<usize, bool>>> = std::sync::Mutex::new(None);
#[cfg(test)]
thread_local! {
    static TEST_SYNTAX_SET: std::cell::RefCell<Option<&'static SyntaxSet>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
static FULL_SYNTAX_SET_CLONE_VALIDATIONS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Both bundled static syntax sets are verified by `all_selectable_syntaxes_compile_every_pattern`,
/// so production never revalidates them (only test-injected sets are checked at runtime).
#[cfg(not(test))]
fn is_syntax_valid(_ss: &'static SyntaxSet, _syntax: &'static SyntaxReference) -> bool {
    true
}

#[cfg(test)]
fn is_syntax_valid(ss: &'static SyntaxSet, syntax: &'static SyntaxReference) -> bool {
    // Both bundled static syntax sets (curated packdump and syntect's defaults) are exhaustively
    // verified by `all_selectable_syntaxes_compile_every_pattern`; skip runtime `into_builder()`
    // cloning on them (~50-80ms per uncached grammar).
    if std::ptr::eq(ss, syntax_set()) || std::ptr::eq(ss, full_syntax_set()) {
        return true;
    }
    let key = syntax as *const SyntaxReference as usize;
    if let Some(&ok) = VALIDATED_SYNTAXES.lock().unwrap().as_ref().and_then(|m| m.get(&key)) {
        return ok;
    }
    let Some(idx) = ss.syntaxes().iter().position(|s| std::ptr::eq(s, syntax)) else {
        return false;
    };
    #[cfg(test)]
    if std::ptr::eq(ss, full_syntax_set()) {
        FULL_SYNTAX_SET_CLONE_VALIDATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    let defs = ss.clone().into_builder();
    let ok = syntax_patterns_valid(ss, defs.syntaxes(), idx);
    if !ok {
        tracing::warn!(
            syntax = syntax.name,
            scope = %syntax.scope,
            "disabling syntax with uncompilable regex; falling back to plain text"
        );
    }
    VALIDATED_SYNTAXES.lock().unwrap().get_or_insert_with(FxHashMap::default).insert(key, ok);
    ok
}

fn resolve_syntax(lang: &str) -> Option<(&'static SyntaxSet, &'static SyntaxReference)> {
    #[cfg(test)]
    if let Some(ss) = TEST_SYNTAX_SET.with(|slot| *slot.borrow()) {
        let token = lang.trim().split(|c: char| c.is_whitespace() || c == ',' || c == '{').next().unwrap_or("");
        if let Some(s) = ss.find_syntax_by_token(token) {
            return is_syntax_valid(ss, s).then_some((ss, s));
        }
    }
    let (ss, syntax) =
        find_syntax(lang).map(|s| (syntax_set(), s)).or_else(|| find_in_full(lang).map(|s| (full_syntax_set(), s)))?;
    is_syntax_valid(ss, syntax).then_some((ss, syntax))
}

/// Resolve a fence info string / extension / alias to a syntax.
pub fn find_syntax(lang: &str) -> Option<&'static SyntaxReference> {
    let ss = syntax_set();
    let token = lang
        .trim()
        .split(|c: char| c.is_whitespace() || c == ',' || c == '{')
        .next()
        .unwrap_or("")
        .trim_start_matches('.')
        .to_ascii_lowercase();
    if token.is_empty() {
        return None;
    }
    let mapped: &[&str] = match token.as_str() {
        "rs" | "rust" => &["rs"],
        "py" | "python" | "python3" => &["py"],
        "ts" | "typescript" | "mts" | "cts" => &["ts", "js"],
        "tsx" => &["tsx", "ts", "js"],
        "js" | "javascript" | "jsx" | "mjs" | "cjs" => &["js"],
        "sh" | "bash" | "zsh" | "shell" | "console" | "shellscript" | "fish" => &["sh"],
        "json" | "jsonc" | "json5" => &["json"],
        "toml" => &["toml"],
        "ini" | "cfg" | "properties" => &["properties"],
        "yaml" | "yml" => &["yaml"],
        "go" | "golang" => &["go"],
        "c" | "h" => &["c"],
        "cpp" | "c++" | "cc" | "cxx" | "hpp" | "hh" => &["cpp"],
        "md" | "markdown" => &["md"],
        "lua" | "luau" => &["lua"],
        "diff" | "patch" => &["diff"],
        "rb" | "ruby" => &["rb"],
        "java" => &["java"],
        "html" | "htm" | "xml" | "svg" => &["html", "xml"],
        "css" | "scss" => &["css"],
        "sql" => &["sql"],
        "make" | "makefile" => &["make"],
        _ => &[],
    };
    for ext in mapped {
        if let Some(s) = ss.find_syntax_by_extension(ext) {
            return Some(s);
        }
    }
    ss.find_syntax_by_token(&token).or_else(|| ss.find_syntax_by_extension(&token)).or_else(|| {
        // grammars without extensions (e.g. "Diff (Basic)"): match by scope
        let names = [format!("source.{token}"), format!("text.{token}")];
        let alias = if token == "patch" { "source.diff".to_string() } else { String::new() };
        ss.syntaxes().iter().find(|s| {
            let sc = s.scope.build_string();
            names.contains(&sc) || sc == alias
        })
    })
}

// Bat/syntect ANSI theme encoding: alpha 0 carries a palette index; alpha 1 is terminal default.
fn convert_color(c: syntect::highlighting::Color) -> Color {
    match c.a {
        0 => Color::Ansi(c.r),
        1 => Color::Reset,
        _ => Color::Rgb(c.r, c.g, c.b),
    }
}

fn selected_theme(theme: &Theme, light: bool) -> Arc<SynTheme> {
    static THEMES: std::sync::Mutex<Option<lru::LruCache<String, Arc<SynTheme>>>> = std::sync::Mutex::new(None);
    let Some(document) = &theme.syntax else {
        return default_syn_theme(light);
    };
    let mut cache = THEMES.lock().unwrap();
    let cache = cache.get_or_insert_with(|| lru::LruCache::new(std::num::NonZeroUsize::new(16).unwrap()));
    if let Some(theme) = cache.get(document) {
        return theme.clone();
    }
    let parsed = syntect::highlighting::ThemeSet::load_from_reader(&mut std::io::Cursor::new(document.as_bytes()))
        .map(Arc::new)
        .unwrap_or_else(|_| default_syn_theme(light));
    cache.put(document.clone(), parsed.clone());
    parsed
}

fn identity(theme: &Theme) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    mare_shared::style::theme_gen().hash(&mut h);
    theme.syntax.hash(&mut h);
    theme.styles.len().hash(&mut h);
    for key in [
        "md.code_block",
        "MareCodeBlock",
        "MareText",
        "MareMuted",
        "MareDiffAddText",
        "MareDiffDeleteText",
        "MareAccent",
    ] {
        theme.style(key).hash(&mut h);
    }
    h.finish()
}

fn scope_style_with(selected: &SynTheme, scopes: &[&str], fallback: Style) -> Style {
    let highlighter = syntect::highlighting::Highlighter::new(selected);
    let mut style = fallback;
    for name in scopes {
        let Ok(scope) = syntect::parsing::Scope::new(name) else {
            continue;
        };
        let modifier = highlighter.style_mod_for_stack(&[scope]);
        if modifier.foreground.is_none() && modifier.background.is_none() && modifier.font_style.is_none() {
            continue;
        }
        if let Some(fg) = modifier.foreground {
            style.fg = Some(convert_color(fg));
        }
        if let Some(bg) = modifier.background {
            style.bg = Some(convert_color(bg));
        }
        if let Some(font) = modifier.font_style {
            style.bold = font.contains(FontStyle::BOLD);
            style.italic = font.contains(FontStyle::ITALIC);
            style.underline = font.contains(FontStyle::UNDERLINE);
        }
        break;
    }
    style
}

/// Resolve the first explicitly styled scope, preserving UI defaults for unspecified fields.
pub(crate) fn scope_style(theme: &Theme, scopes: &[&str], fallback: Style) -> Style {
    if theme.syntax.is_none() {
        return fallback;
    }
    let selected = selected_theme(theme, is_light(theme));
    scope_style_with(&selected, scopes, fallback)
}

fn diff_one_line_with(raw: &str, theme: &Theme, resolve_scope: impl FnOnce(&[&str], Style) -> Style) -> Line {
    let l = expand_tabs(raw.trim_end_matches(['\n', '\r']));
    let st = if l.starts_with("+++") || l.starts_with("---") {
        theme.fg("MareMuted").bold()
    } else if l.starts_with('+') {
        theme.fg("MareDiffAddText")
    } else if l.starts_with('-') {
        theme.fg("MareDiffDeleteText")
    } else if l.starts_with("@@") {
        theme.fg("MareAccent")
    } else {
        theme.fg("MareText")
    };
    let scopes: &[&str] = if l.starts_with("+++") || l.starts_with("---") {
        &["meta.diff.header"]
    } else if l.starts_with('+') {
        &["markup.inserted", "diff.inserted"]
    } else if l.starts_with('-') {
        &["markup.deleted", "diff.deleted"]
    } else if l.starts_with("@@") {
        &["meta.diff.range"]
    } else {
        &["source.diff"]
    };
    let mut st = resolve_scope(scopes, st);
    if st.bg == Some(Color::Reset) {
        st.bg = None;
    }
    Line::styled(l, st)
}

fn diff_one_line(raw: &str, theme: &Theme) -> Line {
    diff_one_line_with(raw, theme, |scopes, st| scope_style(theme, scopes, st))
}

/// Unified-diff fences: colored by line prefix (no grammar needed).
fn diff_lines(code: &str, theme: &Theme) -> Vec<Line> {
    code.lines().map(|l| diff_one_line(l, theme)).collect()
}

fn plain_lines(code: &str, theme: &Theme) -> Vec<Line> {
    let st = theme.fg("text");
    code.lines().map(|l| Line::styled(expand_tabs(l), st)).collect()
}

/// Highlight a code snippet into lines. Background colors from the syntect theme are dropped.
/// Highlighting is cached by (content hash, language) in a bounded LRU (256 blocks):
/// streaming re-renders the same code block
/// every frame, and syntect is the expensive part. A full cache evicts only its least recently
/// used entry — never everything at once.
static CACHE: std::sync::Mutex<Option<lru::LruCache<u64, std::sync::Arc<Vec<Line>>>>> = std::sync::Mutex::new(None);
/// Highlight cache size (code blocks).
const CACHE_CAP: std::num::NonZeroUsize = std::num::NonZeroUsize::new(256).unwrap();

/// Skip syntect highlighting for inputs larger than 512 KiB.
pub(crate) const MAX_HIGHLIGHT_BYTES: usize = 512 * 1024;
/// Skip syntect highlighting for inputs with more than 10,000 lines.
pub(crate) const MAX_HIGHLIGHT_LINES: usize = 10_000;
/// Skip syntect highlighting when any single line exceeds 4 KiB (minified JS/JSON/SVG).
pub(crate) const MAX_HIGHLIGHT_LINE_BYTES: usize = 4 * 1024;

pub(crate) fn exceeds_aggregate_highlight_limits(total_bytes: usize, total_lines: usize) -> bool {
    total_bytes > MAX_HIGHLIGHT_BYTES || total_lines > MAX_HIGHLIGHT_LINES
}

pub(crate) fn exceeds_highlight_limits(code: &str) -> bool {
    if code.len() > MAX_HIGHLIGHT_BYTES {
        return true;
    }
    let mut lines = 0usize;
    for raw in code.split_inclusive('\n') {
        lines += 1;
        if lines > MAX_HIGHLIGHT_LINES || raw.trim_end_matches(['\n', '\r']).len() > MAX_HIGHLIGHT_LINE_BYTES {
            return true;
        }
    }
    false
}

pub fn highlight(code: &str, lang: &str, theme: &Theme) -> Vec<Line> {
    use std::hash::{Hash, Hasher};
    if exceeds_highlight_limits(code) {
        return plain_lines(code, theme);
    }
    let light = is_light(theme);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    code.hash(&mut h);
    lang.hash(&mut h);
    identity(theme).hash(&mut h);
    let key = h.finish();
    if let Some(hit) = CACHE.lock().unwrap().as_mut().and_then(|c| c.get(&key).cloned()) {
        // callers restyle / wrap the lines, so they get their own copy of the shared result
        return hit.as_ref().clone();
    }
    let lines = highlight_uncached(code, lang, theme, light);
    let mut g = CACHE.lock().unwrap();
    g.get_or_insert_with(|| lru::LruCache::new(CACHE_CAP)).put(key, std::sync::Arc::new(lines.clone()));
    lines
}

fn highlight_uncached(code: &str, lang: &str, theme: &Theme, light: bool) -> Vec<Line> {
    if exceeds_highlight_limits(code) {
        return plain_lines(code, theme);
    }
    if matches!(lang.trim().to_ascii_lowercase().as_str(), "diff" | "patch" | "udiff") {
        return diff_lines(code, theme);
    }
    // curated set first; rare languages fall back to syntect's full (compressed, embedded) set,
    // decompressed on first use; syntaxes with uncompilable patterns degrade to plain text
    let Some((ss, syntax)) = resolve_syntax(lang) else {
        return plain_lines(code, theme);
    };
    let selected = selected_theme(theme, light);
    let mut h = HighlightLines::new(syntax, &selected);
    code.split_inclusive('\n').map(|raw| highlight_one(&mut h, ss, raw)).collect()
}

fn highlight_one(h: &mut HighlightLines<'_>, ss: &SyntaxSet, raw: &str) -> Line {
    let line_src = expand_tabs(raw);
    match h.highlight_line(&line_src, ss) {
        Ok(regions) => {
            let mut line = Line::empty();
            for (st, text) in regions {
                let text = text.trim_end_matches(['\n', '\r']);
                if text.is_empty() {
                    continue;
                }
                let mut s = Style::new().fg(convert_color(st.foreground));
                if st.font_style.contains(FontStyle::BOLD) {
                    s = s.bold();
                }
                if st.font_style.contains(FontStyle::ITALIC) {
                    s = s.italic();
                }
                line.push(Span::styled(text, s));
            }
            line
        }
        Err(_) => Line::raw(line_src.trim_end_matches(['\n', '\r'])),
    }
}

/// Per-stream highlighter for an append-only, still-open code block.
#[derive(Default)]
pub(crate) struct StreamingHighlight {
    active: Option<HighlightCheckpoint>,
}

enum CheckpointKind {
    Syntect { set: &'static SyntaxSet, state: (syntect::highlighting::HighlightState, syntect::parsing::ParseState) },
    Plain(Style),
    Diff,
}

struct HighlightCheckpoint {
    lang: String,
    identity: u64,
    source: String,
    known_append_only: bool,
    completed: usize,
    kind: CheckpointKind,
    lines: Vec<Line>,
}

impl StreamingHighlight {
    /// Incrementally highlight `code` for an open fence, returning the cached completed lines slice
    /// and an optional incomplete trailing line. When `known_append` is true (caller guarantees
    /// `code` is an append-only `\n`-only extension), avoids storing/scanning `source`.
    pub(crate) fn update(
        &mut self,
        code: &str,
        lang: &str,
        theme: &Theme,
        known_append: bool,
    ) -> (&[Line], Option<Line>) {
        let id = identity(theme);
        let is_diff = matches!(lang.trim().to_ascii_lowercase().as_str(), "diff" | "patch" | "udiff");
        let fresh = self.active.as_ref().is_some_and(|c| {
            c.lang == lang
                && c.identity == id
                && if known_append {
                    c.known_append_only
                        && code.len() >= c.completed
                        && (c.completed == 0 || code.as_bytes()[c.completed - 1] == b'\n')
                } else {
                    !c.known_append_only && code.starts_with(&c.source)
                }
        });
        if !fresh {
            let kind = if is_diff {
                CheckpointKind::Diff
            } else if exceeds_highlight_limits(code) {
                CheckpointKind::Plain(theme.fg("text"))
            } else {
                match resolve_syntax(lang) {
                    Some((set, syntax)) => {
                        let selected = selected_theme(theme, is_light(theme));
                        let state = HighlightLines::new(syntax, &selected).state();
                        CheckpointKind::Syntect { set, state }
                    }
                    None => CheckpointKind::Plain(theme.fg("text")),
                }
            };
            self.active = Some(HighlightCheckpoint {
                lang: lang.to_owned(),
                identity: id,
                source: String::new(),
                known_append_only: known_append,
                completed: 0,
                kind,
                lines: Vec::new(),
            });
        }
        let c = self.active.as_mut().expect("initialized above");
        let end = code.rfind('\n').map_or(0, |n| n + 1);
        let light = is_light(theme);
        if matches!(c.kind, CheckpointKind::Syntect { .. }) {
            let new_completed_exceeds = code.len() > MAX_HIGHLIGHT_BYTES || {
                let mut total_lines = c.lines.len();
                code[c.completed..end].split_inclusive('\n').any(|raw| {
                    total_lines += 1;
                    total_lines > MAX_HIGHLIGHT_LINES
                        || raw.trim_end_matches(['\n', '\r']).len() > MAX_HIGHLIGHT_LINE_BYTES
                })
            };
            if new_completed_exceeds {
                let st = theme.fg("text");
                c.kind = CheckpointKind::Plain(st);
                c.lines = code[..end]
                    .split_inclusive('\n')
                    .map(|raw| Line::styled(expand_tabs(raw.trim_end_matches(['\n', '\r'])), st))
                    .collect();
                c.completed = end;
            }
        }
        match &mut c.kind {
            CheckpointKind::Syntect { set, state } => {
                let selected = selected_theme(theme, light);
                if c.completed < end {
                    let mut h = HighlightLines::from_state(&selected, state.0.clone(), state.1.clone());
                    for raw in code[c.completed..end].split_inclusive('\n') {
                        c.lines.push(highlight_one(&mut h, set, raw));
                    }
                    *state = h.state();
                    c.completed = end;
                }
                if !known_append {
                    c.source.push_str(&code[c.source.len()..]);
                }
                let tail = (end < code.len()).then(|| {
                    let raw_tail = &code[end..];
                    if raw_tail.trim_end_matches(['\n', '\r']).len() > MAX_HIGHLIGHT_LINE_BYTES
                        || c.lines.len() >= MAX_HIGHLIGHT_LINES
                    {
                        Line::styled(expand_tabs(raw_tail.trim_end_matches(['\n', '\r'])), theme.fg("text"))
                    } else {
                        let mut h = HighlightLines::from_state(&selected, state.0.clone(), state.1.clone());
                        highlight_one(&mut h, set, raw_tail)
                    }
                });
                (&c.lines, tail)
            }
            CheckpointKind::Plain(st) => {
                let st = *st;
                if c.completed < end {
                    for raw in code[c.completed..end].split_inclusive('\n') {
                        c.lines.push(Line::styled(expand_tabs(raw.trim_end_matches(['\n', '\r'])), st));
                    }
                    c.completed = end;
                }
                if !known_append {
                    c.source.push_str(&code[c.source.len()..]);
                }
                let tail = (end < code.len())
                    .then(|| Line::styled(expand_tabs(code[end..].trim_end_matches(['\n', '\r'])), st));
                (&c.lines, tail)
            }
            CheckpointKind::Diff => {
                if c.completed < end {
                    for raw in code[c.completed..end].split_inclusive('\n') {
                        c.lines.push(diff_one_line(raw, theme));
                    }
                    c.completed = end;
                }
                if !known_append {
                    c.source.push_str(&code[c.source.len()..]);
                }
                let tail = (end < code.len()).then(|| diff_one_line(&code[end..], theme));
                (&c.lines, tail)
            }
        }
    }

    pub(crate) fn highlight(&mut self, code: &str, lang: &str, theme: &Theme) -> Vec<Line> {
        if matches!(lang.trim().to_ascii_lowercase().as_str(), "diff" | "patch" | "udiff")
            || exceeds_highlight_limits(code)
            || resolve_syntax(lang).is_none()
        {
            self.active = None;
            return highlight(code, lang, theme);
        }
        let (completed, tail) = self.update(code, lang, theme, false);
        let mut lines = Vec::with_capacity(completed.len() + usize::from(tail.is_some()));
        lines.extend(completed.iter().cloned());
        if let Some(tl) = tail {
            lines.push(tl);
        }
        lines
    }
}

fn is_diff_lang(lang: &str) -> bool {
    matches!(lang.trim().to_ascii_lowercase().as_str(), "diff" | "patch" | "udiff")
}

fn lang_for_path(path: &str) -> &str {
    let ext = std::path::Path::new(path).extension().and_then(|e| e.to_str()).unwrap_or("");
    let name = std::path::Path::new(path).file_name().and_then(|e| e.to_str()).unwrap_or("");
    if ext.is_empty() { name } else { ext }
}

#[derive(Clone, Copy)]
enum ResolvedPathSyntax {
    Plain,
    Diff,
    Syntect(&'static SyntaxSet, &'static SyntaxReference),
}

/// Per-diff syntax and theme lookup state. Resolves theme + path grammars once per diff block and
/// highlights individual lines directly without inserting line-granularity entries into `CACHE`.
pub(crate) struct DiffSyntaxContext<'t> {
    theme: &'t Theme,
    light: bool,
    selected: Option<Arc<SynTheme>>,
    by_lang: FxHashMap<String, ResolvedPathSyntax>,
}

impl<'t> DiffSyntaxContext<'t> {
    pub(crate) fn new(theme: &'t Theme) -> Self {
        Self { theme, light: is_light(theme), selected: None, by_lang: FxHashMap::default() }
    }

    fn selected_theme(&mut self) -> Arc<SynTheme> {
        if let Some(s) = &self.selected {
            return s.clone();
        }
        let s = selected_theme(self.theme, self.light);
        self.selected = Some(s.clone());
        s
    }

    pub(crate) fn scope_style(&mut self, scopes: &[&str], fallback: Style) -> Style {
        if self.theme.syntax.is_none() || scopes.is_empty() {
            return fallback;
        }
        let selected = self.selected_theme();
        scope_style_with(&selected, scopes, fallback)
    }

    fn resolve_path_syntax(&mut self, path: &str) -> ResolvedPathSyntax {
        let lang = lang_for_path(path);
        if let Some(&cached) = self.by_lang.get(lang) {
            return cached;
        }
        let resolved = if is_diff_lang(lang) {
            ResolvedPathSyntax::Diff
        } else if let Some((ss, syntax)) = resolve_syntax(lang) {
            ResolvedPathSyntax::Syntect(ss, syntax)
        } else {
            ResolvedPathSyntax::Plain
        };
        self.by_lang.insert(lang.to_owned(), resolved);
        resolved
    }

    pub(crate) fn highlight_line(&mut self, line: &str, path: &str) -> Line {
        if line.is_empty() {
            return Line::default();
        }
        if line.trim_end_matches(['\n', '\r']).len() > MAX_HIGHLIGHT_LINE_BYTES {
            return Line::styled(expand_tabs(line.trim_end_matches(['\n', '\r'])), self.theme.fg("text"));
        }
        match self.resolve_path_syntax(path) {
            ResolvedPathSyntax::Diff => {
                let theme = self.theme;
                let selected = theme.syntax.is_some().then(|| self.selected_theme());
                diff_one_line_with(line, theme, |scopes, fallback| match selected.as_ref() {
                    Some(sel) => scope_style_with(sel, scopes, fallback),
                    None => fallback,
                })
            }
            ResolvedPathSyntax::Plain => {
                Line::styled(expand_tabs(line.trim_end_matches(['\n', '\r'])), self.theme.fg("text"))
            }
            ResolvedPathSyntax::Syntect(ss, syntax) => {
                let selected = self.selected_theme();
                let mut h = HighlightLines::new(syntax, &selected);
                highlight_one(&mut h, ss, line)
            }
        }
    }
}

/// Highlight a single line using the syntax guessed from a file path (stateless; good enough for diffs).
pub fn highlight_line_for_path(line: &str, path: &str, theme: &Theme) -> Line {
    DiffSyntaxContext::new(theme).highlight_line(line, path)
}

#[cfg(test)]
pub(crate) fn cache_len() -> usize {
    CACHE.lock().unwrap().as_ref().map_or(0, lru::LruCache::len)
}

#[cfg(test)]
pub(crate) fn cache_contains(code: &str, lang: &str, theme: &Theme) -> bool {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    code.hash(&mut h);
    lang.hash(&mut h);
    identity(theme).hash(&mut h);
    let key = h.finish();
    CACHE.lock().unwrap().as_ref().is_some_and(|c| c.contains(&key))
}

#[cfg(test)]
#[path = "highlight_tests.rs"]
mod tests;
