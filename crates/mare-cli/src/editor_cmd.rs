//! The external editor (Ctrl+G, the startup config error dialog): which program, and how to
//! open a file at a line with it.

use std::path::{Path, PathBuf};
use std::process::Command;

use mare_host::Host;

/// `mare.o.editor`, then `$VISUAL` / `$EDITOR` (skipping blank values), then a platform default.
pub(crate) fn program(host: &Host) -> String {
    let configured = host.lua().load("local o = mare.o; return o and o.editor").eval::<Option<String>>().ok().flatten();
    resolve_program(configured, &|k| std::env::var(k).ok(), &find_on_path, cfg!(windows))
}

fn non_blank(value: Option<String>) -> Option<String> {
    value.filter(|s| !s.trim().is_empty())
}

fn find_on_path_in(name: &str, path_env: Option<std::ffi::OsString>, cwd: &Path) -> Option<PathBuf> {
    mare_binding::proc::which_path(name, path_env, cwd).map(PathBuf::from)
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    find_on_path_in(name, std::env::var_os("PATH"), &cwd)
}

fn format_program_path(path: &Path, is_windows: bool) -> String {
    let s = path.to_string_lossy();
    let needs_quotes =
        s.is_empty() || s.chars().any(|c| c.is_whitespace() || c == '"' || c == '\'' || (!is_windows && c == '\\'));
    if !needs_quotes {
        return s.into_owned();
    }
    if is_windows { format!("\"{}\"", s.replace('"', "\\\"")) } else { format!("'{}'", s.replace('\'', "'\\''")) }
}

/// Resolve the final executable path before spawning so bare commands on Windows (e.g. `code` or
/// `nano`) resolve `PATHEXT` shims such as `.cmd`/`.bat` instead of failing in `CreateProcessW`.
fn resolve_executable_in(exe: &str, path_env: Option<std::ffi::OsString>, cwd: &Path, is_windows: bool) -> PathBuf {
    if is_windows {
        find_on_path_in(exe, path_env, cwd).unwrap_or_else(|| PathBuf::from(exe))
    } else {
        PathBuf::from(exe)
    }
}

pub(crate) fn resolve_executable(exe: &str) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    resolve_executable_in(exe, std::env::var_os("PATH"), &cwd, cfg!(windows))
}

fn resolve_program(
    configured: Option<String>,
    var: &dyn Fn(&str) -> Option<String>,
    find_on_path: &dyn Fn(&str) -> Option<PathBuf>,
    is_windows: bool,
) -> String {
    non_blank(configured)
        .or_else(|| non_blank(var("VISUAL")))
        .or_else(|| non_blank(var("EDITOR")))
        .unwrap_or_else(|| default_program(find_on_path, is_windows))
}

fn default_program(find_on_path: &dyn Fn(&str) -> Option<PathBuf>, is_windows: bool) -> String {
    let candidates: &[&str] = if is_windows { &["notepad", "nano", "vim", "nvim"] } else { &["vi", "nano", "vim"] };
    for cand in candidates {
        if let Some(resolved) = find_on_path(cand) {
            return format_program_path(&resolved, is_windows);
        }
    }
    candidates[0].into()
}

/// Split an editor command string into `(program, args)` using shell lexical rules.
/// Returns `Err` when the command has unclosed quotes/escapes or is empty.
pub(crate) fn split_program(program: &str) -> Result<(String, Vec<String>), String> {
    #[cfg(windows)]
    let parts = split_windows_program(program);
    #[cfg(not(windows))]
    let parts = shlex::split(program);
    let parts = parts.ok_or_else(|| format!("Invalid editor command `{program}` (unclosed quote or escape)"))?;
    let mut it = parts.into_iter();
    let exe = it.next().ok_or_else(|| "No editor command configured (set $VISUAL or $EDITOR)".to_string())?;
    Ok((exe, it.collect()))
}

