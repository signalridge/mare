use super::{first_windows_which_match, open_url_with, which_path, windows_which_path};
use std::ffi::{OsStr, OsString};
use std::path::Path;

#[test]
fn open_url_respects_browser_true_and_falls_back_when_unset() {
    let mut fallback_calls = 0usize;
    open_url_with("http://127.0.0.1/authorize?client_id=test-client", Some("true"), |_| {
        fallback_calls += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(fallback_calls, 0, "BROWSER=true must not invoke the system opener");

    open_url_with("http://127.0.0.1/authorize", Some("  true  "), |_| {
        fallback_calls += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(fallback_calls, 0, "whitespace-padded BROWSER=true must remain a no-op");

    let mut seen_url = None;
    open_url_with("http://127.0.0.1/fallback", None, |u| {
        seen_url = Some(u.to_owned());
        Ok(())
    })
    .unwrap();
    assert_eq!(seen_url.as_deref(), Some("http://127.0.0.1/fallback"));

    let mut empty_fallback = false;
    open_url_with("http://127.0.0.1/empty", Some("   "), |_| {
        empty_fallback = true;
        Ok(())
    })
    .unwrap();
    assert!(empty_fallback, "empty BROWSER must fall back to the system opener");

    let err = open_url_with("http://127.0.0.1/bad", Some("\"unclosed"), |_| {
        panic!("invalid BROWSER must fail closed instead of calling system opener")
    })
    .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

    let mut missing_fallback = None;
    open_url_with("http://127.0.0.1/missing", Some("definitely-missing-mare-browser-xyz"), |u| {
        missing_fallback = Some(u.to_owned());
        Ok(())
    })
    .unwrap();
    assert_eq!(
        missing_fallback.as_deref(),
        Some("http://127.0.0.1/missing"),
        "missing BROWSER executable must fall back to the system opener"
    );
}

#[test]
fn validate_open_url_allows_http_and_rejects_other_schemes_and_flags() {
    use super::validate_open_url;
    assert!(validate_open_url("http://127.0.0.1:8080/callback").is_ok());
    assert!(validate_open_url("https://example.com/auth?state=1").is_ok());
    for bad in ["", "   ", "-flag", "--open", "file:///etc/passwd", "javascript:alert(1)", "ftp://example.com/x"] {
        let err = validate_open_url(bad).expect_err(&format!("expected rejection for {bad:?}"));
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "bad={bad:?}");
    }
}

#[cfg(unix)]
#[test]
fn open_url_executes_custom_browser_command_instead_of_system_opener() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("opened-url.txt");
    let script = tmp.path().join("fake-browser.sh");
    std::fs::write(&script, format!("#!/bin/sh\nprintf '%s' \"$*\" > '{}'\n", marker.display())).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let url = "http://127.0.0.1:43210/authorize?client_id=test-client";
    // Colon-separated fallback list + `%s` placeholder substitution (xdg convention).
    let browser = format!("missing-first-browser:{} --open=%s %%", script.display());
    open_url_with(url, Some(&browser), |_| {
        panic!("custom BROWSER must bypass the system opener");
    })
    .unwrap();

    let expected = format!("--open={url} %");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(contents) = std::fs::read_to_string(&marker)
            && contents == expected
        {
            return;
        }
        // sleep-ok: bounded poll waiting for detached fake BROWSER script to write its marker file
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("custom BROWSER script did not record {expected:?}; marker={:?}", std::fs::read_to_string(&marker));
}

#[tokio::test]
async fn protected_host_spill_is_refused_before_running() {
    const CHILD: &str = "MARE_TEST_PROC_HOST_SPILL";
    let Ok(workspace) = std::env::var(CHILD) else {
        let ws = tempfile::tempdir().unwrap();
        let home = ws.path().join("mare-home");
        std::fs::create_dir_all(&home).unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "proc::which_tests::protected_host_spill_is_refused_before_running", "--nocapture"])
            .env(CHILD, ws.path())
            .env("MARE_HOME", &home)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "child failed: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("HOST_SPILL_VERIFIED"));
        return;
    };

    let host = mare_shared::paths::host_token_file().parent().unwrap().to_path_buf();
    let spill = host.join("out.log");
    let marker = Path::new(&workspace).join("command-ran");
    assert!(!host.exists());
    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    lua.globals().set("mare", mare.clone()).unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    super::install(&lua, &mare, workspace.clone()).unwrap();
    let spec: mlua::Value = lua
        .load(
            r#"return {level = "workspace-write", network = true,
                accept_partial = {"fs_protect", "fs_host_protect"}}"#,
        )
        .eval()
        .unwrap();
    let policy = crate::ossandbox::Policy::from_lua(&lua, &spec, Path::new(&workspace)).unwrap().unwrap();
    let error = super::checked_spill_path(&lua, &spill.to_string_lossy(), None, Some(&policy)).unwrap_err();
    assert!(error.to_string().contains("sandbox: spill path intersects a protected or deny_read path"), "{error}");
    lua.load(
        r#"
            local cwd, spill, windows = ...
            -- This probe checks the in-process spill gate even on a backend that cannot
            -- protect workspace metadata itself; the command must never be started.
            local policy = {level = "workspace-write", network = true,
                accept_partial = {"fs_protect", "fs_host_protect"}}
            local no_backend = mare.proc.sandbox.capabilities(cwd).mechanism == "none"
            local function run(sandbox)
                return mare.proc.run({
                    cmd = windows and "cmd" or "sh",
                    args = { windows and "/c" or "-c",
                        windows and "type nul > command-ran" or "touch command-ran" },
                    cwd = cwd, spill = spill, sandbox = sandbox,
                })
            end
            local function refused(sandbox, allow_preflight)
                local ok, err = pcall(run, sandbox)
                local text = tostring(err)
                assert(not ok and (text:find("sandbox: spill path intersects a protected or deny_read path", 1, true)
                    or (allow_preflight and (text:find("SANDBOX_UNAVAILABLE", 1, true)
                        or text:find("SANDBOX_INSUFFICIENT", 1, true)))), text)
            end
            refused("workspace-write", true)
            refused(policy, no_backend)
            mare.exec.run({cwd = cwd, sandbox = policy}, function()
                refused("workspace-write", true)
                refused(policy, no_backend)
            end)
        "#,
    )
    .call_async::<()>((workspace, spill.to_string_lossy().to_string(), cfg!(windows)))
    .await
    .unwrap();
    assert!(!marker.exists(), "command ran");
    assert!(!spill.exists(), "spill file was created under the protected host directory");
    if host.exists() {
        assert_eq!(std::fs::read_dir(&host).unwrap().count(), 0, "protected host directory contains a file");
    }
    println!("HOST_SPILL_VERIFIED");
}

