//! Pre-scan of the raw arguments before clap parses: the working directory, `--no-plugins` /
//! `--clean`, `--approve` / `--no-approve` and `--version`. Extension flag discovery evaluates
//! the chosen project's configuration with these, so they must be read exactly as clap will
//! read them. Which options take a value comes from the clap definition itself, so attached
//! short values (`-C/dir`), short clusters (`-pC/dir`) and values of other options that merely
//! look like these flags (`--append-system-prompt=--approve`) are told apart the same way.
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;

use clap::CommandFactory;

pub(crate) struct PreScan {
    pub cwd: Option<PathBuf>,
    pub no_plugins: bool,
    pub cli_trust: Option<bool>,
    pub skip_discovery: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Takes {
    Nothing,
    Value,
    /// `num_args = 0..=1`: the next argument is its value only when it doesn't look like a flag
    /// (or is a negative number and the option allows those).
    Optional {
        negative_numbers: bool,
    },
}

#[derive(Default)]
struct Grammar {
    short: HashMap<char, Takes>,
    long: HashMap<String, Takes>,
}

fn takes(arg: &clap::Arg) -> Takes {
    if !arg.get_action().takes_values() {
        return Takes::Nothing;
    }
    match arg.get_num_args() {
        Some(range) if range.min_values() == 0 => {
            Takes::Optional { negative_numbers: arg.is_allow_negative_numbers_set() }
        }
        _ => Takes::Value,
    }
}

fn collect(cmd: &clap::Command, g: &mut Grammar) {
    for arg in cmd.get_arguments() {
        let t = takes(arg);
        if let Some(c) = arg.get_short() {
            g.short.entry(c).or_insert(t);
        }
        for c in arg.get_short_and_visible_aliases().unwrap_or_default() {
            g.short.entry(c).or_insert(t);
        }
        for l in arg.get_long_and_visible_aliases().unwrap_or_default() {
            g.long.entry(l.to_string()).or_insert(t);
        }
    }
    for sub in cmd.get_subcommands() {
        collect(sub, g);
    }
}

fn grammar() -> Grammar {
    let mut g = Grammar::default();
    collect(&super::Cli::command(), &mut g);
    g
}

fn is_negative_number(s: &str) -> bool {
    s.strip_prefix('-').is_some_and(|n| !n.is_empty() && n.parse::<f64>().is_ok())
}

/// Whether clap would take `next` as the value of an option that `takes` one.
fn value_follows(t: Takes, next: Option<&str>) -> bool {
    match (t, next) {
        (_, None) | (Takes::Nothing, _) => false,
        (Takes::Value, Some(n)) => !n.starts_with('-') || n == "-",
        (Takes::Optional { negative_numbers }, Some(n)) => {
            !n.starts_with('-') || n == "-" || (negative_numbers && is_negative_number(n))
        }
    }
}

pub(crate) fn pre_scan_args<I, S>(args: I) -> PreScan
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let g = grammar();
    let args: Vec<String> = args.into_iter().skip(1).map(|a| a.into().to_string_lossy().into_owned()).collect();
    let mut out = PreScan { cwd: None, no_plugins: false, cli_trust: None, skip_discovery: false };
    let mut i = 0;
    while i < args.len() {
        let s = args[i].as_str();
        let next = args.get(i + 1).map(String::as_str);
        i += 1;
        if s == "--" {
            break;
        }
        if let Some(long) = s.strip_prefix("--") {
            let (name, attached) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (long, None),
            };
            let t = g.long.get(name).copied().unwrap_or(Takes::Nothing);
            let value = match attached {
                Some(v) => Some(v.to_string()),
                None if value_follows(t, next) => {
                    i += 1;
                    next.map(str::to_string)
                }
                None => None,
            };
            match name {
                "no-plugins" | "clean" => out.no_plugins = true,
                "approve" => out.cli_trust = Some(true),
                "no-approve" => out.cli_trust = Some(false),
                "version" => out.skip_discovery = true,
                "cwd" => out.cwd = value.map(PathBuf::from).or(out.cwd),
                _ => {}
            }
            continue;
        }
        let Some(cluster) = s.strip_prefix('-').filter(|c| !c.is_empty()) else { continue };
        // positional values (prompt text) never start with '-' except a lone '-'
        for (at, c) in cluster.char_indices() {
            let t = g.short.get(&c).copied().unwrap_or(Takes::Nothing);
            if c == 'V' {
                out.skip_discovery = true;
            }
            if t == Takes::Nothing {
                continue;
            }
            // the rest of the cluster is this option's value (clap drops a leading '=')
            let rest = &cluster[at + c.len_utf8()..];
            let value = if !rest.is_empty() {
                Some(rest.strip_prefix('=').unwrap_or(rest).to_string())
            } else if value_follows(t, next) {
                i += 1;
                next.map(str::to_string)
            } else {
                None
            };
            if c == 'C' {
                out.cwd = value.map(PathBuf::from).or(out.cwd);
            }
            break;
        }
    }
    out
}
