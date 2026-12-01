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
mod tests {
    use super::*;
    use std::collections::HashMap;

    type Fakes<'a> = (
        Box<dyn Fn(&str) -> Option<String> + 'a>,
        Box<dyn Fn(&Path) -> bool + 'a>,
        Box<dyn Fn(&str) -> Vec<PathBuf> + 'a>,
        Box<dyn Fn(&Path) -> Option<PathBuf> + 'a>,
    );

    fn no_link(_: &Path) -> Option<PathBuf> {
        None
    }

    fn win_env<'a>(vars: &'a HashMap<&str, &str>, files: &'a [&str], path: &'a HashMap<&str, &str>) -> Fakes<'a> {
        (
            Box::new(move |k: &str| vars.get(k).map(|v| v.to_string())),
            Box::new(move |p: &Path| files.iter().any(|f| Path::new(f) == p)),
            Box::new(move |n: &str| path.get(n).map(PathBuf::from).into_iter().collect()),
            Box::new(no_link),
        )
    }

    /// [`win_env`] with several PATH entries per executable name.
    fn win_env_all<'a>(
        vars: &'a HashMap<&str, &str>,
        files: &'a [&str],
        path: &'a HashMap<&str, Vec<&str>>,
    ) -> Fakes<'a> {
        (
            Box::new(move |k: &str| vars.get(k).map(|v| v.to_string())),
            Box::new(move |p: &Path| files.iter().any(|f| Path::new(f) == p)),
            Box::new(move |n: &str| path.get(n).map(|v| v.iter().map(PathBuf::from).collect()).unwrap_or_default()),
            Box::new(no_link),
        )
    }

    #[test]
    fn windows_discovery_order_and_errors() {
        let vars = HashMap::from([
            ("ProgramFiles", r"C:\Program Files"),
            ("ProgramFiles(x86)", r"C:\Program Files (x86)"),
            ("SystemRoot", r"C:\Windows"),
        ]);
        let none = HashMap::new();
        // Program Files (x86) Git Bash when the 64-bit one is missing
        let files = [r"C:\Program Files (x86)\Git\bin\bash.exe"];
        let (v, e, p, c) = win_env(&vars, &files, &none);
        let env = Env { windows: true, var: &v, exists: &e, on_path: &p, canonical: &c };
        let c = find_shell(None, &env).unwrap();
        assert_eq!((c.path.as_str(), c.kind, c.transport), (files[0], "bash", Transport::Argv));
        assert_eq!(c.args, ["-c"]);
        // only the legacy WSL launcher on PATH: used, with the command on stdin
        let path = HashMap::from([("bash.exe", r"C:\Windows\System32\bash.exe")]);
        let (v, e, p, c) = win_env(&vars, &[], &path);
        let env = Env { windows: true, var: &v, exists: &e, on_path: &p, canonical: &c };
        let c = find_shell(None, &env).unwrap();
        assert_eq!((c.kind, c.transport, c.args.clone()), ("wsl", Transport::Stdin, vec!["-s".to_string()]));
        // nothing at all: every checked location is listed
        let (v, e, p, c) = win_env(&vars, &[], &none);
        let env = Env { windows: true, var: &v, exists: &e, on_path: &p, canonical: &c };
        let err = find_shell(Some(r"D:\nope\bash.exe"), &env).unwrap_err();
        for want in [r"D:\nope\bash.exe", r"C:\Program Files\Git\bin\bash.exe", r"(x86)\Git\bin\bash.exe", "PATH"] {
            assert!(err.contains(want), "{want} missing from: {err}");
        }
    }

    #[test]
    fn legacy_launcher_detection() {
        assert!(is_legacy_wsl_launcher(r"C:\Windows\System32\bash.exe", Some(r"C:\Windows")));
        assert!(is_legacy_wsl_launcher(r"c:/windows/sysnative/BASH.EXE", Some(r"C:\Windows\")));
        assert!(is_legacy_wsl_launcher(r"D:\Windows\System32\bash.exe", None));
        assert!(!is_legacy_wsl_launcher(r"C:\Program Files\Git\bin\bash.exe", Some(r"C:\Windows")));
        assert!(!is_legacy_wsl_launcher(r"C:\Windows\System32\bash.exe", Some(r"D:\Win")));
    }

    #[test]
    fn powershell_prefers_pwsh() {
        let vars = HashMap::from([("SystemRoot", r"C:\Windows")]);
        let files = [r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"];
        let none = HashMap::new();
        let (v, e, p, c) = win_env(&vars, &files, &none);
        let env = Env { windows: true, var: &v, exists: &e, on_path: &p, canonical: &c };
        let c = find_powershell(&env).unwrap();
        assert_eq!(c.path, files[0]);
        assert_eq!(c.args, POWERSHELL_ARGS);
        let path = HashMap::from([("pwsh.exe", r"C:\tools\pwsh.exe")]);
        let (v, e, p, c) = win_env(&vars, &files, &path);
        let env = Env { windows: true, var: &v, exists: &e, on_path: &p, canonical: &c };
        assert_eq!(find_powershell(&env).unwrap().path, r"C:\tools\pwsh.exe");
        // On Windows, missing `pwsh.exe` must not fall back to bare `pwsh` (which scans PATHEXT).
        let probed = std::cell::RefCell::new(Vec::<String>::new());
        let on_path = |n: &str| -> Vec<PathBuf> {
            probed.borrow_mut().push(n.to_string());
            Vec::new()
        };
        let (v, e, _, c) = win_env(&vars, &files, &none);
        let env = Env { windows: true, var: &v, exists: &e, on_path: &on_path, canonical: &c };
        assert_eq!(find_powershell(&env).unwrap().path, files[0]);
        assert!(
            !probed.borrow().iter().any(|n| n == "pwsh"),
            "Windows find_powershell must not probe bare `pwsh`: {:?}",
            probed.borrow()
        );
    }

    /// The confined selection skips a Store/MSIX alias first on PATH even though the file exists
    /// and uses the launchable `%ProgramFiles%\PowerShell\7` candidate; normal discovery keeps the
    /// user's PATH order. Injected `Env`, so this runs on every platform; the Windows host check is
    /// `confined_shell_starts_on_windows` below.
    #[test]
    fn confined_selection_skips_a_store_alias_first_on_path() {
        let vars = HashMap::from([("ProgramFiles", r"C:\Program Files"), ("SystemRoot", r"C:\Windows")]);
        let alias = r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\pwsh.exe";
        let pf7 = r"C:\Program Files\PowerShell\7\pwsh.exe";
        let files = [pf7];
        let paths = HashMap::from([("pwsh.exe", vec![alias])]);
        let (v, e, p, c) = win_env_all(&vars, &files, &paths);
        let env = Env { windows: true, var: &v, exists: &e, on_path: &p, canonical: &c };
        assert_eq!(find_powershell(&env).unwrap().path, alias, "normal discovery keeps PATH order");
        let sh = model_shell(None, &env, Some("windows-acl")).unwrap();
        assert_eq!(sh.path, pf7);
        assert_eq!((sh.kind, sh.transport), ("powershell", Transport::Argv));
        assert_eq!(sh.args, POWERSHELL_ARGS);
    }

    /// A tool-directory symlink to the Store install looks innocent on its surface path; the link
    /// target decides, so the unpackaged install is still chosen.
    #[test]
    fn powershell_skips_a_link_to_the_store_install() {
        let vars = HashMap::from([("ProgramFiles", r"C:\Program Files"), ("SystemRoot", r"C:\Windows")]);
        let link = r"C:\Tools\pwsh.exe";
        let store = r"C:\Program Files\WindowsApps\Microsoft.PowerShell_7.7.0.0_x64__8wekyb3d8bbwe\pwsh.exe";
        let pf7 = r"C:\Program Files\PowerShell\7\pwsh.exe";
        let files = [pf7];
        let paths = HashMap::from([("pwsh.exe", vec![link])]);
        let var = |k: &str| vars.get(k).map(|v| v.to_string());
        let exists = |p: &Path| files.iter().any(|f| Path::new(f) == p);
        let on_path = |n: &str| paths.get(n).map(|v| v.iter().map(PathBuf::from).collect()).unwrap_or_default();
        let canonical = |p: &Path| (p == Path::new(link)).then(|| PathBuf::from(store));
        let env = Env { windows: true, var: &var, exists: &exists, on_path: &on_path, canonical: &canonical };
        assert!(!is_store_powershell(Path::new(link)), "the surface path does not mention WindowsApps");
        assert_eq!(find_powershell(&env).unwrap().path, link, "normal discovery keeps PATH order");
        assert_eq!(model_shell(None, &env, Some("windows-acl")).unwrap().path, pf7);
    }

    /// The real filesystem link resolution behind `Env::system`'s canonicalize.
    #[cfg(unix)]
    #[test]
    fn a_symlink_to_a_store_powershell_is_detected_by_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("WindowsApps");
        std::fs::create_dir_all(&store_dir).unwrap();
        let real = store_dir.join("pwsh.exe");
        std::fs::write(&real, "").unwrap();
        let link = dir.path().join("pwsh");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let env = Env::system();
        assert!(!is_store_powershell(&link), "the link's surface path is innocent");
        assert!(is_store_powershell_target(&link, &env));
    }

    /// On a real Windows host the *confined* selection must not be a Store/MSIX alias (the
    /// sandbox's restricted token cannot start one) and must actually run.
    #[cfg(windows)]
    #[test]
    fn confined_shell_starts_on_windows() {
        let env = Env::system();
        let ps = model_shell(None, &env, Some("windows-acl")).unwrap();
        assert!(!is_store_powershell(Path::new(&ps.path)), "{} is a Store/MSIX alias", ps.path);
        let out = std::process::Command::new(&ps.path)
            .args(["-NoProfile", "-NonInteractive", "-Command", "Write-Output powershell-ok"])
            .output()
            .expect("the resolved PowerShell starts");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8_lossy(&out.stdout).contains("powershell-ok"));
    }

    /// PowerShell by default inside the default-tier sandbox only; Git Bash with the
    /// enhanced tier, without a sandbox, or when the user set the shell.
    #[test]
    fn model_shell_is_powershell_only_in_the_default_tier_sandbox() {
        let vars = HashMap::from([("ProgramFiles", r"C:\Program Files"), ("SystemRoot", r"C:\Windows")]);
        let bash = r"C:\Program Files\Git\bin\bash.exe";
        let ps = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
        let none = HashMap::new();
        let files = [bash, ps];
        let (v, e, p, c) = win_env(&vars, &files, &none);
        let env = Env { windows: true, var: &v, exists: &e, on_path: &p, canonical: &c };
        let kind = |sp: Option<&str>, m: Option<&str>| model_shell(sp, &env, m).unwrap().kind;
        assert_eq!(kind(None, Some("windows-acl")), "powershell");
        assert_eq!(model_shell(None, &env, Some("windows-acl")).unwrap().path, ps);
        assert_eq!(kind(None, Some("windows-user")), "bash", "the enhanced tier runs Git Bash");
        assert_eq!(kind(None, None), "bash", "no sandbox: Git Bash as before");
        assert_eq!(kind(Some(bash), Some("windows-acl")), "bash", "a configured shell is the user's choice");
        // no launchable PowerShell: an actionable error instead of a shell that cannot start
        let only_bash = [bash];
        let (v, e, p, c) = win_env(&vars, &only_bash, &none);
        let env = Env { windows: true, var: &v, exists: &e, on_path: &p, canonical: &c };
        let err = model_shell(None, &env, Some("windows-acl")).unwrap_err();
        assert!(err.contains("outside the sandbox") && err.contains("Install PowerShell 7"), "{err}");
        // never on Unix
        let (v, e, p, c) = win_env(&vars, &files, &none);
        let env = Env { windows: false, var: &v, exists: &e, on_path: &p, canonical: &c };
        assert_ne!(model_shell(None, &env, Some("windows-acl")).unwrap().kind, "powershell");
    }

    /// Store/MSIX PowerShell is an App execution alias: the default-tier sandbox's restricted
    /// token cannot activate it, so confined selection must skip it and use an unpackaged
    /// PowerShell instead.
    #[test]
    fn confined_shell_skips_store_powershell_aliases() {
        let vars = HashMap::from([("ProgramFiles", r"C:\Program Files"), ("SystemRoot", r"C:\Windows")]);
        let alias = r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\pwsh.exe";
        let alias_ps = r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\powershell.exe";
        let store = r"C:\Program Files\WindowsApps\Microsoft.PowerShell_7.7.0.0_x64__8wekyb3d8bbwe\pwsh.exe";
        let tools = r"C:\Tools\pwsh.exe";
        let pf7 = r"C:\Program Files\PowerShell\7\pwsh.exe";
        let ps5 = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
        let none = HashMap::new();

        // an unpackaged pwsh later on PATH wins for the confined selection; normal discovery
        // keeps the user's PATH order (the Store build works outside the sandbox)
        let files: [&str; 0] = [];
        let paths = HashMap::from([("pwsh.exe", vec![alias, tools])]);
        let (v, e, p, c) = win_env_all(&vars, &files, &paths);
        let env = Env { windows: true, var: &v, exists: &e, on_path: &p, canonical: &c };
        assert_eq!(find_powershell(&env).unwrap().path, alias);
        assert_eq!(model_shell(None, &env, Some("windows-acl")).unwrap().path, tools);

        // only the alias, with an unpackaged PowerShell 7 install: the install's pwsh
        let files = [pf7];
        let paths = HashMap::from([("pwsh.exe", vec![alias])]);
        let (v, e, p, c) = win_env_all(&vars, &files, &paths);
        let env = Env { windows: true, var: &v, exists: &e, on_path: &p, canonical: &c };
        assert_eq!(model_shell(None, &env, Some("windows-acl")).unwrap().path, pf7);

        // Store pwsh (alias or packaged) and the Store powershell alias: Windows PowerShell 5.1
        let files = [ps5];
        let paths = HashMap::from([
            (
                "pwsh.exe",
                vec![alias, store, r"C:\PROGRAM FILES\WINDOWSAPPS\MICROSOFT.POWERSHELL_8WEKYB3D8BBWE\PWSH.EXE"],
            ),
            ("powershell.exe", vec![alias_ps]),
        ]);
        let (v, e, p, c) = win_env_all(&vars, &files, &paths);
        let env = Env { windows: true, var: &v, exists: &e, on_path: &p, canonical: &c };
        assert_eq!(model_shell(None, &env, Some("windows-acl")).unwrap().path, ps5);

        // nothing launchable: an actionable error naming the alias and the checked locations
        let files: [&str; 0] = [];
        let paths = HashMap::from([("pwsh.exe", vec![alias])]);
        let (v, e, p, c) = win_env_all(&vars, &files, &paths);
        let env = Env { windows: true, var: &v, exists: &e, on_path: &p, canonical: &c };
        let err = model_shell(None, &env, Some("windows-acl")).unwrap_err();
        for want in [alias, "Store/MSIX", "Install PowerShell 7", "outside the sandbox", r"PowerShell\7"] {
            assert!(err.contains(want), "{want} missing from: {err}");
        }

        // not a Store alias: a directory that merely contains "WindowsApps", or a normal install
        assert!(!is_store_powershell(Path::new(r"C:\Portable\NotWindowsApps\pwsh.exe")));
        assert!(!is_store_powershell(Path::new(pf7)));
        assert!(is_store_powershell(Path::new(alias)));
        assert!(is_store_powershell(Path::new(store)));
        assert!(is_store_powershell(Path::new(r"C:\PROGRAM FILES\WINDOWSAPPS\MICROSOFT.POWERSHELL\PWSH.EXE")));

        // a confined launch rewrites a Store alias program to the unpackaged PowerShell
        let files = [pf7];
        let (v, e, p, c) = win_env_all(&vars, &files, &none);
        let env = Env { windows: true, var: &v, exists: &e, on_path: &p, canonical: &c };
        assert_eq!(confined_powershell_program(Path::new(alias), &env).unwrap().as_deref(), Some(pf7));
        assert_eq!(confined_powershell_program(Path::new(pf7), &env).unwrap(), None, "no replacement needed");
        let files: [&str; 0] = [];
        let (v, e, p, c) = win_env_all(&vars, &files, &none);
        let env = Env { windows: true, var: &v, exists: &e, on_path: &p, canonical: &c };
        let err = confined_powershell_program(Path::new(alias), &env).unwrap_err();
        assert!(err.contains("Install PowerShell 7") && err.contains("Store/MSIX"), "{err}");
    }

    #[test]
    fn wsl_paths() {
        assert_eq!(to_wsl_path(r"C:\Users\me\x y").as_deref(), Some("/mnt/c/Users/me/x y"));
        assert_eq!(to_wsl_path("C:/Users/me").as_deref(), Some("/mnt/c/Users/me"));
        assert_eq!(to_wsl_path(r"C:\").as_deref(), Some("/mnt/c"));
        assert_eq!(to_wsl_path("D:").as_deref(), Some("/mnt/d"));
        assert_eq!(to_wsl_path("C:foo"), None);
        assert_eq!(to_wsl_path(r"C:dir\file"), None);
        assert_eq!(to_wsl_path("C:."), None);
        assert_eq!(to_wsl_path("/home/me"), None);
        assert_eq!(from_wsl_path("/mnt/c/Users/me").as_deref(), Some(r"C:\Users\me"));
        assert_eq!(from_wsl_path("/mnt/d").as_deref(), Some(r"D:\"));
        assert_eq!(from_wsl_path("/mnt/wsl/x"), None);
        assert_eq!(from_wsl_path("/home/me"), None);
    }

    #[test]
    fn unix_prefers_bash_or_zsh_shell() {
        let vars = HashMap::from([("SHELL", "/usr/bin/fish")]);
        let files = ["/bin/bash"];
        let none = HashMap::new();
        let (v, e, p, c) = win_env(&vars, &files, &none);
        let env = Env { windows: false, var: &v, exists: &e, on_path: &p, canonical: &c };
        let c = find_shell(None, &env).unwrap();
        assert_eq!((c.path.as_str(), c.args.clone()), ("/bin/bash", vec!["-lc".to_string()]));
        let vars = HashMap::from([("SHELL", "/opt/zsh")]);
        let (v, e, p, c) = win_env(&vars, &files, &none);
        let env = Env { windows: false, var: &v, exists: &e, on_path: &p, canonical: &c };
        assert_eq!(find_shell(None, &env).unwrap().kind, "zsh");
    }

    /// #259: a Windows shell reports how long a one-shot script may be before it must travel in
    /// the environment instead of on the command line; the stdin transport and Unix have none.
    #[test]
    fn windows_shells_report_their_argv_script_limit() {
        let vars = HashMap::from([
            ("ProgramFiles", r"C:\Program Files"),
            ("ProgramFiles(x86)", r"C:\Program Files (x86)"),
            ("SystemRoot", r"C:\Windows"),
        ]);
        let none = HashMap::new();
        let git_bash = r"C:\Program Files\Git\bin\bash.exe";
        let files = [git_bash];
        let (v, e, p, c) = win_env(&vars, &files, &none);
        let env = Env { windows: true, var: &v, exists: &e, on_path: &p, canonical: &c };
        assert_eq!(find_shell(None, &env).unwrap().argv_limit, Some(WINDOWS_BASH_ARGV_LIMIT));
        // MSYS2/Cygwin bash, and sh as a Windows shell, share the Cygwin limit
        for shell in [r"C:\msys64\usr\bin\bash.exe", r"C:\cygwin64\bin\sh.exe"] {
            let files = [shell];
            let (v, e, p, c) = win_env(&vars, &files, &none);
            let env = Env { windows: true, var: &v, exists: &e, on_path: &p, canonical: &c };
            assert_eq!(find_shell(Some(shell), &env).unwrap().argv_limit, Some(WINDOWS_BASH_ARGV_LIMIT), "{shell}");
        }
        // the legacy WSL launcher already reads its script from stdin: no argv limit to apply
        let path = HashMap::from([("bash.exe", r"C:\Windows\System32\bash.exe")]);
        let (v, e, p, c) = win_env(&vars, &[], &path);
        let env = Env { windows: true, var: &v, exists: &e, on_path: &p, canonical: &c };
        assert_eq!(find_shell(None, &env).unwrap().argv_limit, None);
        // PowerShell: CreateProcessW's 32,767 code units minus the fixed switches and quoting
        let ps = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
        let ps_files = [ps];
        let (v, e, p, c) = win_env(&vars, &ps_files, &none);
        let env = Env { windows: true, var: &v, exists: &e, on_path: &p, canonical: &c };
        assert_eq!(find_powershell(&env).unwrap().argv_limit, Some(WINDOWS_POWERSHELL_ARGV_LIMIT));
        // Unix keeps argv: the Windows command-line limits do not apply
        let (v, e, p, c) = win_env(&vars, &files, &none);
        let env = Env { windows: false, var: &v, exists: &e, on_path: &p, canonical: &c };
        assert_eq!(find_shell(None, &env).unwrap().argv_limit, None);
    }

    /// #259: a script within the shell's serialized command-line budget keeps the old command
    /// line; a longer one goes in numbered environment variables behind a short runner, and
    /// stdin/cwd stay untouched.
    #[test]
    fn a_long_script_moves_out_of_argv() {
        let program = r"C:\Program Files\Git\bin\bash.exe";
        let bash = ["-c".to_string()];
        let budget = WINDOWS_BASH_ARGV_LIMIT;
        // short: `bash -c <script>` exactly as before, no environment
        let c = script_command(program, "bash", &bash, Transport::Argv, Some(budget), "echo hi").unwrap();
        assert_eq!(c.args, ["-c", "echo hi"]);
        assert_eq!((c.input, c.env), (None, vec![]));
        // at the budget: still argv (the budget is the longest serialized line that fits)
        let base = windows_command_line_units(program, &bash) + 1; // + the separating space
        let at = "a".repeat(budget - base);
        assert_eq!(windows_command_line_units(program, &[bash[0].clone(), at.clone()]), budget);
        assert_eq!(script_command(program, "bash", &bash, Transport::Argv, Some(budget), &at).unwrap().args[1], at);
        // one byte more: the command line is `-c <runner>` and the script is in the environment
        let long = "a".repeat(budget - base + 1);
        let c = script_command(program, "bash", &bash, Transport::Argv, Some(budget), &long).unwrap();
        assert_eq!(c.args.len(), 2);
        assert_eq!(c.args[0], "-c");
        assert!(c.args[1].starts_with("__mare_command=\""), "{}", c.args[1]);
        assert!(c.args[1].contains("${MARE_BASH_COMMAND_0?") && c.args[1].ends_with("eval -- \"$__mare_command\""));
        assert_eq!(c.env, [("MARE_BASH_COMMAND_0".to_string(), long)]);
        assert_eq!(c.input, None);
        // PowerShell: the same over -Command, into MARE_POWERSHELL_COMMAND_*
        let ps: Vec<String> = POWERSHELL_ARGS.iter().map(|s| s.to_string()).collect();
        let pwsh = r"C:\Program Files\PowerShell\7\pwsh.exe";
        let script = "$s = 'x'; Write-Output $s.Length".to_string() + &" ".repeat(33_000);
        let c = script_command(pwsh, "powershell", &ps, Transport::Argv, Some(WINDOWS_POWERSHELL_ARGV_LIMIT), &script)
            .unwrap();
        assert_eq!(&c.args[..5], &POWERSHELL_ARGS[..]);
        assert!(c.args[5].contains("$null -eq $env:MARE_POWERSHELL_COMMAND_0"));
        assert!(c.args[5].contains("Remove-Item Env:MARE_POWERSHELL_COMMAND_0"));
        assert!(c.args[5].ends_with("Invoke-Expression $__mare_command"));
        assert_eq!(c.env[0].0, "MARE_POWERSHELL_COMMAND_0");
        // several chunks, numbered in order
        let many = "b".repeat(SCRIPT_CHUNK_BYTES * 2 + 1);
        let c = script_command(program, "bash", &bash, Transport::Argv, Some(budget), &many).unwrap();
        assert_eq!(c.env.len(), 3);
        assert_eq!(
            c.env.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            ["MARE_BASH_COMMAND_0", "MARE_BASH_COMMAND_1", "MARE_BASH_COMMAND_2"]
        );
        assert_eq!(c.env.iter().map(|(_, v)| v.as_str()).collect::<String>(), many);
        assert!(c.args[1].contains("unset MARE_BASH_COMMAND_0 MARE_BASH_COMMAND_1 MARE_BASH_COMMAND_2"));
        // the stdin transport (legacy WSL launcher) is unchanged
        let c = script_command(program, "wsl", &["-s".to_string()], Transport::Stdin, None, "echo hi").unwrap();
        assert_eq!((c.args, c.input.as_deref(), c.env), (vec!["-s".to_string()], Some("echo hi"), vec![]));
    }

    /// #259: quoting and backslash escapes count toward CreateProcessW's 32,767-unit line. A
    /// 22,970-byte script full of quotes stays under every raw-length budget but serializes past
    /// the limit, so it must take the environment transport (the review's 33,247-unit case).
    #[test]
    fn escaped_scripts_count_the_serialized_command_line() {
        let pwsh = r"C:\Program Files\PowerShell\7\pwsh.exe";
        let ps: Vec<String> = POWERSHELL_ARGS.iter().map(|s| s.to_string()).collect();
        // `\"` pairs: the MSVC rule turns each pair into four units (three backslashes + quote)
        let script = "\\\"".repeat(11_000);
        assert_eq!(script.len(), 22_000);
        let line = windows_command_line_units(pwsh, &[ps.clone(), vec![script.clone()]].concat());
        assert!(line > 32_767, "the serialized line must exceed CreateProcessW's limit: {line}");
        let c = script_command(pwsh, "powershell", &ps, Transport::Argv, Some(WINDOWS_POWERSHELL_ARGV_LIMIT), &script)
            .unwrap();
        assert!(!c.env.is_empty(), "a line over the limit must not stay in argv");
        // the same length without escaping still fits in argv
        let plain = "a".repeat(22_000);
        assert!(windows_command_line_units(pwsh, &[ps.clone(), vec![plain.clone()]].concat()) < 32_767);
        let c = script_command(pwsh, "powershell", &ps, Transport::Argv, Some(WINDOWS_POWERSHELL_ARGV_LIMIT), &plain)
            .unwrap();
        assert!(c.env.is_empty() && c.args.last().is_some_and(|arg| arg == &plain));
        // the length is the shared serializer's UTF-16 count, not a second quoting rule
        let argv = ["p".to_string(), "a b".to_string(), "a\\\"b".to_string()];
        assert_eq!(
            windows_command_line_units(&argv[0], &argv[1..]),
            crate::platform::cmdline::argv_to_command_line(&argv).encode_utf16().count()
        );
        // the unit helper matches the quoting rules on the edges
        assert_eq!(windows_command_line_units("p", &[]), 1);
        assert_eq!(windows_command_line_units("p", &[String::new()]), 4, "empty argument is `\"\"`");
        assert_eq!(windows_command_line_units("p", &["a b".to_string()]), 7, "quoted argument");
        assert_eq!(windows_command_line_units("p", &["a\\b".to_string()]), 5, "backslash kept as is");
        assert_eq!(windows_command_line_units("p", &["a\\\"b".to_string()]), 10, "backslash before a quote doubles");
    }

    /// Chunks split at UTF-8 boundaries (an environment value must be valid text) and every chunk
    /// stays under the 32,767-unit Windows environment-string limit; even a 1 MiB script leaves a
    /// runner that fits the bash command line.
    #[test]
    fn script_chunks_keep_characters_whole() {
        let program = r"C:\Program Files\Git\bin\bash.exe";
        let script = "\u{1f9ca}".repeat(SCRIPT_CHUNK_BYTES * 2);
        let c = script_command(program, "bash", &["-c".to_string()], Transport::Argv, Some(8192), &script).unwrap().env;
        assert!(c.len() >= 2);
        assert_eq!(c.iter().map(|(_, v)| v.as_str()).collect::<String>(), script);
        for (_, chunk) in &c {
            assert!(chunk.len() <= SCRIPT_CHUNK_BYTES && chunk.encode_utf16().count() <= 32_767, "{}", chunk.len());
        }
        // a whole script just over the chunk size is exactly two chunks, the second one short
        let script = format!("{}{}", "b".repeat(SCRIPT_CHUNK_BYTES), "c");
        let env =
            script_command(program, "bash", &["-c".to_string()], Transport::Argv, Some(8192), &script).unwrap().env;
        assert_eq!(env.iter().map(|(_, v)| v.len()).collect::<Vec<_>>(), [SCRIPT_CHUNK_BYTES, 1]);
        // the largest transported script still leaves a runner under Cygwin's ~8 KiB cut
        let big = "d".repeat(SCRIPT_MAX_BYTES);
        let c = script_command(program, "bash", &["-c".to_string()], Transport::Argv, Some(8192), &big).unwrap();
        assert_eq!(c.env.len(), SCRIPT_MAX_BYTES / SCRIPT_CHUNK_BYTES);
        assert!(windows_command_line_units(program, &c.args) <= WINDOWS_BASH_ARGV_LIMIT);
    }

    /// A script beyond the transport's ceiling gets a specific diagnostic, not an OS spawn error.
    #[test]
    fn an_oversized_script_is_refused_with_a_diagnostic() {
        let program = r"C:\Program Files\Git\bin\bash.exe";
        let err = script_command(
            program,
            "bash",
            &["-c".to_string()],
            Transport::Argv,
            Some(8192),
            &"a".repeat(SCRIPT_MAX_BYTES + 1),
        )
        .unwrap_err();
        assert!(err.contains("write it to a file"), "{err}");
        assert!(err.contains("1048577"), "{err}");
        // an environment string ends at NUL: carrying it would silently cut the script
        let err =
            script_command(program, "bash", &["-c".to_string()], Transport::Argv, Some(8192), &"a\0b".repeat(4096))
                .unwrap_err();
        assert!(err.contains("NUL") && err.contains("write it to a file"), "{err}");
    }

    /// #259 on a real bash: a 40 KiB script runs whole through the environment transport, the
    /// variable is gone from the command's own environment and from a child's, and stdin stays
    /// available.
    #[cfg(unix)]
    #[test]
    fn long_scripts_run_through_the_environment_transport() {
        let script = format!(
            "printf 'status=%s\\n' \"$?\"\n\
             __pad='{}'\n\
             printf 'len=%s\\n' \"${{#__pad}}\"\n\
             printf 'var=%s\\n' \"${{MARE_BASH_COMMAND_0-unset}}\"\n\
             printf 'env-count=%s\\n' \"$(env | grep -c '^MARE_BASH_COMMAND_')\"\n\
             printf 'child=%s\\n' \"$(sh -c 'printf %s \"${{MARE_BASH_COMMAND_0-unset}}\"')\"\n\
             IFS= read -r line; printf 'got:%s\\n' \"$line\"\n\
             exit 7\n",
            "a".repeat(40_000)
        );
        let c = script_command("/bin/bash", "bash", &["-c".to_string()], Transport::Argv, Some(8192), &script).unwrap();
        assert_eq!(c.env.len(), 3);
        let mut child = std::process::Command::new("/bin/bash");
        child
            .args(&c.args)
            .envs(c.env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = child.spawn().unwrap();
        {
            use std::io::Write as _;
            child.stdin.as_mut().unwrap().write_all(b"hello\n").unwrap();
        }
        let out = child.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(7), "{text} {}", String::from_utf8_lossy(&out.stderr));
        assert!(text.contains("status=0"), "{text}");
        assert!(text.contains("got:hello"), "stdin must still reach the command: {text}");
        assert!(text.contains("len=40000"), "{text}");
        // the runner drops the transport variables before the script runs: neither the command's
        // nor a child's environment has them
        assert!(text.contains("var=unset"), "the transport variable must be unset: {text}");
        assert!(text.contains("env-count=0"), "no transport variable may reach the command: {text}");
        assert!(text.contains("child=unset"), "no transport variable may reach a child: {text}");
        // a caller that appends the runner to argv without the environment fails with a clear
        // message instead of running an empty script
        let missing = std::process::Command::new("/bin/bash").args(&c.args).env_clear().output().unwrap();
        assert!(!missing.status.success());
        assert!(
            String::from_utf8_lossy(&missing.stderr).contains("the script was not passed in MARE_BASH_COMMAND_0"),
            "{}",
            String::from_utf8_lossy(&missing.stderr)
        );
    }

    /// #259 on the real Windows shells: Git Bash and PowerShell run a script longer than their
    /// command line allows through the environment transport.
    #[cfg(windows)]
    #[test]
    fn long_scripts_run_on_windows_bash_and_powershell() {
        let env = Env::system();
        let run = |cfg: &ShellConfig, script: &str| -> (Option<i32>, String) {
            let c = script_command(&cfg.path, cfg.kind, &cfg.args, cfg.transport, cfg.argv_limit, script).unwrap();
            assert!(!c.env.is_empty(), "{}: a long script must use the environment transport", cfg.path);
            let out = std::process::Command::new(&cfg.path)
                .args(&c.args)
                .envs(c.env.iter().map(|(k, v)| (k, v)))
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned())
        };
        // a host whose bash is the legacy WSL launcher is covered by the stdin unit test
        if let Ok(bash) = find_shell(None, &env)
            && bash.transport == Transport::Argv
        {
            // Trigger: a multi-line quoted script just over Cygwin's ~8 KiB argv cut;
            // the old argv path runs only part of it, the transport runs every line
            let script = format!(
                "printf 'START\\n'; # {}\nprintf 'DONE\\n'\np='{}'; printf 'len=%s\\n' \"${{#p}}\"",
                "a ".repeat(4_500),
                "b".repeat(9_000)
            );
            let (code, out) = run(&bash, &script);
            assert_eq!(code, Some(0), "{}: {out}", bash.path);
            assert!(out.contains("START"), "{}: {out}", bash.path);
            assert!(out.contains("DONE"), "{}: the script was cut: {out}", bash.path);
            assert!(out.contains("len=9000"), "{}: the script was cut: {out}", bash.path);
        }
        if let Ok(ps) = find_powershell(&env) {
            // a plain 40,000-character script is over CreateProcessW's limit before the fix
            let script = format!("$p = '{}'; Write-Output $p.Length", "b".repeat(40_000));
            let (code, out) = run(&ps, &script);
            assert_eq!(code, Some(0), "{}: {out}", ps.path);
            assert!(out.contains("40000"), "{}: {out}", ps.path);
            // 11,000 quote-backslash pairs stay under 24,000 raw bytes but serialize past 32,767
            let script = format!("$p = '{}'; Write-Output $p.Length", "\\\"".repeat(11_000));
            let (code, out) = run(&ps, &script);
            assert_eq!(code, Some(0), "{}: {out}", ps.path);
            assert!(out.contains("22000"), "{}: {out}", ps.path);
        }
    }

    #[test]
    fn repro_301_unix_non_login_shell_uses_dash_c() {
        let vars = HashMap::from([("SHELL", "/bin/bash")]);
        let files = ["/bin/bash"];
        let none = HashMap::new();
        let (v, e, p, c) = win_env(&vars, &files, &none);
        let env = Env { windows: false, var: &v, exists: &e, on_path: &p, canonical: &c };
        let c = find_shell_with_login(None, &env, false).unwrap();
        assert_eq!((c.path.as_str(), c.args.clone()), ("/bin/bash", vec!["-c".to_string()]));
        let configured = find_shell_with_login(Some("/bin/bash"), &env, false).unwrap();
        assert_eq!((configured.path.as_str(), configured.args.clone()), ("/bin/bash", vec!["-c".to_string()]));
        // Ensure find_shell preserves default login (-lc) when login is not disabled.
        let def = find_shell(None, &env).unwrap();
        assert_eq!(def.args, vec!["-lc".to_string()]);
    }

    #[test]
    fn windows_bash_short_backslash_and_leading_dash_use_safe_transport() {
        let program = r"C:\Program Files\Git\bin\bash.exe";
        let bash = ["-c".to_string()];
        let budget = WINDOWS_BASH_ARGV_LIMIT;

        for script in [
            r"printf '%s' 'C:\Users\name\file'",
            r#"printf '%s' 'a\"b\\c\'"#,
            r"printf '%s' 'trailing\'",
            "x='a';echo",
            "echo{1,2}",
            "{ls;pwd}",
            "(ls;pwd)",
            "~user/cmd",
        ] {
            let bs = script_command(program, "bash", &bash, Transport::Argv, Some(budget), script).unwrap();
            assert!(!bs.env.is_empty(), "short Windows Git Bash script {script:?} must use env transport: {bs:?}");
            assert_eq!(bs.env, [("MARE_BASH_COMMAND_0".to_string(), script.to_string())]);
            assert!(
                bs.args.last().is_some_and(|a| a.contains("eval -- \"$__mare_command\"")),
                "bash runner must pass `--` before \"$__mare_command\": {bs:?}"
            );
        }

        for script in ["-x_nonexistent; echo leading-dash-ok", "+x;echo"] {
            let opt = script_command(program, "bash", &bash, Transport::Argv, Some(budget), script).unwrap();
            assert!(
                opt.args
                    .last()
                    .is_some_and(|a| a.contains("eval -- \"$__mare_command\"") || opt.args.contains(&"--".to_string())),
                "leading option script {script:?} must guard against option parsing: {opt:?}"
            );

            // Unix leading-option script also receives `--` before the script argument.
            let unix_opt = script_command("/bin/bash", "bash", &bash, Transport::Argv, None, script).unwrap();
            assert_eq!(unix_opt.args, ["-c", "--", script]);
        }

        // Strict POSIX `sh` runner avoids `eval --` (dash exits 127 on `eval --`) while guarding options.
        let sh_opt = script_command(
            r"C:\Program Files\Git\bin\sh.exe",
            "sh",
            &bash,
            Transport::Argv,
            Some(budget),
            "-x_nonexistent; echo sh-ok",
        )
        .unwrap();
        assert!(
            sh_opt.args.last().is_some_and(|a| a.ends_with("eval \" $__mare_command\"")),
            "sh runner must avoid `eval --` for POSIX dash compatibility: {sh_opt:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn leading_dash_and_backslash_scripts_execute_through_bash_runner() {
        for (shell_path, kind, flag) in
            [("/bin/bash", "bash", "-c"), ("/bin/bash", "bash", "-lc"), ("/bin/sh", "sh", "-c")]
        {
            for (script, expected) in [
                (r"printf '%s' 'C:\Users\name\file'", r"C:\Users\name\file"),
                (r#"printf '%s' 'a\"b\\c\'"#, r#"a\"b\\c\"#),
                (r"printf '%s' 'trailing\'", r"trailing\"),
                (r"-x_nonexistent; printf '%s' 'dash\ok'", r"dash\ok"),
                (r"+x; printf '%s' 'plus\ok'", r"plus\ok"),
                (r"printf '%s' 'x'\''y'", "x'y"),
            ] {
                let c = script_command(
                    r"C:\Program Files\Git\bin\bash.exe",
                    kind,
                    &[flag.to_string()],
                    Transport::Argv,
                    Some(WINDOWS_BASH_ARGV_LIMIT),
                    script,
                )
                .unwrap();
                let out = std::process::Command::new(shell_path)
                    .args(&c.args)
                    .envs(c.env.iter().map(|(k, v)| (k, v)))
                    .stdin(std::process::Stdio::null())
                    .output()
                    .unwrap();
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(
                    out.status.success(),
                    "{shell_path} {flag} failed for {script:?}: status={:?} stderr={stderr:?}",
                    out.status
                );
                assert_eq!(stdout, expected, "{shell_path} {flag} script={script:?} stderr={stderr:?}");
                assert!(!stderr.contains("invalid option"), "{shell_path} {flag} script={script:?} stderr={stderr:?}");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn short_windows_git_bash_preserves_backslashes_and_leading_dash() {
        let env = Env::system();
        let Ok(bash) = find_shell(None, &env) else {
            return;
        };
        if bash.transport != Transport::Argv {
            return;
        }
        for flag in ["-c", "-lc"] {
            for (script, expected) in [
                (r"printf '%s' 'C:\Users\name\file'", r"C:\Users\name\file"),
                (r#"printf '%s' 'a\"b\\c\'"#, r#"a\"b\\c\"#),
                (r"printf '%s' 'trailing\'", r"trailing\"),
                (r"-x_nonexistent; printf '%s' 'dash\ok'", r"dash\ok"),
                (r"+x; printf '%s' 'plus\ok'", r"plus\ok"),
                ("IFS=,;printf${IFS}%s${IFS}'a*b?c[d]'", "a*b?c[d]"),
                ("IFS=,;printf${IFS}%s${IFS}x{1,2}", "x1printf%sx2"),
                ("(IFS=,;printf${IFS}%s${IFS}paren)", "paren"),
                ("@echo", ""),
                ("~user", ""),
            ] {
                if matches!(script, "@echo" | "~user") {
                    // Assert env transport is selected for unquoted leading `@` / `~` independently without failing on missing commands.
                    let c = script_command(
                        &bash.path,
                        bash.kind,
                        &[flag.to_string()],
                        bash.transport,
                        bash.argv_limit,
                        script,
                    )
                    .unwrap();
                    assert!(!c.env.is_empty(), "{}: expected env transport for {script:?}", bash.path);
                    continue;
                }
                let c =
                    script_command(&bash.path, bash.kind, &[flag.to_string()], bash.transport, bash.argv_limit, script)
                        .unwrap();
                assert!(!c.env.is_empty(), "{}: expected env transport for {script:?}", bash.path);
                let out = std::process::Command::new(&bash.path)
                    .args(&c.args)
                    .envs(c.env.iter().map(|(k, v)| (k, v)))
                    .stdin(std::process::Stdio::null())
                    .output()
                    .unwrap();
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(
                    out.status.success(),
                    "{} {flag} failed for {script:?}: status={:?} stderr={stderr:?}",
                    bash.path,
                    out.status
                );
                assert_eq!(stdout, expected, "flag={flag} script={script:?} stderr={stderr:?}");
                assert!(!stderr.contains("eval: -x"), "flag={flag} script={script:?} stderr={stderr:?}");
            }
            // Verify unquoted `@` and `~` tokens actually roundtrip/expand cleanly through MSYS2/Git Bash.
            let at_cmd = script_command(
                &bash.path,
                bash.kind,
                &[flag.to_string()],
                bash.transport,
                bash.argv_limit,
                "printf %s @literal",
            )
            .unwrap();
            let at_out = std::process::Command::new(&bash.path)
                .args(&at_cmd.args)
                .envs(at_cmd.env.iter().map(|(k, v)| (k, v)))
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert!(at_out.status.success(), "{flag} failed for @literal: {:?}", at_out.status);
            assert_eq!(String::from_utf8_lossy(&at_out.stdout), "@literal");

            let tilde_script = "~;IFS=,;p=~;printf$IFS%s=%s$IFS$p$IFS$HOME";
            let tilde_cmd = script_command(
                &bash.path,
                bash.kind,
                &[flag.to_string()],
                bash.transport,
                bash.argv_limit,
                tilde_script,
            )
            .unwrap();
            assert!(!tilde_cmd.env.is_empty(), "{}: expected env transport for {tilde_script:?}", bash.path);
            let tilde_out = std::process::Command::new(&bash.path)
                .args(&tilde_cmd.args)
                .envs(tilde_cmd.env.iter().map(|(k, v)| (k, v)))
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert!(tilde_out.status.success(), "{flag} failed for {tilde_script:?}: {:?}", tilde_out.status);
            let tilde_stdout = String::from_utf8_lossy(&tilde_out.stdout);
            let (expanded, home) = tilde_stdout
                .split_once('=')
                .unwrap_or_else(|| panic!("expected '<expanded>=<$HOME>', got {tilde_stdout:?}"));
            assert!(!expanded.is_empty() && expanded != "~", "expected `~` to expand, got {expanded:?}");
            assert_eq!(expanded, home, "expected `~` to expand to $HOME ({home:?}), got {expanded:?}");
        }
    }
}