#[cfg(any(windows, test))]
fn split_windows_program(program: &str) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = program.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => {
                quote = None;
            }
            Some('"') if c == '\\' && chars.peek() == Some(&'"') => {
                current.push(chars.next().unwrap());
            }
            Some(_) => {
                current.push(c);
            }
            None if c.is_whitespace() => {
                if in_token {
                    parts.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                in_token = true;
            }
            None => {
                current.push(c);
                in_token = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if in_token {
        parts.push(current);
    }
    Some(parts)
}

/// The command that opens `path` in `program` (words split with shell lexical rules, so
/// `"/path with spaces/code" --wait` works), at `line` when the editor has a known way to say it:
/// `+N file` (vi, Vim, Neovim, nano, Emacs, micro, Kakoune, joe, ne), `-g file:N` (VS Code and its
/// forks), `file:N` (Sublime Text, Zed, Helix). Any other editor gets just the file.
pub(crate) fn command(program: &str, path: &Path, line: Option<u32>) -> Option<Command> {
    let (exe, args) = split_program(program).ok()?;
    let resolved = resolve_executable(&exe);
    let mut cmd = Command::new(&resolved);
    cmd.args(args);
    let name = resolved.file_stem().and_then(|s| s.to_str()).unwrap_or(&exe).to_ascii_lowercase();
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
        assert_eq!(args(r#""/My Apps/code" --wait"#, Some(3)), ["/My Apps/code", "--wait", "-g", "/c/init.lua:3"]);
        assert_eq!(
            args("'/path with spaces/nvim' -u NONE", Some(5)),
            ["/path with spaces/nvim", "-u", "NONE", "+5", "/c/init.lua"]
        );
        assert!(command("  ", Path::new("x"), None).is_none());
        assert!(command("nvim \"unclosed", Path::new("x"), None).is_none());
        assert!(split_program("nvim \"unclosed").is_err());
    }

    #[test]
    fn windows_program_splitting_preserves_backslashes() {
        assert_eq!(
            split_windows_program(r"C:\Users\alice\AppData\Local\Temp\fix-config.cmd").unwrap(),
            [r"C:\Users\alice\AppData\Local\Temp\fix-config.cmd"]
        );
        assert_eq!(
            split_windows_program(r#""C:\Program Files\VS Code\code.exe" --wait"#).unwrap(),
            [r"C:\Program Files\VS Code\code.exe", "--wait"]
        );
        assert!(split_windows_program(r#""C:\Program Files\unclosed"#).is_none());
    }

    #[test]
    fn resolve_program_skips_blank_overrides_and_uses_platform_defaults() {
        let none = |_: &str| None;
        let no_bins = |_: &str| None;

        // Blank configured/env values fall through to the next non-blank choice.
        let env = |k: &str| match k {
            "VISUAL" => Some("   \t ".into()),
            "EDITOR" => Some("code --wait".into()),
            _ => None,
        };
        assert_eq!(resolve_program(Some("  ".into()), &env, &no_bins, true), "code --wait");
        assert_eq!(resolve_program(Some("nvim -u NONE".into()), &env, &no_bins, true), "nvim -u NONE");

        // All blank on Windows falls back to an available Windows default (never `vi`), returning
        // the exact probed path (preserving `.cmd` and quoting spaces so launch uses that exact path).
        let blank_env = |k: &str| matches!(k, "VISUAL" | "EDITOR").then(|| "  ".into());
        assert_eq!(resolve_program(None, &blank_env, &no_bins, true), "notepad");
        let nano_cmd =
            resolve_program(None, &none, &|c| (c == "nano").then(|| PathBuf::from(r"C:\My Tools\nano.cmd")), true);
        assert_eq!(nano_cmd, r#""C:\My Tools\nano.cmd""#);
        assert_eq!(split_windows_program(&nano_cmd).unwrap(), [r"C:\My Tools\nano.cmd"]);

        // Unix keeps `vi` when available and falls back to `nano` when `vi` is absent, returning exact paths.
        assert_eq!(
            resolve_program(None, &none, &|c| (c == "vi").then(|| PathBuf::from("/usr/bin/vi")), false),
            "/usr/bin/vi"
        );
        let spaced_nano =
            resolve_program(None, &none, &|c| (c == "nano").then(|| PathBuf::from("/opt/my tools/nano")), false);
        assert_eq!(spaced_nano, "'/opt/my tools/nano'");
        assert_eq!(args(&spaced_nano, Some(7)), ["/opt/my tools/nano", "+7", "/c/init.lua"]);
        assert_eq!(resolve_program(None, &none, &no_bins, false), "vi");
    }

    #[cfg(unix)]
    #[test]
    fn command_on_path_ignores_non_executable_files_and_launches_exact_spaced_path() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let dir1 = root.path().join("dir1");
        let dir2 = root.path().join("dir with spaces");
        std::fs::create_dir_all(&dir1).unwrap();
        std::fs::create_dir_all(&dir2).unwrap();

        // A non-executable `vi` in an earlier PATH entry must not match or shadow executable `nano`.
        let fake_vi = dir1.join("vi");
        std::fs::write(&fake_vi, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&fake_vi, std::fs::Permissions::from_mode(0o644)).unwrap();

        let fake_nano = dir2.join("nano");
        std::fs::write(&fake_nano, "#!/bin/sh\nprintf 'edited-ok' > \"$2\"\n").unwrap();
        std::fs::set_permissions(&fake_nano, std::fs::Permissions::from_mode(0o755)).unwrap();

        let path_env = std::env::join_paths([&dir1, &dir2]).unwrap();
        assert!(find_on_path_in("vi", Some(path_env.clone()), root.path()).is_none());
        assert_eq!(find_on_path_in("nano", Some(path_env.clone()), root.path()), Some(fake_nano.clone()));
        let chosen = default_program(&|cand| find_on_path_in(cand, Some(path_env.clone()), root.path()), false);
        assert_eq!(chosen, format!("'{}'", fake_nano.display()));

        let target = root.path().join("target.txt");
        let status = command(&chosen, &target, Some(4)).unwrap().status().unwrap();
        assert!(status.success());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "edited-ok");
    }

    #[cfg(windows)]
    #[test]
    fn windows_default_editor_launches_probed_cmd_with_spaces_directly() {
        let root = tempfile::tempdir().unwrap();
        let spaced = root.path().join("Editor Tools");
        std::fs::create_dir_all(&spaced).unwrap();
        let nano_cmd = spaced.join("nano.cmd");
        // `command(&chosen, &target, Some(4))` passes `+4 <target>`, so `%2` is the target file.
        std::fs::write(&nano_cmd, "@echo off\r\n> \"%~2\" echo edited-from-cmd\r\n").unwrap();

        let path_env = std::env::join_paths([&spaced]).unwrap();
        let chosen = default_program(&|cand| find_on_path_in(cand, Some(path_env.clone()), root.path()), true);
        assert_eq!(chosen, format!("\"{}\"", nano_cmd.display()));

        let target = root.path().join("target.txt");
        let status = command(&chosen, &target, Some(4)).unwrap().status().unwrap();
        assert!(status.success(), "failed to launch probed .cmd editor {chosen}");
        assert_eq!(std::fs::read_to_string(&target).unwrap().trim(), "edited-from-cmd");
    }
}
