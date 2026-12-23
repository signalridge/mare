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
fn win_env_all<'a>(vars: &'a HashMap<&str, &str>, files: &'a [&str], path: &'a HashMap<&str, Vec<&str>>) -> Fakes<'a> {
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
        ("pwsh.exe", vec![alias, store, r"C:\PROGRAM FILES\WINDOWSAPPS\MICROSOFT.POWERSHELL_8WEKYB3D8BBWE\PWSH.EXE"]),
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
    let c =
        script_command(pwsh, "powershell", &ps, Transport::Argv, Some(WINDOWS_POWERSHELL_ARGV_LIMIT), &script).unwrap();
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
    let c =
        script_command(pwsh, "powershell", &ps, Transport::Argv, Some(WINDOWS_POWERSHELL_ARGV_LIMIT), &script).unwrap();
    assert!(!c.env.is_empty(), "a line over the limit must not stay in argv");
    // the same length without escaping still fits in argv
    let plain = "a".repeat(22_000);
    assert!(windows_command_line_units(pwsh, &[ps.clone(), vec![plain.clone()]].concat()) < 32_767);
    let c =
        script_command(pwsh, "powershell", &ps, Transport::Argv, Some(WINDOWS_POWERSHELL_ARGV_LIMIT), &plain).unwrap();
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
    let env = script_command(program, "bash", &["-c".to_string()], Transport::Argv, Some(8192), &script).unwrap().env;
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
    let err = script_command(program, "bash", &["-c".to_string()], Transport::Argv, Some(8192), &"a\0b".repeat(4096))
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
    for (shell_path, kind, flag) in [("/bin/bash", "bash", "-c"), ("/bin/bash", "bash", "-lc"), ("/bin/sh", "sh", "-c")]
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
                let c =
                    script_command(&bash.path, bash.kind, &[flag.to_string()], bash.transport, bash.argv_limit, script)
                        .unwrap();
                assert!(!c.env.is_empty(), "{}: expected env transport for {script:?}", bash.path);
                continue;
            }
            let c = script_command(&bash.path, bash.kind, &[flag.to_string()], bash.transport, bash.argv_limit, script)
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
        let tilde_cmd =
            script_command(&bash.path, bash.kind, &[flag.to_string()], bash.transport, bash.argv_limit, tilde_script)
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
