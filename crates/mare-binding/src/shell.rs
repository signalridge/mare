//! Shell discovery: which shell runs model commands and `!cmd`, plus PowerShell and
//! WSL path helpers. Everything here is a pure function over an injected environment so the
//! Windows rules are unit-tested on every platform.
//!
//! Lua: `mare.proc.shell{shell_path?, model?, powershell?}` → `{path, args, transport =
//! "argv"|"stdin", kind, argv_limit?}` or `nil, err` (the error lists every location checked;
//! `model = true`: the default shell for model commands under the current sandbox, see
//! [`model_shell`]); `mare.proc.powershell()` → `{path, args}` or `nil, err`;
//! `mare.proc.shell_script(cfg, script)` → `(args, input?, env?)` (see below);
//! `mare.proc.wsl_path(p)` / `mare.proc.windows_path(p)`.
//!
//! `argv_limit` is the longest serialized command line the shell can take, in UTF-16 code units
//! (Windows: `CreateProcessW` allows 32,767 and Cygwin/MSYS bash silently cuts argv at about
//! 8 KiB; quoting and backslash escapes are part of the measured line).
//! `mare.proc.shell_script(cfg, script)` builds the spawn form for one script: argv as before, or
//! the script in environment variables (read and unset by a short argv runner) when the line is
//! too long, so the script still runs with stdin, cwd and the sandbox of the call untouched.

use mare_shared::lua::reg;
use std::path::{Path, PathBuf};

use mlua::{Lua, MultiValue, Table, Value};

/// How the command reaches the shell: as the last argument (`-c cmd`), or on stdin (the legacy
/// WSL launcher mangles quoting on its command line).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Argv,
    Stdin,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellConfig {
    pub path: String,
    /// arguments before the command (`-lc` / `-c`; `-s` for stdin transport)
    pub args: Vec<String>,
    pub transport: Transport,
    /// "bash" | "zsh" | "sh" | "wsl" (legacy launcher) | "powershell"
    pub kind: &'static str,
    /// Windows only: the longest serialized command line (UTF-16 code units, quoting included)
    /// this shell can carry. A script over it goes in environment variables instead (see
    /// [`script_command`]), because `CreateProcessW` accepts at most 32,767 UTF-16 code units and
    /// Cygwin/MSYS bash silently cuts quoted arguments after about 8 KiB.
    pub argv_limit: Option<usize>,
}

/// Cygwin/MSYS `bash.exe` (Git Bash, MSYS2, Cygwin) parse their command line with the Cygwin
/// runtime, which silently cuts quoted arguments after about 8 KiB: the longest serialized
/// command line kept in argv; longer scripts are passed via an environment variable.
pub const WINDOWS_BASH_ARGV_LIMIT: usize = 8 * 1024;

/// `CreateProcessW` accepts at most 32,767 UTF-16 code units on the command line, the terminating
/// NUL included; 32,000 leaves a margin for the program path, the fixed switches and quoting
/// (measured, not guessed: [`windows_command_line_units`]).
pub const WINDOWS_POWERSHELL_ARGV_LIMIT: usize = 32_000;

/// What discovery may look at; [`Env::system`] reads the real process environment.
pub struct Env<'a> {
    pub windows: bool,
    pub var: &'a dyn Fn(&str) -> Option<String>,
    pub exists: &'a dyn Fn(&Path) -> bool,
    /// executables named `name` on PATH, in PATH order
    pub on_path: &'a dyn Fn(&str) -> Vec<PathBuf>,
    /// the path a link resolves to (`std::fs::canonicalize`), when it exists
    pub canonical: &'a dyn Fn(&Path) -> Option<PathBuf>,
}

impl Env<'_> {
    pub fn system() -> Env<'static> {
        Env {
            windows: cfg!(windows),
            var: &|k| std::env::var(k).ok().filter(|v| !v.is_empty()),
            exists: &|p| p.is_file(),
            on_path: &|n| which::which_all(n).map(|all| all.collect::<Vec<PathBuf>>()).unwrap_or_default(),
            canonical: &|p| dunce::canonicalize(p).ok(),
        }
    }
}

