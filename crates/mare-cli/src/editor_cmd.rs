//! The external editor (Ctrl+G, the startup config error dialog): which program, and how to
//! open a file at a line with it.

use std::path::Path;
use std::process::Command;

use mare_host::Host;

/// `mare.o.editor`, then $VISUAL / $EDITOR, then vi.
pub(crate) fn program(host: &Host) -> String {
    let configured = host
        .lua()
        .load("local o = mare.o; return o and o.editor")
        .eval::<Option<String>>()
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty());
    configured
        .or_else(|| std::env::var("VISUAL").ok())
        .or_else(|| std::env::var("EDITOR").ok())
        .unwrap_or_else(|| "vi".into())
}

/// The command that opens `path` in `program` (words split on whitespace, so "code --wait"
/// works), at `line` when the editor has a known way to say it: `+N file` (vi, Vim, Neovim,
/// nano, Emacs, micro, Kakoune, joe, ne), `-g file:N` (VS Code and its forks), `file:N` (Sublime
/// Text, Zed, Helix). Any other editor gets just the file.
pub(crate) fn command(program: &str, path: &Path, line: Option<u32>) -> Option<Command> {
    let mut words = program.split_whitespace();
    let exe = words.next()?;
    let mut cmd = Command::new(exe);
    cmd.args(words);
    let name = Path::new(exe).file_stem().and_then(|s| s.to_str()).unwrap_or(exe).to_ascii_lowercase();
    let file = path.to_string_lossy();
    match (line, name.as_str()) {
        (
            Some(n),
            "vi" | "vim" | "nvim" | "gvim" | "mvim" | "nano" | "emacs" | "emacsclient" | "micro" | "kak" | "joe" | "ne",
        ) => {
            cmd.arg(format!("+{n}")).arg(path);
        }
        (Some(n), "code" | "code-insiders" | "codium" | "cursor" | "windsurf") => {
            cmd.arg("-g").arg(format!("{file}:{n}"));
        }
        (Some(n), "subl" | "zed" | "hx" | "helix") => {
            cmd.arg(format!("{file}:{n}"));
        }
        _ => {
            cmd.arg(path);
        }
    }
    Some(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(program: &str, line: Option<u32>) -> Vec<String> {
        let cmd = command(program, Path::new("/c/init.lua"), line).unwrap();
        std::iter::once(cmd.get_program()).chain(cmd.get_args()).map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn the_line_goes_the_way_each_editor_takes_it() {
        assert_eq!(args("nvim", Some(3)), ["nvim", "+3", "/c/init.lua"]);
        assert_eq!(args("/usr/bin/vim -u NONE", Some(3)), ["/usr/bin/vim", "-u", "NONE", "+3", "/c/init.lua"]);
        assert_eq!(args("code --wait", Some(3)), ["code", "--wait", "-g", "/c/init.lua:3"]);
        assert_eq!(args("hx", Some(3)), ["hx", "/c/init.lua:3"]);
        assert_eq!(args("my-editor", Some(3)), ["my-editor", "/c/init.lua"]);
        assert_eq!(args("nvim", None), ["nvim", "/c/init.lua"]);
        assert!(command("  ", Path::new("x"), None).is_none());
    }
}
