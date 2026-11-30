//! Shell discovery: which shell runs model commands and `!cmd`, plus PowerShell and
//! WSL path helpers. Everything here is a pure function over an injected environment so the
//! Windows rules are unit-tested on every platform.
//!
//! Lua: `mare.proc.shell{shell_path?, model?}` → `{path, args, transport = "argv"|"stdin", kind}`
//! or `nil, err` (the error lists every location checked; `model = true`: the default shell for
//! model commands under the current sandbox, see [`model_shell`]); `mare.proc.powershell()` →
//! `{path, args}` or `nil, err`; `mare.proc.wsl_path(p)` / `mare.proc.windows_path(p)`.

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
}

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
        };
    }
    // Git Bash and MSYS bash run a login shell fine, but `-l` would cd to $HOME there; keep the
    // Unix behaviour (login shell: picks up mise/asdf/nvm from profiles) on Unix only
    let flag = if login && !env.windows { "-lc" } else { "-c" };
    ShellConfig { path: path.to_string(), args: vec![flag.into()], transport: Transport::Argv, kind: kind_of(path) }
}

/// Resolve the shell for model commands. `shell_path` is the user's setting (`tools.shell`).
///
/// - Unix: `shell_path`, else `$SHELL` when it is bash or zsh, else `/bin/bash`, `bash` on PATH,
///   then `sh`.
/// - Windows: `shell_path` → `%ProgramFiles%\Git\bin\bash.exe` →
///   `%ProgramFiles(x86)%\Git\bin\bash.exe` → `bash.exe` on PATH. The legacy WSL launcher gets
///   the command on stdin. Nothing found → an error listing every location checked.
pub fn find_shell(shell_path: Option<&str>, env: &Env) -> Result<ShellConfig, String> {
    let mut checked = vec![];
    if let Some(p) = shell_path.filter(|p| !p.is_empty()) {
        if (env.exists)(Path::new(p)) || !(env.on_path)(p).is_empty() {
            let p = if (env.exists)(Path::new(p)) {
                p.to_string()
            } else {
                (env.on_path)(p).first().map(|x| x.to_string_lossy().into_owned()).unwrap_or_else(|| p.to_string())
            };
            return Ok(bash_config(&p, env, true));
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
        return Ok(bash_config(&sh, env, true));
    }
    if (env.exists)(Path::new("/bin/bash")) {
        return Ok(bash_config("/bin/bash", env, true));
    }
    if let Some(p) = (env.on_path)("bash").first() {
        return Ok(bash_config(&p.to_string_lossy(), env, true));
    }
    Ok(ShellConfig { path: "sh".into(), args: vec!["-c".into()], transport: Transport::Argv, kind: "sh" })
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
    let configured = shell_path.is_some_and(|p| !p.is_empty());
    if env.windows && !configured && mechanism == Some("windows-acl") {
        let mut checked = vec![];
        return match find_confined_powershell(env, &mut checked) {
            Some(ps) => Ok(ps),
            None => Err(confined_powershell_missing(&checked)),
        };
    }
    find_shell(shell_path, env)
}

/// `C:\Users\me\x` → `/mnt/c/Users/me/x` (only the default `/mnt/<drive>` mount root).
pub fn to_wsl_path(p: &str) -> Option<String> {
    let b = p.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        let rest = p[2..].replace('\\', "/");
        let rest = rest.trim_start_matches('/');
        let drive = (b[0] as char).to_ascii_lowercase();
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

fn config_table(lua: &Lua, c: &ShellConfig) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("path", c.path.clone())?;
    t.set("args", c.args.clone())?;
    t.set("transport", if c.transport == Transport::Stdin { "stdin" } else { "argv" })?;
    t.set("kind", c.kind)?;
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
    proc_t.set(
        "shell",
        lua.create_function(|lua, opts: Option<Table>| {
            let sp: Option<String> = opts.as_ref().map(|t| t.get("shell_path")).transpose()?.flatten();
            let model: bool =
                opts.as_ref().map(|t| t.get::<Option<bool>>("model")).transpose()?.flatten() == Some(true);
            let powershell: bool =
                opts.as_ref().map(|t| t.get::<Option<bool>>("powershell")).transpose()?.flatten() == Some(true);
            if !model {
                return ret(lua, find_shell(sp.as_deref(), &Env::system()));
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
            ret(lua, model_shell(sp.as_deref(), &Env::system(), mechanism))
        })?,
    )?;
    proc_t.set(
        "powershell",
        lua.create_function(|lua, ()| {
            if !cfg!(windows) {
                return ret(lua, Err("the powershell tool is only available on Windows".into()));
            }
            ret(lua, find_powershell(&Env::system()))
        })?,
    )?;
    proc_t.set("wsl_path", lua.create_function(|_, p: String| Ok(to_wsl_path(&p)))?)?;
    proc_t.set("windows_path", lua.create_function(|_, p: String| Ok(from_wsl_path(&p)))?)?;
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
    /// target decides (as in codex), so the unpackaged install is still chosen.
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
        assert_eq!(to_wsl_path("D:").as_deref(), Some("/mnt/d"));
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
}