fn lower_win(p: &str) -> String {
    p.replace('/', "\\").to_ascii_lowercase()
}

/// `C:\Windows\System32\bash.exe` (or `Sysnative`) is the legacy WSL launcher, not Git Bash.
pub fn is_legacy_wsl_launcher(path: &str, system_root: Option<&str>) -> bool {
    let p = lower_win(path);
    match system_root {
        Some(root) if root.len() >= 3 && root.as_bytes()[1] == b':' => {
            let root = lower_win(root.trim_end_matches(['\\', '/']));
            ["system32", "sysnative"].iter().any(|d| p == format!("{root}\\{d}\\bash.exe"))
        }
        Some(_) => false,
        None => {
            let b = p.as_bytes();
            b.len() > 3 && b[0].is_ascii_alphabetic() && &p[1..] == ":\\windows\\system32\\bash.exe"
                || b.len() > 3 && b[0].is_ascii_alphabetic() && &p[1..] == ":\\windows\\sysnative\\bash.exe"
        }
    }
}

fn kind_of(path: &str) -> &'static str {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path).to_ascii_lowercase();
    if name.starts_with("zsh") {
        "zsh"
    } else if name.starts_with("bash") {
        "bash"
    } else {
        "sh"
    }
}

fn bash_config(path: &str, env: &Env, login: bool) -> ShellConfig {
    if env.windows && is_legacy_wsl_launcher(path, (env.var)("SystemRoot").as_deref()) {
        return ShellConfig {
            path: path.to_string(),
            args: vec!["-s".into()],
            transport: Transport::Stdin,
            kind: "wsl",
            argv_limit: None,
        };
    }
    // Git Bash and MSYS bash run a login shell fine, but `-l` would cd to $HOME there; keep the
    // Unix behaviour (login shell: picks up mise/asdf/nvm from profiles) on Unix only
    let flag = if login && !env.windows { "-lc" } else { "-c" };
    ShellConfig {
        path: path.to_string(),
        args: vec![flag.into()],
        transport: Transport::Argv,
        kind: kind_of(path),
        argv_limit: env.windows.then_some(WINDOWS_BASH_ARGV_LIMIT),
    }
}

/// Resolve the shell for model commands. `shell_path` is the user's setting (`tools.shell`).
///
/// - Unix: `shell_path`, else `$SHELL` when it is bash or zsh, else `/bin/bash`, `bash` on PATH,
///   then `sh`.
/// - Windows: `shell_path` → `%ProgramFiles%\Git\bin\bash.exe` →
///   `%ProgramFiles(x86)%\Git\bin\bash.exe` → `bash.exe` on PATH. The legacy WSL launcher gets
///   the command on stdin. Nothing found → an error listing every location checked.
pub fn find_shell(shell_path: Option<&str>, env: &Env) -> Result<ShellConfig, String> {
    find_shell_with_login(shell_path, env, true)
}