fn exe(dir: &Path, name: &str) -> std::path::PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    p
}

#[test]
fn finds_an_executable_on_path() {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    let file = "mare-which-probe.exe";
    #[cfg(not(windows))]
    let file = "mare-which-probe";
    let p = exe(dir.path(), file);
    let found = which_path("mare-which-probe", Some(OsString::from(dir.path())), dir.path()).unwrap();
    assert_eq!(dunce::canonicalize(std::path::PathBuf::from(found)).unwrap(), dunce::canonicalize(&p).unwrap());
}

#[test]
fn missing_name_is_nil() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(which_path("mare-which-missing", Some(OsString::from(dir.path())), dir.path()), None);
    assert_eq!(which_path("", Some(OsString::from(dir.path())), dir.path()), None);
}

#[cfg(unix)]
#[test]
fn non_executable_file_is_nil() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("plain-file");
    std::fs::write(&p, "data").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(which_path("plain-file", Some(OsString::from(dir.path())), dir.path()), None);
    // as a path too
    assert_eq!(which_path("./plain-file", None, dir.path()), None);
}

#[cfg(unix)]
#[test]
fn which_refuses_lossy_non_utf8_first_match_even_if_later_path_is_utf8() {
    use std::os::unix::ffi::OsStringExt;
    let dir = tempfile::tempdir().unwrap();
    let non_utf8 = dir.path().join(OsString::from_vec(b"bin-\xff".to_vec()));
    let valid = dir.path().join("valid");
    std::fs::create_dir_all(&valid).unwrap();
    let valid_file = exe(&valid, "probe");
    let paths = std::env::join_paths([&non_utf8, &valid]).unwrap();

    match std::fs::create_dir_all(&non_utf8) {
        Ok(()) => {
            exe(&non_utf8, "probe");
            assert_eq!(which_path("probe", Some(paths), dir.path()), None);
        }
        // macOS APFS rejects non-UTF-8 filenames with EILSEQ; exercise the exact same
        // `which_unix_with` non-UTF-8 hit refusal via a custom `which::sys::Sys` shim.
        Err(e) if e.raw_os_error() == Some(libc::EILSEQ) => {
            struct NonUtf8FirstSys {
                fake_hit: std::path::PathBuf,
                backing_exe: std::path::PathBuf,
            }
            impl which::sys::Sys for NonUtf8FirstSys {
                type ReadDirEntry = std::fs::DirEntry;
                type Metadata = std::fs::Metadata;
                fn is_windows(&self) -> bool {
                    false
                }
                fn current_dir(&self) -> std::io::Result<std::path::PathBuf> {
                    which::sys::Sys::current_dir(&super::UnixWhichSys)
                }
                fn home_dir(&self) -> Option<std::path::PathBuf> {
                    which::sys::Sys::home_dir(&super::UnixWhichSys)
                }
                fn env_split_paths(&self, paths: &OsStr) -> Vec<std::path::PathBuf> {
                    which::sys::Sys::env_split_paths(&super::UnixWhichSys, paths)
                }
                fn env_path(&self) -> Option<OsString> {
                    None
                }
                fn env_path_ext(&self) -> Option<OsString> {
                    None
                }
                fn metadata(&self, path: &Path) -> std::io::Result<Self::Metadata> {
                    let target = if path == self.fake_hit { &self.backing_exe } else { path };
                    which::sys::Sys::metadata(&super::UnixWhichSys, target)
                }
                fn symlink_metadata(&self, path: &Path) -> std::io::Result<Self::Metadata> {
                    let target = if path == self.fake_hit { &self.backing_exe } else { path };
                    which::sys::Sys::symlink_metadata(&super::UnixWhichSys, target)
                }
                fn read_dir(
                    &self,
                    path: &Path,
                ) -> std::io::Result<Box<dyn Iterator<Item = std::io::Result<Self::ReadDirEntry>>>> {
                    which::sys::Sys::read_dir(&super::UnixWhichSys, path)
                }
                fn is_valid_executable(&self, path: &Path) -> std::io::Result<bool> {
                    if path == self.fake_hit {
                        Ok(true)
                    } else {
                        which::sys::Sys::is_valid_executable(&super::UnixWhichSys, path)
                    }
                }
            }
            let sys = NonUtf8FirstSys { fake_hit: non_utf8.join("probe"), backing_exe: valid_file.clone() };
            assert_eq!(super::which_unix_with("probe", Some(paths), dir.path(), &sys), None);
        }
        Err(e) => panic!("failed to create non-UTF-8 PATH dir: {e}"),
    }
    assert_eq!(
        which_path("probe", Some(valid.into_os_string()), dir.path()),
        valid_file.into_os_string().into_string().ok()
    );
}

