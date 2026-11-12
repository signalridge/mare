//! Syntax highlighting for code blocks and diffs (syntect, pure-Rust regex).

use std::sync::OnceLock;

use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme as SynTheme};
use syntect::parsing::{SyntaxReference, SyntaxSet};

use super::style::*;

/// Curated grammars (SPEC §6.3: a few selected syntaxes + one theme, to keep the binary small).
/// Regenerate with `cargo test gen_syntax_assets -- --ignored`.
const SYNTAX_DUMP: &[u8] = include_bytes!("../assets/syntaxes.packdump");
const THEME_DUMP: &[u8] = include_bytes!("../assets/theme.themedump");
/// The light flavor's syntax colors (SPEC §6.5.3): `InspiredGitHub`, one of two_face's (bat's)
/// light themes, which syntect also bundles — dark-on-light colors with readable contrast on the
/// light `code_bg`. Regenerate with `cargo test gen_light_theme_asset -- --ignored`.
const LIGHT_THEME_DUMP: &[u8] = include_bytes!("../assets/theme-light.themedump");

/// Load the syntax set + theme ahead of time (called in the background at `ui/ready`), so the
/// first highlighted code block doesn't pay for deserialization.
pub fn preload() {
    let _ = syntax_set();
    let _ = syn_theme(false);
}

fn syntax_set() -> &'static SyntaxSet {
    static SS: OnceLock<SyntaxSet> = OnceLock::new();
    SS.get_or_init(|| syntect::dumps::from_uncompressed_data(SYNTAX_DUMP).expect("curated syntax dump"))
}