/// Resolve the shell for commands with explicit Unix login-shell control (`-lc` when `login` is
/// `true`, `-c` when `false`; ignored on Windows / `sh`).
pub fn find_shell_with_login(shell_path: Option<&str>, env: &Env, login: bool) -> Result<ShellConfig, String> {
    let mut checked = vec![];
    if let Some(p) = shell_path.filter(|p| !p.is_empty()) {
        if (env.exists)(Path::new(p)) || !(env.on_path)(p).is_empty() {
            let p = if (env.exists)(Path::new(p)) {
                p.to_string()
            } else {
                (env.on_path)(p).first().map(|x| x.to_string_lossy().into_owned()).unwrap_or_else(|| p.to_string())
            };
            return Ok(bash_config(&p, env, login));
        }
        checked.push(format!("{p} (shell setting)"));
    }
    if env.windows {
        for var in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(root) = (env.var)(var) {
                let p = format!("{}\\Git\\bin\\bash.exe", root.trim_end_matches(['\\', '/']));
                if (env.exists)(Path::new(&p)) {
                    return Ok(bash_config(&p, env, true));
                }
                checked.push(p);
            }
        }
        if let Some(p) = (env.on_path)("bash.exe").first() {
            return Ok(bash_config(&p.to_string_lossy(), env, true));
        }
        checked.push("bash.exe on PATH".into());
        return Err(format!(
            "no bash found. Install Git for Windows (https://git-scm.com/download/win), put a bash \
             (MSYS2, Cygwin) on PATH, or set the shell with mare.plugin(\"tools\", {{ shell = \"C:\\\\path\\\\to\\\\bash.exe\" }}).\n\
             Checked:\n{}",
            checked.iter().map(|c| format!("  {c}")).collect::<Vec<_>>().join("\n")
        ));
    }
    if let Some(sh) = (env.var)("SHELL")
        && matches!(kind_of(&sh), "bash" | "zsh")
    {
        return Ok(bash_config(&sh, env, login));
    }
    if (env.exists)(Path::new("/bin/bash")) {
        return Ok(bash_config("/bin/bash", env, login));
    }
    if let Some(p) = (env.on_path)("bash").first() {
        return Ok(bash_config(&p.to_string_lossy(), env, login));
    }
    Ok(ShellConfig {
        path: "sh".into(),
        args: vec!["-c".into()],
        transport: Transport::Argv,
        kind: "sh",
        argv_limit: None,
    })
}

/// PowerShell arguments; the command follows `-Command`.
pub const POWERSHELL_ARGS: [&str; 5] = ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command"];

/// PowerShell 7 (`pwsh.exe` on PATH, then `%ProgramFiles%\PowerShell\7`), else Windows
/// PowerShell (`powershell.exe` on PATH, then `%SystemRoot%\System32\WindowsPowerShell\v1.0`).
/// Normal discovery keeps the user's PATH order, including a Store/MSIX build (it works outside
/// the sandbox); a restricted-token launch uses [`find_confined_powershell`] instead.
pub fn find_powershell(env: &Env) -> Result<ShellConfig, String> {
    find_powershell_checked(env, StorePowerShell::Allow, &mut Vec::new())
        .ok_or_else(|| "no PowerShell found: install PowerShell 7 or put pwsh.exe / powershell.exe on PATH".into())
}

fn powershell_config(path: String) -> ShellConfig {
    ShellConfig {
        path,
        args: POWERSHELL_ARGS.iter().map(|s| s.to_string()).collect(),
        transport: Transport::Argv,
        kind: "powershell",
        argv_limit: Some(WINDOWS_POWERSHELL_ARGV_LIMIT),
    }
}

/// A Store/MSIX PowerShell: the App execution alias (`%LOCALAPPDATA%\Microsoft\WindowsApps\pwsh.exe`)
/// or the packaged install (`%ProgramFiles%\WindowsApps\Microsoft.PowerShell_…\pwsh.exe`). Windows
/// starts these through AppX activation, which the default-tier sandbox's restricted token cannot
/// use: `CreateProcessAsUserW` fails before the command starts. They can never run there.
fn is_store_powershell(path: &Path) -> bool {
    let lower = lower_win(&path.to_string_lossy());
    let mut parts = lower.split('\\');
    while let Some(part) = parts.next() {
        if part == "windowsapps" {
            return match parts.next() {
                Some("pwsh.exe" | "powershell.exe") => true,
                Some(next) => next.starts_with("microsoft.powershell"),
                None => false,
            };
        }
    }
    false
}

/// [`is_store_powershell`] for `path` or the link target it resolves to (a tool directory can
/// symlink the Store install under an innocent name).
fn is_store_powershell_target(path: &Path, env: &Env) -> bool {
    is_store_powershell(path) || (env.canonical)(path).is_some_and(|target| is_store_powershell(&target))
}