#[test]
fn windows_which_filters_explicit_extension_case_insensitively() {
    let dir = tempfile::tempdir().unwrap();
    let file = exe(dir.path(), "build.Py");
    let name = format!(".{}build.Py", std::path::MAIN_SEPARATOR);
    assert_eq!(windows_which_path(&name, None, dir.path(), Some(OsStr::new(".EXE;.CMD"))), None);
    assert_eq!(windows_which_path(&name, None, dir.path(), Some(OsStr::new(".EXE;.pY"))), Some(file.clone()));
    assert_eq!(windows_which_path(file.to_str().unwrap(), None, dir.path(), Some(OsStr::new(".EXE;.CMD"))), None);
    assert_eq!(windows_which_path(file.to_str().unwrap(), None, dir.path(), Some(OsStr::new(".EXE;.PY"))), Some(file));
}

#[test]
fn windows_which_defaults_when_pathext_is_absent_or_empty() {
    let dir = tempfile::tempdir().unwrap();
    for ext in ["COM", "EXE", "BAT", "CMD"] {
        let name = format!("tool-{ext}");
        let file = exe(dir.path(), &format!("{name}.{ext}"));
        for pathext in [None, Some(OsStr::new(""))] {
            assert_eq!(windows_which_path(&name, Some(dir.path().into()), dir.path(), pathext), Some(file.clone()));
        }
    }
}

