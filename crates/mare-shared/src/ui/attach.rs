//! Shell-safe `mare bg attach` command formatting shared by the CLI and `mare.ui.attach_command`.

/// Quote `arg` for a POSIX shell when it is empty or contains anything outside plain safe
/// characters.
pub fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b':' | b'@' | b'-'))
    {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// The exact `mare bg attach …` command for `label`, safe to run in a POSIX shell. Adds `--` when
/// `label` starts with `-` so clap does not treat it as an option.
pub fn attach_command(label: &str) -> String {
    let quoted = shell_quote(label);
    if label.starts_with('-') { format!("mare bg attach -- {quoted}") } else { format!("mare bg attach {quoted}") }
}