/// Whether discovery may pick a Store/MSIX PowerShell.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StorePowerShell {
    /// normal discovery: the user's PATH order is kept (a Store build works outside the sandbox)
    Allow,
    /// a restricted-token launch: Store/MSIX aliases start through AppX activation and cannot run
    Skip,
}

/// The first executable in `paths` the policy allows, recording skipped Store/MSIX aliases.
fn first_launchable(
    paths: Vec<PathBuf>,
    env: &Env,
    store: StorePowerShell,
    checked: &mut Vec<String>,
) -> Option<PathBuf> {
    for p in paths {
        if store == StorePowerShell::Skip && is_store_powershell_target(&p, env) {
            checked.push(format!(
                "{} (Store/MSIX PowerShell alias: the restricted sandbox token cannot start it)",
                p.display()
            ));
        } else {
            return Some(p);
        }
    }
    None
}

/// Shared PowerShell candidate discovery: PATH, `%ProgramFiles%\PowerShell\7`, then Windows
/// PowerShell. `store` decides whether a Store/MSIX build may be selected; `checked` collects the
/// locations and skipped aliases for the error.
fn find_powershell_checked(env: &Env, store: StorePowerShell, checked: &mut Vec<String>) -> Option<ShellConfig> {
    let pwsh = if env.windows {
        (env.on_path)("pwsh.exe")
    } else {
        let mut all = (env.on_path)("pwsh.exe");
        all.extend((env.on_path)("pwsh"));
        all
    };
    if pwsh.is_empty() {
        checked.push("pwsh.exe on PATH (not found)".into());
    }
    if let Some(p) = first_launchable(pwsh, env, store, checked) {
        return Some(powershell_config(p.to_string_lossy().into_owned()));
    }
    if let Some(pf) = (env.var)("ProgramFiles") {
        let p = PathBuf::from(format!("{}\\PowerShell\\7\\pwsh.exe", pf.trim_end_matches(['\\', '/'])));
        if (env.exists)(&p) && (store == StorePowerShell::Allow || !is_store_powershell_target(&p, env)) {
            return Some(powershell_config(p.to_string_lossy().into_owned()));
        }
        checked.push(format!("{} (not found)", p.display()));
    }
    let windows_ps = (env.on_path)("powershell.exe");
    if windows_ps.is_empty() {
        checked.push("powershell.exe on PATH (not found)".into());
    }
    if let Some(p) = first_launchable(windows_ps, env, store, checked) {
        return Some(powershell_config(p.to_string_lossy().into_owned()));
    }
    if let Some(root) = (env.var)("SystemRoot") {
        let p = PathBuf::from(format!(
            "{}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
            root.trim_end_matches(['\\', '/'])
        ));
        if (env.exists)(&p) && (store == StorePowerShell::Allow || !is_store_powershell_target(&p, env)) {
            return Some(powershell_config(p.to_string_lossy().into_owned()));
        }
        checked.push(format!("{} (not found)", p.display()));
    }
    None
}

/// The PowerShell a restricted-token (default-tier) launch can start, recording what it checked.
fn find_confined_powershell(env: &Env, checked: &mut Vec<String>) -> Option<ShellConfig> {
    find_powershell_checked(env, StorePowerShell::Skip, checked)
}

/// The actionable diagnostic when no PowerShell can start in the default Windows sandbox.
fn confined_powershell_missing(checked: &[String]) -> String {
    format!(
        "no PowerShell that can run in the Windows default-tier sandbox was found: a Store/MSIX \
         PowerShell (a WindowsApps App execution alias) cannot start under the sandbox's restricted \
         token. Install PowerShell 7 unpackaged (https://aka.ms/powershell), or run this command \
         outside the sandbox.\nChecked:\n{}",
        checked.iter().map(|c| format!("  {c}")).collect::<Vec<_>>().join("\n")
    )
}