#[test]
fn windows_which_skips_a_non_executable_candidate_before_a_later_match() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first");
    let second = dir.path().join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    exe(&first, "tool");
    let ordinary = exe(&first, "tool.py");
    let executable = exe(&second, "tool.CMD");
    assert_eq!(
        first_windows_which_match([ordinary, executable.clone()].into_iter(), &[".EXE".into(), ".CMD".into()]),
        Some(executable.clone())
    );
    let paths = std::env::join_paths([&first, &second]).unwrap();
    assert_eq!(windows_which_path("tool", Some(paths), dir.path(), Some(OsStr::new(".EXE;.CMD"))), Some(executable));
}

#[test]
fn windows_which_rejects_extensionless_explicit_paths() {
    let dir = tempfile::tempdir().unwrap();
    exe(dir.path(), "bare");
    let name = format!(".{}bare", std::path::MAIN_SEPARATOR);
    assert_eq!(windows_which_path(&name, None, dir.path(), Some(OsStr::new(".EXE;.CMD"))), None);
}

#[test]
fn a_path_is_checked_directly_relative_to_cwd() {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    let file = "tool.exe";
    #[cfg(not(windows))]
    let file = "tool";
    let p = exe(dir.path(), file);
    let rel = format!(".{}{}", std::path::MAIN_SEPARATOR, file);
    // no PATH at all: a path never goes through PATH
    let found = which_path(&rel, None, dir.path()).unwrap();
    assert!(Path::new(&found).is_absolute(), "{found}");
    assert_eq!(dunce::canonicalize(Path::new(&found)).unwrap(), dunce::canonicalize(&p).unwrap());
    let abs = which_path(p.to_str().unwrap(), None, Path::new("/")).unwrap();
    assert_eq!(dunce::canonicalize(Path::new(&abs)).unwrap(), dunce::canonicalize(&p).unwrap());
}

// A relative working directory (e.g. a sub-agent's) is joined once.
#[test]
fn a_relative_working_directory_is_joined_once() {
    let here = std::env::current_dir().unwrap();
    let dir = tempfile::Builder::new().prefix("which-rel-").tempdir_in(&here).unwrap();
    #[cfg(windows)]
    let file = "gradlew.exe";
    #[cfg(not(windows))]
    let file = "gradlew";
    let p = exe(dir.path(), file);
    let rel_cwd = Path::new(dir.path().file_name().unwrap());
    let found = which_path(&format!(".{}{}", std::path::MAIN_SEPARATOR, file), None, rel_cwd).unwrap();
    let found = Path::new(&found);
    assert!(found.is_absolute(), "{found:?}");
    assert!(found.exists(), "{found:?}");
    assert_eq!(dunce::canonicalize(found).unwrap(), dunce::canonicalize(&p).unwrap());
    let name = rel_cwd.to_str().unwrap();
    assert_eq!(found.to_str().unwrap().matches(name).count(), 1, "{found:?}");
}

// PATHEXT only applies on Windows (the which crate matches a bare name against PATH entries
// with each PATHEXT extension there); on other systems an extension is part of the name.
#[cfg(windows)]
#[test]
fn pathext_matches_a_bare_name_on_windows() {
    let dir = tempfile::tempdir().unwrap();
    // The ordinary Windows PATHEXT includes .CMD; this test does not modify the environment.
    let p = exe(dir.path(), "batchtool.cmd");
    let found = which_path("batchtool", Some(OsString::from(dir.path())), dir.path()).unwrap();
    assert_eq!(dunce::canonicalize(Path::new(&found)).unwrap(), dunce::canonicalize(&p).unwrap());
}