fn syn_theme(light: bool) -> &'static SynTheme {
    static TH: OnceLock<SynTheme> = OnceLock::new();
    static LIGHT: OnceLock<SynTheme> = OnceLock::new();
    if light {
        LIGHT.get_or_init(|| syntect::dumps::from_binary(LIGHT_THEME_DUMP))
    } else {
        TH.get_or_init(|| syntect::dumps::from_binary(THEME_DUMP))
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

fn convert_color(c: syntect::highlighting::Color) -> Color {
    Color::Rgb(c.r, c.g, c.b)
}

/// Unified-diff fences: colored by line prefix (no grammar needed).
fn diff_lines(code: &str, theme: &Theme) -> Vec<Line> {
    code.lines()
        .map(|l| {
            let l = expand_tabs(l);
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
            Line::styled(l, st)
        })
        .collect()
}

fn plain_lines(code: &str, theme: &Theme) -> Vec<Line> {
    let st = theme.fg("text");
    code.lines().map(|l| Line::styled(expand_tabs(l), st)).collect()
}

/// Highlight a code snippet into lines. Background colors from the syntect theme are dropped.
/// Highlighting is cached by (content hash, language) in a bounded LRU (SPEC §6.7, jcode
/// `jcode-tui-markdown/src/lib.rs:198`: 256 blocks): streaming re-renders the same code block
/// every frame, and syntect is the expensive part. A full cache evicts only its least recently
/// used entry — never everything at once.
static CACHE: std::sync::Mutex<Option<lru::LruCache<u64, std::sync::Arc<Vec<Line>>>>> = std::sync::Mutex::new(None);
static CACHE_CAP: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(DEFAULT_CACHE_CAP);
/// Default highlight cache size (code blocks); `perf.highlight_cache` overrides it.
pub const DEFAULT_CACHE_CAP: usize = 256;

fn cache_cap() -> std::num::NonZeroUsize {
    std::num::NonZeroUsize::new(CACHE_CAP.load(std::sync::atomic::Ordering::Relaxed).max(1)).unwrap()
}

/// Set the LRU capacity (blocks); configurable from init.lua via `perf.highlight_cache`.
pub fn set_cache_capacity(n: usize) {
    CACHE_CAP.store(n.max(1), std::sync::atomic::Ordering::Relaxed);
    if let Some(c) = CACHE.lock().unwrap().as_mut() {
        c.resize(cache_cap());
    }
}

/// Entries currently cached (tests, `/profile`).
pub fn cache_len() -> usize {
    CACHE.lock().unwrap().as_ref().map_or(0, |c| c.len())
}

pub fn highlight(code: &str, lang: &str, theme: &Theme) -> Vec<Line> {
    use std::hash::{Hash, Hasher};
    let light = is_light(theme);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    code.hash(&mut h);
    lang.hash(&mut h);
    light.hash(&mut h);
    let key = h.finish();
    if let Some(hit) = CACHE.lock().unwrap().as_mut().and_then(|c| c.get(&key).cloned()) {
        // callers restyle / wrap the lines, so they get their own copy of the shared result
        return hit.as_ref().clone();
    }
    let lines = highlight_uncached(code, lang, theme, light);
    let mut g = CACHE.lock().unwrap();
    g.get_or_insert_with(|| lru::LruCache::new(cache_cap())).put(key, std::sync::Arc::new(lines.clone()));
    lines
}

fn highlight_uncached(code: &str, lang: &str, theme: &Theme, light: bool) -> Vec<Line> {
    if matches!(lang.trim().to_ascii_lowercase().as_str(), "diff" | "patch" | "udiff") {
        return diff_lines(code, theme);
    }
    // curated set first; rare languages fall back to syntect's full (compressed, embedded) set,
    // decompressed on first use
    let (ss, syntax) = match find_syntax(lang) {
        Some(s) => (syntax_set(), s),
        None => match find_in_full(lang) {
            Some(s) => (full_syntax_set(), s),
            None => return plain_lines(code, theme),
        },
    };
    let mut h = HighlightLines::new(syntax, syn_theme(light));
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

struct HighlightCheckpoint {
    lang: String,
    light: bool,
    source: String,
    completed: usize,
    set: &'static SyntaxSet,
    state: (syntect::highlighting::HighlightState, syntect::parsing::ParseState),
    lines: Vec<Line>,
}

impl StreamingHighlight {
    pub(crate) fn highlight(&mut self, code: &str, lang: &str, theme: &Theme) -> Vec<Line> {
        let light = is_light(theme);
        if matches!(lang.trim().to_ascii_lowercase().as_str(), "diff" | "patch" | "udiff") {
            self.active = None;
            return highlight(code, lang, theme);
        }
        let fresh =
            self.active.as_ref().is_some_and(|c| c.lang == lang && c.light == light && code.starts_with(&c.source));
        if !fresh {
            let (set, syntax) = match find_syntax(lang) {
                Some(s) => (syntax_set(), s),
                None => match find_in_full(lang) {
                    Some(s) => (full_syntax_set(), s),
                    None => {
                        self.active = None;
                        return highlight(code, lang, theme);
                    }
                },
            };
            let state = HighlightLines::new(syntax, syn_theme(light)).state();
            self.active = Some(HighlightCheckpoint {
                lang: lang.to_owned(),
                light,
                source: String::new(),
                completed: 0,
                set,
                state,
                lines: Vec::new(),
            });
        }
        let c = self.active.as_mut().expect("initialized above");
        let end = code.rfind('\n').map_or(0, |n| n + 1);
        let mut h = HighlightLines::from_state(syn_theme(light), c.state.0.clone(), c.state.1.clone());
        for raw in code[c.completed..end].split_inclusive('\n') {
            c.lines.push(highlight_one(&mut h, c.set, raw));
        }
        c.state = h.state();
        c.completed = end;
        c.source.clear();
        c.source.push_str(code);
        let mut lines = c.lines.clone();
        if end < code.len() {
            let mut h = HighlightLines::from_state(syn_theme(light), c.state.0.clone(), c.state.1.clone());
            lines.push(highlight_one(&mut h, c.set, &code[end..]));
        }
        lines
    }
}

/// Highlight a single line using the syntax guessed from a file path (stateless; good enough for diffs).
pub fn highlight_line_for_path(line: &str, path: &str, theme: &Theme) -> Line {
    let ext = std::path::Path::new(path).extension().and_then(|e| e.to_str()).unwrap_or("");
    let name = std::path::Path::new(path).file_name().and_then(|e| e.to_str()).unwrap_or("");
    let lang = if ext.is_empty() { name } else { ext };
    highlight(line, lang, theme).into_iter().next().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regenerate assets/ from the curated grammar sources in assets/syntaxes (sublimehq/Packages
    /// at the commit syntect's defaults use) + one theme.
    #[test]
    #[ignore = "asset generator, not a test: regenerates assets/ when run with --ignored"]
    fn gen_syntax_assets() {
        use syntect::highlighting::ThemeSet;
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/syntaxes");
        let mut b = syntect::parsing::SyntaxSetBuilder::new();
        b.add_plain_text_syntax();
        let mut files: Vec<_> = std::fs::read_dir(&src).unwrap().flatten().map(|e| e.path()).collect();
        files.sort();
        for f in files {
            let text = std::fs::read_to_string(&f).unwrap();
            match syntect::parsing::SyntaxDefinition::load_from_str(&text, true, None) {
                Ok(def) => b.add(def),
                Err(e) => eprintln!("skip {}: {e}", f.display()),
            }
        }
        let ss = b.build();
        for s in ss.syntaxes() {
            eprintln!("kept: {}", s.name);
        }
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        syntect::dumps::dump_to_uncompressed_file(&ss, dir.join("syntaxes.packdump")).unwrap();
        let mut ts = ThemeSet::load_defaults();
        let th = ts.themes.remove("base16-ocean.dark").unwrap();
        syntect::dumps::dump_to_file(&th, dir.join("theme.themedump")).unwrap();
    }

    #[test]
    #[ignore = "asset generator, not a test: regenerates the light theme asset when run with --ignored"]
    fn gen_light_theme_asset() {
        let mut ts = syntect::highlighting::ThemeSet::load_defaults();
        let th = ts.themes.remove("InspiredGitHub").unwrap();
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        syntect::dumps::dump_to_file(&th, dir.join("theme-light.themedump")).unwrap();
    }

    /// SPEC §6.5.3: the light flavor highlights with light-theme (dark) colors.
    #[test]
    fn light_flavor_uses_dark_syntax_colors() {
        let mut light = Theme::default();
        light.set_style("md.code_block", Style::new().bg(Color::Rgb(0xe5, 0xe7, 0xeb)));
        assert!(is_light(&light) && !is_light(&Theme::default()));
        let lum = |lines: &[Line]| {
            let (mut sum, mut n) = (0.0, 0.0);
            for sp in lines.iter().flat_map(|l| &l.spans) {
                if let Some(Color::Rgb(r, g, b)) = sp.style.fg {
                    sum += 0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32;
                    n += 1.0;
                }
            }
            sum / n
        };
        let code = "fn main() {\n    let s = \"hi\"; // note\n}\n";
        let dark = lum(&highlight(code, "rust", &Theme::default()));
        let on_light = lum(&highlight(code, "rust", &light));
        assert!(on_light < 110.0 && dark > on_light + 40.0, "dark {dark} light {on_light}");
    }

    #[test]
    fn known_and_unknown() {
        let t = Theme::default();
        let l = highlight("fn main() {\n\tlet x = 1;\n}\n", "rust", &t);
        assert_eq!(l.len(), 3);
        assert!(l[0].spans.len() > 1);
        assert_eq!(l[1].plain(), "    let x = 1;");
        let p = highlight("a\nb", "nonexistent-lang", &t);
        assert_eq!(p.len(), 2);
        assert_ne!(
            highlight("+a\n-b", "diff", &t)[0].spans[0].style,
            highlight("+a\n-b", "diff", &t)[1].spans[0].style
        );
        for lang in ["ts", "tsx", "lua", "zsh", "toml", "yaml", "go", "cpp", "json", "py"] {
            assert!(find_syntax(lang).is_some(), "{lang}");
        }
    }
}