/// The program a Windows default-tier launch should run instead of `program`: `Ok(None)` when no
/// replacement is needed (not a Store/MSIX PowerShell), `Ok(Some(path))` for an alias with an
/// unpackaged replacement, `Err` with the actionable diagnostic when there is none.
pub(crate) fn confined_powershell_program(program: &Path, env: &Env) -> Result<Option<String>, String> {
    if !is_store_powershell_target(program, env) {
        return Ok(None);
    }
    let mut checked = vec![];
    find_confined_powershell(env, &mut checked)
        .map(|c| Some(c.path))
        .ok_or_else(|| confined_powershell_missing(&checked))
}

/// The shell model commands default to: inside the Windows default-tier
/// sandbox (`mechanism` = "windows-acl", a confined policy in effect) Git Bash can't start — its
/// MSYS runtime is denied the signal pipe it creates — so the default is PowerShell; the enhanced
/// tier ("windows-user"), no sandbox, or a configured `shell_path` keep [`find_shell`]. Store/MSIX
/// PowerShell can't start under the restricted token either, so the confined selection skips those
/// aliases; when none is installed the error names every location checked.
pub fn model_shell(shell_path: Option<&str>, env: &Env, mechanism: Option<&str>) -> Result<ShellConfig, String> {
    model_shell_with_login(shell_path, env, mechanism, true)
}

pub fn model_shell_with_login(
    shell_path: Option<&str>,
    env: &Env,
    mechanism: Option<&str>,
    login: bool,
) -> Result<ShellConfig, String> {
    let configured = shell_path.is_some_and(|p| !p.is_empty());
    if env.windows && !configured && mechanism == Some("windows-acl") {
        let mut checked = vec![];
        return match find_confined_powershell(env, &mut checked) {
            Some(ps) => Ok(ps),
            None => Err(confined_powershell_missing(&checked)),
        };
    }
    find_shell_with_login(shell_path, env, login)
}

/// `C:\Users\me\x` or `C:` → `/mnt/c/Users/me/x` or `/mnt/c` (only the default `/mnt/<drive>`
/// mount root); nonempty drive-relative paths (`C:foo`) and non-drive paths return `None`.
pub fn to_wsl_path(p: &str) -> Option<String> {
    let b = p.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        let drive = (b[0] as char).to_ascii_lowercase();
        if b.len() == 2 {
            return Some(format!("/mnt/{drive}"));
        }
        if !matches!(b[2], b'\\' | b'/') {
            return None;
        }
        let rest = p[3..].replace('\\', "/");
        let rest = rest.trim_start_matches('/');
        return Some(if rest.is_empty() { format!("/mnt/{drive}") } else { format!("/mnt/{drive}/{rest}") });
    }
    None
}

/// `/mnt/c/Users/me/x` → `C:\Users\me\x`; anything outside `/mnt/<drive>` → None.
pub fn from_wsl_path(p: &str) -> Option<String> {
    let rest = p.strip_prefix("/mnt/")?;
    let mut parts = rest.splitn(2, '/');
    let drive = parts.next()?;
    if drive.len() != 1 || !drive.as_bytes()[0].is_ascii_alphabetic() {
        return None;
    }
    let tail = parts.next().unwrap_or("").replace('/', "\\");
    Some(format!("{}:\\{tail}", drive.to_ascii_uppercase()))
}

/// Environment variable prefix of the script transport: one numbered variable per chunk
/// (`MARE_BASH_COMMAND_0`, …).
pub const BASH_SCRIPT_ENV: &str = "MARE_BASH_COMMAND";
pub const POWERSHELL_SCRIPT_ENV: &str = "MARE_POWERSHELL_COMMAND";

/// Longest environment chunk, in bytes: a Windows environment string is limited to 32,767 UTF-16
/// code units (bytes never undercount units in UTF-8), so chunking payloads at 16 KiB stays well
/// under that limit.
pub const SCRIPT_CHUNK_BYTES: usize = 16 * 1024;