#[cfg(windows)]
#[test]
fn windows_which_respects_pathext_in_fresh_processes() {
    const CHILD: &str = "MARE_TEST_WHICH_PATHEXT_ROOT";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = Path::new(&root);
        let first = root.join("first");
        let second = root.join("second");
        let python = first.join("tool.py");
        let command = second.join("tool.cmd");
        let allows_python = std::env::var_os("MARE_TEST_WHICH_ALLOW_PY").is_some();
        assert_eq!(which_path(python.to_str().unwrap(), None, root).is_some(), allows_python);
        let paths = std::env::join_paths([&first, &second]).unwrap();
        let found = which_path("tool", Some(paths), root).expect("eligible executable should be found");
        let expected = if allows_python { python } else { command };
        assert_eq!(dunce::canonicalize(found).unwrap(), dunce::canonicalize(expected).unwrap());
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("first");
    let second = root.path().join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    exe(&first, "tool.py");
    exe(&second, "tool.cmd");
    for (label, pathext, allow_python) in [
        ("unset", None, false),
        ("empty", Some(""), false),
        ("standard", Some(".EXE;.CMD"), false),
        ("python", Some(".pY;.cMd"), true),
    ] {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", "proc::which_tests::windows_which_respects_pathext_in_fresh_processes", "--nocapture"]);
        child.env(CHILD, root.path());
        if let Some(pathext) = pathext {
            child.env("PATHEXT", pathext);
        } else {
            child.env_remove("PATHEXT");
        }
        if allow_python {
            child.env("MARE_TEST_WHICH_ALLOW_PY", "1");
        } else {
            child.env_remove("MARE_TEST_WHICH_ALLOW_PY");
        }
        let output = child.output().unwrap();
        assert!(output.status.success(), "{label}: {}", String::from_utf8_lossy(&output.stderr));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn process_wait_seals_identity_and_kill_ignores_mismatched_pid() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::process::CommandExt;

    let lua = crate::proc::Lua::new();
    let mare = lua.create_table().unwrap();
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    crate::trees::Owner::of(&lua);
    crate::proc::install(&lua, &mare, cwd).unwrap();
    lua.globals().set("mare", mare).unwrap();

    let exited: bool = lua
        .load(
            r#"
            p = mare.proc.spawn { cmd = 'sh', args = { '-c', 'exit 0' } }
            local st = p:wait()
            return st.success == true
        "#,
        )
        .eval_async()
        .await
        .unwrap();
    assert!(exited);

    let p_ud = lua.globals().get::<mlua::AnyUserData>("p").unwrap();
    // Check sealed state right after wait() succeeds before calling kill() or is_alive(),
    // proving wait() itself sealed the identity.
    assert!(
        p_ud.borrow::<crate::proc::Process>()
            .unwrap()
            ._tree
            .identity()
            .is_some_and(crate::trees::TreeIdentity::is_confirmed_dead_for_test),
        "p:wait() itself must seal TreeIdentity before p:kill() is called"
    );
    assert!(
        !p_ud.borrow::<crate::proc::Process>().unwrap()._tree.is_alive(),
        "empty reaped process tree must be dead immediately after wait()"
    );
    // Verify p:kill('KILL') is safe on the reaped Process before swapping in a recycled PID.
    lua.load("p:kill('KILL')").exec().unwrap();

    let mut cmd = std::process::Command::new("sh");
    cmd.args(["-c", "echo READY; while IFS= read -r line; do echo \"ACK:$line\"; done"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .process_group(0);
    let mut unrelated = cmd.spawn().unwrap();
    let pid = unrelated.id();
    let mut stdin = unrelated.stdin.take().unwrap();
    let mut stdout = BufReader::new(unrelated.stdout.take().unwrap());
    let mut ready = String::new();
    stdout.read_line(&mut ready).unwrap();
    assert_eq!(ready.trim_end(), "READY");

    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut guard = KillOnDrop(unrelated);

    let actual_start = crate::peers::start_time(pid).expect("responsive child start_time");
    let stale = crate::trees::TreeIdentity::with_start_time_for_test(pid, Some(actual_start.wrapping_add(1)));
    {
        let mut proc_ref = p_ud.borrow_mut::<crate::proc::Process>().unwrap();
        proc_ref.pid = Some(pid);
        proc_ref._tree = crate::trees::Tree::from_identity(Some(stale), None);
    }
    lua.load("p:kill('KILL')").exec().unwrap();
    assert!(guard.0.try_wait().unwrap().is_none(), "Process::kill terminated unrelated process");
    writeln!(stdin, "PING").unwrap();
    stdin.flush().unwrap();
    let mut ack = String::new();
    stdout.read_line(&mut ack).unwrap();
    assert_eq!(ack.trim_end(), "ACK:PING", "Process::kill must not signal recycled PID");
}