/// Most script bytes mare transports in the environment: the in-argv runner names every chunk and
/// has to fit the command line it replaces, so 64 chunks (1 MiB) keeps the bash runner under
/// Cygwin's ~8 KiB argv cut. Far above any tool input.
pub const SCRIPT_MAX_BYTES: usize = 1024 * 1024;

/// The spawn form of one one-shot script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptCommand {
    /// arguments after the program
    pub args: Vec<String>,
    /// the script on stdin (legacy WSL launcher)
    pub input: Option<String>,
    /// the script in environment variables, read and unset by the runner in `args`
    pub env: Vec<(String, String)>,
}

fn needs_windows_bash_env_transport(script: &str) -> bool {
    if script.contains('\\') || script.starts_with(['-', '+']) {
        return true;
    }
    // Without whitespace or double quotes, Windows CRT leaves the argument unquoted on the
    // command line, where MSYS2/Cygwin's argv parser interprets single quotes, globs, and `@file`.
    let unquoted = !script.chars().any(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '"'));
    unquoted && (script.contains(['\'', '*', '?', '[', '{', '}', '(', ')']) || script.starts_with(['@', '~']))
}

/// How one one-shot script reaches `kind`'s shell. `argv_limit` (from discovery, Windows only) is
/// the longest **serialized** Windows command line the shell can take, in UTF-16 code units —
/// quoting and backslash escapes included, which a raw script length would undercount. A line
/// over the limit (or a Windows POSIX-shell script whose backslashes, leading `-`, or unquoted
/// characters MSYS2/Windows argv parsing would alter) moves into numbered environment variables,
/// and only a short runner stays in argv. So the script arrives intact, and stdin, the working
/// directory and the sandbox of the call are untouched.
pub fn script_command(
    program: &str,
    kind: &str,
    args: &[String],
    transport: Transport,
    argv_limit: Option<usize>,
    script: &str,
) -> Result<ScriptCommand, String> {
    let mut args = args.to_vec();
    if transport == Transport::Stdin {
        return Ok(ScriptCommand { args, input: Some(script.to_string()), env: vec![] });
    }
    let prefix = match kind {
        "powershell" => POWERSHELL_SCRIPT_ENV,
        "bash" | "zsh" | "sh" => BASH_SCRIPT_ENV,
        _ => "",
    };
    let force_env = prefix == BASH_SCRIPT_ENV && argv_limit.is_some() && needs_windows_bash_env_transport(script);
    let mut line = args.clone();
    line.push(script.to_string());
    if prefix.is_empty()
        || (!force_env && argv_limit.is_none_or(|limit| windows_command_line_units(program, &line) <= limit))
    {
        if prefix == BASH_SCRIPT_ENV
            && script.starts_with(['-', '+'])
            && args.last().is_some_and(|flag| flag == "-c" || flag == "-lc")
        {
            args.push("--".to_string());
        }
        args.push(script.to_string());
        return Ok(ScriptCommand { args, input: None, env: vec![] });
    }
    if script.len() > SCRIPT_MAX_BYTES {
        return Err(format!(
            "the command is {} bytes; {kind} cannot pass it on the command line and mare can \
             transport at most {SCRIPT_MAX_BYTES} bytes through the environment — write it to a \
             file and run that file",
            script.len()
        ));
    }
    if script.contains('\0') {
        // an environment string ends at NUL: carrying it would silently cut the script
        return Err(format!(
            "the command contains a NUL byte; {kind} cannot pass it on the command line and the \
             environment transport cannot carry a NUL — write it to a file and run that file"
        ));
    }
    let chunks = script_chunks(script);
    let names: Vec<String> = (0..chunks.len()).map(|i| format!("{prefix}_{i}")).collect();
    let env = names.iter().cloned().zip(chunks).collect();
    let runner = if kind == "powershell" { powershell_runner(&names) } else { bash_runner(kind, &names) };
    if let Some(limit) = argv_limit {
        // the runner replaces the script on the command line: it has to fit the same budget
        let mut line = args.clone();
        line.push(runner.clone());
        if windows_command_line_units(program, &line) > limit {
            return Err(format!(
                "the command is too long to transport: {kind}'s runner for {} environment chunks \
                 does not fit its {limit}-character command line — write the script to a file \
                 and run that file",
                names.len()
            ));
        }
    }
    args.push(runner);
    Ok(ScriptCommand { args, input: None, env })
}

/// The length in UTF-16 code units of the command line Windows builds for `program` and `args`.
/// It goes through the same [`argv_to_command_line`](crate::platform::cmdline::argv_to_command_line)
/// serialization the sandbox and PTY launch paths use, so quoting and backslash escapes are
/// counted exactly as the spawn will (`CreateProcessW` limits the whole line to 32,767 units);
/// a raw script length would undercount a script full of quotes or backslashes.
pub fn windows_command_line_units(program: &str, args: &[String]) -> usize {
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(program.to_string());
    argv.extend(args.iter().cloned());
    crate::platform::cmdline::argv_to_command_line(&argv).encode_utf16().count()
}

/// Split at UTF-8 character boundaries, so every chunk is a valid environment value.
fn script_chunks(script: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0;
    while start < script.len() {
        let mut end = (start + SCRIPT_CHUNK_BYTES).min(script.len());
        while !script.is_char_boundary(end) {
            end -= 1;
        }
        out.push(script[start..end].to_string());
        start = end;
    }
    out
}

/// `bash -c <runner>` / `sh -c <runner>`: join the chunks, drop them from the environment (so the
/// command and its children do not inherit the script), then run the script. `${name?}` fails
/// loudly when a caller appended the script to argv instead of passing it in the environment.
/// Bash and zsh accept `eval --`, while strict POSIX `sh` (`dash`) executes `--` as a command name
/// and instead takes a leading space `" $__mare_command"` so leading `-`/`+` cannot act as `eval` options.
fn bash_runner(kind: &str, names: &[String]) -> String {
    use std::fmt::Write as _;
    let mut join = String::new();
    let mut unset = String::from("unset");
    for name in names {
        let _ = write!(join, "${{{name}?mare: the script was not passed in {name}}}");
        unset.push(' ');
        unset.push_str(name);
    }
    if kind == "sh" {
        format!("__mare_command=\"{join}\"; {unset}; eval \" $__mare_command\"")
    } else {
        format!("__mare_command=\"{join}\"; {unset}; eval -- \"$__mare_command\"")
    }
}

/// `powershell -Command <runner>`: the same over `$env:`; `Invoke-Expression` parses the joined
/// text as one script, as the `-Command` string it replaces would be.
fn powershell_runner(names: &[String]) -> String {
    let first = names.first().map(String::as_str).unwrap_or_default();
    let join: Vec<String> = names.iter().map(|name| format!("$env:{name}")).collect();
    let remove: Vec<String> = names.iter().map(|name| format!("Env:{name}")).collect();
    format!(
        "if ($null -eq $env:{first}) {{ throw 'mare: the script was not passed in {first}' }}; \
         $__mare_command = {}; Remove-Item {}; Invoke-Expression $__mare_command",
        join.join(" + "),
        remove.join(", ")
    )
}

fn config_table(lua: &Lua, c: &ShellConfig) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("path", c.path.clone())?;
    t.set("args", c.args.clone())?;
    t.set("transport", if c.transport == Transport::Stdin { "stdin" } else { "argv" })?;
    t.set("kind", c.kind)?;
    t.set("argv_limit", c.argv_limit)?;
    Ok(t)
}

fn ret(lua: &Lua, r: Result<ShellConfig, String>) -> mlua::Result<MultiValue> {
    Ok(match r {
        Ok(c) => MultiValue::from_vec(vec![Value::Table(config_table(lua, &c)?)]),
        Err(e) => MultiValue::from_vec(vec![Value::Nil, Value::String(lua.create_string(e)?)]),
    })
}

/// The sandbox mechanism of the *actual* call policy: the call's own `sandbox` spec when inside
/// a tool call, else the session's current policy. `None` when unconfined or off Windows.
fn effective_mechanism(lua: &Lua) -> mlua::Result<Option<&'static str>> {
    if !cfg!(windows) {
        return Ok(None);
    }
    let policy = if mare_shared::exec_ctx::current(lua).is_some() {
        crate::exec_ctx::active(lua)?.map(|active| active.policy)
    } else {
        crate::ossandbox::current(lua)
    };
    Ok(policy.filter(|p| p.level != crate::ossandbox::Level::FullAccess).map(|_| crate::ossandbox::backend().name()))
}

pub fn install(lua: &Lua, proc_t: &Table) -> mlua::Result<()> {
    // one one-shot script → arguments, stdin script, and the environment transport for a script
    // too long for the shell's command line (see [`script_command`])
    reg::set_sync_fn(lua, proc_t, "mare.proc", "shell_script", |lua, (cfg, script): (Table, String)| {
        let path: String = cfg.get("path")?;
        let kind: String = cfg.get("kind")?;
        let args: Vec<String> = cfg.get::<Option<Vec<String>>>("args")?.unwrap_or_default();
        let transport = match cfg.get::<Option<String>>("transport")?.as_deref() {
            Some("stdin") => Transport::Stdin,
            _ => Transport::Argv,
        };
        let argv_limit: Option<usize> = cfg.get("argv_limit")?;
        let c =
            script_command(&path, &kind, &args, transport, argv_limit, &script).map_err(mlua::Error::RuntimeError)?;
        let env = if c.env.is_empty() {
            None
        } else {
            let env = lua.create_table()?;
            for (name, chunk) in &c.env {
                env.set(name.as_str(), chunk.as_str())?;
            }
            Some(env)
        };
        Ok((c.args, c.input, env))
    })?;
    reg::set_sync_fn(lua, proc_t, "mare.proc", "shell", |lua, opts: Option<Table>| {
        let sp: Option<String> = opts.as_ref().map(|t| t.get("shell_path")).transpose()?.flatten();
        let login: bool = opts.as_ref().map(|t| t.get::<Option<bool>>("login")).transpose()?.flatten().unwrap_or(true);
        let model: bool = opts.as_ref().map(|t| t.get::<Option<bool>>("model")).transpose()?.flatten() == Some(true);
        let powershell: bool =
            opts.as_ref().map(|t| t.get::<Option<bool>>("powershell")).transpose()?.flatten() == Some(true);
        if !model {
            return ret(lua, find_shell_with_login(sp.as_deref(), &Env::system(), login));
        }
        let mechanism = effective_mechanism(lua)?;
        if powershell {
            // only the Windows default tier needs the restricted-token selection: `nil` (no
            // error) means "this call is not confined, use the configured PowerShell"
            if mechanism != Some("windows-acl") {
                return Ok(MultiValue::from_vec(vec![Value::Nil]));
            }
            let mut checked = vec![];
            return match find_confined_powershell(&Env::system(), &mut checked) {
                Some(ps) => ret(lua, Ok(ps)),
                None => ret(lua, Err(confined_powershell_missing(&checked))),
            };
        }
        ret(lua, model_shell_with_login(sp.as_deref(), &Env::system(), mechanism, login))
    })?;
    reg::set_sync_fn(lua, proc_t, "mare.proc", "powershell", |lua, ()| {
        if !cfg!(windows) {
            return ret(lua, Err("the powershell tool is only available on Windows".into()));
        }
        ret(lua, find_powershell(&Env::system()))
    })?;
    reg::set_sync_fn(lua, proc_t, "mare.proc", "wsl_path", |_, p: String| Ok(to_wsl_path(&p)))?;
    reg::set_sync_fn(lua, proc_t, "mare.proc", "windows_path", |_, p: String| Ok(from_wsl_path(&p)))?;
    Ok(())
}

#[cfg(test)]
#[path = "shell_tests.rs"]
mod tests;
