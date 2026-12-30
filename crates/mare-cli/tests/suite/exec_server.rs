//! Remote environments, both ends real: the exec client drives this build's `mare exec-server`
//! through a local launcher command.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use mare_exec::client::{
    Connection, EnvCode, ExecError, Handle, Launch, ProcessEvent, ProcessSpec, RemoteProcess, SandboxMode, StatusKind,
    connect,
};
use mare_exec::protocol::{PathClass, ReadWindowParams, Signal, Stream};
use serde_json::{Value, json};

use crate::common::*;

const WAIT: Duration = Duration::from_secs(WAIT_SECS);

fn executor() -> Vec<String> {
    [mare_bin(), "exec-server", "--stdio"].map(String::from).to_vec()
}

/// A launcher that runs `script` with the executor's command line as its arguments.
fn scripted(script: &str) -> Vec<String> {
    ["sh", "-c", script, "launcher"].into_iter().map(String::from).chain(executor()).collect()
}

/// The launcher's environment holds only what is listed here, as if the machine were another.
fn launch(argv: Vec<String>, home: &Path) -> Launch {
    let var = |name: &str| (OsString::from(name), std::env::var_os(name).unwrap_or_default());
    Launch {
        argv,
        cwd: "/".into(),
        sandbox: SandboxMode::Inherit,
        env: BTreeMap::new(),
        base_env: vec![var("PATH"), var("HOME"), ("MARE_HOME".into(), home.into()), var("MARE_TMPDIR")],
        connect_timeout: Launch::DEFAULT_CONNECT_TIMEOUT,
    }
}

fn environment(id: &str) -> (tempfile::TempDir, Handle) {
    let home = tempfile::tempdir().unwrap();
    let handle = connect(id, launch(executor(), home.path()));
    (home, handle)
}

fn sh(script: &str) -> ProcessSpec {
    ProcessSpec { argv: ["sh", "-c", script].map(String::from).to_vec(), cwd: "/".into(), env: BTreeMap::new() }
}

async fn start(connection: &Connection, spec: ProcessSpec) -> (RemoteProcess, Receiver<ProcessEvent>) {
    let (tx, events) = channel();
    let process = connection.start(spec, move |event| drop(tx.send(event))).await.unwrap();
    (process, events)
}

#[derive(Debug, Default, PartialEq)]
struct Ran {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    code: Option<i32>,
    signal: Option<i32>,
}

/// Everything up to `Closed`.
fn finish(events: &Receiver<ProcessEvent>) -> Ran {
    let mut ran = Ran::default();
    loop {
        match events.recv_timeout(WAIT).expect("the process never closed") {
            ProcessEvent::Output { stream: Stream::Stdout, data } => ran.stdout.extend(data),
            ProcessEvent::Output { stream: Stream::Stderr, data } => ran.stderr.extend(data),
            ProcessEvent::Exited { code, signal } => (ran.code, ran.signal) = (code, signal),
            ProcessEvent::Closed => return ran,
            ProcessEvent::Lost(why) => panic!("{why}"),
        }
    }
}

/// The pid a script printed as its first line.
fn printed_pid(events: &Receiver<ProcessEvent>) -> u32 {
    let mut line = Vec::new();
    while !line.contains(&b'\n') {
        match events.recv_timeout(WAIT).expect("no pid was printed") {
            ProcessEvent::Output { data, .. } => line.extend(data),
            other => panic!("expected a pid: {other:?}"),
        }
    }
    String::from_utf8(line).unwrap().trim().parse().unwrap()
}

async fn dies(pid: u32) {
    wait_until(WAIT_SECS, &format!("process {pid} to end"), || async { !pid_alive(pid) }).await;
}

async fn open_error(argv: Vec<String>) -> ExecError {
    let home = tempfile::tempdir().unwrap();
    let handle = connect("dev-box", launch(argv, home.path()));
    let error = handle.open().await.err().expect("the environment opened");
    assert_eq!(handle.status().kind, StatusKind::Lost);
    assert_eq!(handle.status().error, Some(error.clone()));
    assert_eq!(handle.epoch(), 0);
    error
}

// codex codex-rs/exec-server/tests/initialize.rs
#[tokio::test]
async fn the_handshake_describes_the_machine_and_leaves_nothing_on_it() {
    let home = tempfile::tempdir().unwrap();
    let pid_dir = tempfile::tempdir().unwrap();
    let pid_file = pid_dir.path().join("pid");
    let handle = connect(
        "dev-box",
        launch(scripted(&format!("echo $$ > \"{}\"; exec \"$@\"", pid_file.display())), home.path()),
    );
    // Neither read nor completed: an executor has no configuration.
    std::fs::create_dir(home.path().join("config")).unwrap();
    std::fs::write(home.path().join("config/init.lua"), "error('loaded')").unwrap();
    assert_eq!((handle.status().kind, handle.epoch()), (StatusKind::Idle, 0));

    let connection = handle.open().await.unwrap();
    let executor_pid: u32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
    let info = connection.info();
    assert_eq!((info.os.as_str(), info.arch.as_str()), (std::env::consts::OS, std::env::consts::ARCH));
    assert_eq!(info.path_class, PathClass::Posix);
    assert_eq!(info.home, std::env::var("HOME").unwrap());
    assert!(info.methods.iter().any(|m| m == "process/start"), "{:?}", info.methods);
    let shell = info.shell.as_ref().expect("a shell");
    assert_eq!(finish(&start(&connection, sh("echo up")).await.1).stdout, b"up\n");
    assert!(Path::new(&shell.path).is_file());
    assert_eq!(handle.status().kind, StatusKind::Ready);
    assert!(handle.epoch() > 0);

    // The same fields as the local capabilities.
    let env = TestEnv::new().await;
    local(async {
        let h = env.host().no_session().build().await;
        let keys: Vec<String> = eval(
            &h,
            "local keys = {}; for k in pairs(mare.proc.sandbox.capabilities()) do keys[#keys + 1] = k end; return keys",
        )
        .await;
        for key in &keys {
            assert!(!info.sandbox[key].is_null(), "{key} is missing: {}", info.sandbox);
        }
        assert_eq!(info.sandbox.as_object().unwrap().len(), keys.len());
        h.shutdown().await;
    })
    .await;

    handle.close();
    dies(executor_pid).await;

    let sorted_names = |dir: &Path| {
        let mut names: Vec<String> =
            std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    };
    let left = sorted_names(home.path());
    if cfg!(target_os = "macos") {
        // macOS records live process groups in `<state>/pgroups/<pid>` (no parent-death signal),
        // and clears its own file on normal exit.
        assert!(left == ["config"] || left == ["config", "state"], "{left:?}");
        let state = home.path().join("state");
        if state.exists() {
            assert_eq!(sorted_names(&state), ["pgroups"]);
            let leftover = sorted_names(&state.join("pgroups"));
            assert!(leftover.is_empty(), "executor left pgroup files behind: {leftover:?}");
        }
    } else {
        assert_eq!(left, ["config"]);
    }
}

#[tokio::test]
async fn an_executor_of_another_protocol_major_is_refused() {
    let answer = json!({ "jsonrpc": "2.0", "id": 0, "result": { "executor_version": "9.9.9", "protocol": 2 } });
    let error = open_error(scripted(&format!("read line; echo '{answer}'; exec sleep 60"))).await;
    assert_eq!(error.code(), Some("ENV_EXECUTOR_VERSION"));
    assert!(error.to_string().contains("9.9.9"), "{error}");
}

// kimi-code packages/agent-core-v2/src/remote/README.md:186-188, test/remote/protocol.test.ts:106
#[tokio::test]
async fn a_launcher_that_prints_anything_else_first_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let pid = dir.path().join("pid");
    // A prompt has no newline, and nobody will answer it: it must not run into the deadline.
    for (noise, shown) in [("Welcome to dev-box\\n", "Welcome to dev-box"), ("Password: ", "Password:")] {
        let script = format!("echo $$ > {}; printf '{noise}'; exec \"$@\"", pid.display());
        let error = open_error(scripted(&script)).await;
        assert_eq!(error.code(), Some("ENV_OFFLINE"));
        assert!(error.to_string().contains(shown), "{error}");
        dies(std::fs::read_to_string(&pid).unwrap().trim().parse().unwrap()).await;
    }
}

#[tokio::test]
async fn a_failed_launcher_says_whether_mare_is_missing_there() {
    for missing in ["exec no-such-mare exec-server --stdio", "exec / exec-server"] {
        let error = open_error(scripted(missing)).await;
        assert_eq!(error.code(), Some("ENV_EXECUTOR_MISSING"), "{error}");
    }
    let error = open_error(scripted("echo 'Permission denied (publickey).' >&2; exit 255")).await;
    assert_eq!(error.code(), Some("ENV_OFFLINE"));
    assert!(error.to_string().contains("Permission denied (publickey)."), "{error}");

    let home = tempfile::tempdir().unwrap();
    let mut silent = launch(scripted("exec sleep 60"), home.path());
    silent.connect_timeout = Duration::from_millis(200);
    let error = connect("dev-box", silent).open().await.err().unwrap();
    assert_eq!(error.code(), Some("ENV_OFFLINE"));
}

// codex codex-rs/exec-server/tests/process.rs:30
// kimi-code packages/agent-core-v2/test/remote/process.test.ts:111
#[tokio::test]
async fn a_command_reports_its_streams_and_exit_code_apart() {
    let (_home, handle) = environment("dev-box");
    let connection = handle.open().await.unwrap();
    let (_process, events) = start(&connection, sh("echo out; echo err >&2; exit 3")).await;
    let ran = finish(&events);
    assert_eq!(ran, Ran { stdout: b"out\n".into(), stderr: b"err\n".into(), code: Some(3), signal: None });

    let missing = ProcessSpec { argv: vec!["no-such-program".into()], ..sh("") };
    let error = connection.start(missing, |_| {}).await.err().unwrap();
    assert!(error.to_string().contains("no-such-program"), "{error}");
    let nowhere = ProcessSpec { cwd: "/no/such/dir".into(), ..sh("") };
    let error = connection.start(nowhere, |_| {}).await.err().unwrap();
    assert!(error.to_string().contains("/no/such/dir"), "{error}");
    assert_eq!(connection.which("sh").await.unwrap().as_deref().map(Path::new).map(Path::is_absolute), Some(true));
    assert_eq!(connection.which("no-such-program").await.unwrap(), None);
}

// codex codex-rs/exec-server/tests/process.rs:445
#[tokio::test]
async fn a_command_reads_the_end_of_its_stdin_at_once() {
    let (_home, handle) = environment("dev-box");
    let connection = handle.open().await.unwrap();
    let (_process, events) = start(&connection, sh("cat; echo done")).await;
    assert_eq!(finish(&events).stdout, b"done\n");
}

// kimi-code packages/agent-core-v2/test/remote/process.test.ts:139
#[tokio::test]
async fn only_explicit_variables_reach_a_remote_command() {
    let mut env = TestEnv::new().await;
    env.set_var("CONTROLLER_WITNESS", "local");
    let home = tempfile::tempdir().unwrap();
    let mut launch = launch(executor(), home.path());
    // The executor's own secrets stay with it, as local ones do.
    launch.env.insert("REMOTE_API_KEY".into(), "secret".into());
    launch.env.insert("REMOTE_PLAIN".into(), "plain".into());
    let handle = connect("dev-box", launch);
    let connection = handle.open().await.unwrap();
    let script = "echo [$CONTROLLER_WITNESS] [$REMOTE_API_KEY] [$REMOTE_PLAIN]";
    let (_process, events) = start(&connection, sh(script)).await;
    assert_eq!(String::from_utf8(finish(&events).stdout).unwrap(), "[] [] [plain]\n");

    let explicit = [("CONTROLLER_WITNESS", "explicit"), ("REMOTE_API_KEY", "passed on")];
    let explicit = explicit.map(|(name, value)| (name.into(), value.into())).into();
    let (_process, events) = start(&connection, ProcessSpec { env: explicit, ..sh(script) }).await;
    assert_eq!(String::from_utf8(finish(&events).stdout).unwrap(), "[explicit] [passed on] [plain]\n");
}

// kimi-code packages/agent-core-v2/test/remote/process.test.ts:167, and "cleans group residue
// when the leader has already exited" there
#[tokio::test]
async fn a_signal_reaches_the_whole_group() {
    let (_home, handle) = environment("dev-box");
    let connection = handle.open().await.unwrap();
    let (process, events) = start(&connection, sh("sleep 300 & echo $!; wait")).await;
    let child = printed_pid(&events);
    assert!(pid_alive(child));
    process.signal(Signal::Terminate).await.unwrap();
    assert_eq!(finish(&events).signal, Some(libc::SIGTERM));
    dies(child).await;

    let (process, events) = start(&connection, sh("sleep 300 </dev/null >/dev/null 2>&1 & echo $!")).await;
    let ran = finish(&events);
    assert_eq!(ran.code, Some(0));
    let left: u32 = String::from_utf8(ran.stdout).unwrap().trim().parse().unwrap();
    assert!(pid_alive(left), "a background process outlives its command");
    process.signal(Signal::Kill).await.unwrap();
    dies(left).await;
}

// kimi-code packages/agent-core-v2/test/remote/process.test.ts:240
// codex codex-rs/exec-server/README.md:215
#[tokio::test]
async fn closing_the_last_handle_ends_every_process() {
    let home = tempfile::tempdir().unwrap();
    let handle = connect("dev-box", launch(scripted("echo $$ > \"$MARE_HOME/pid\"; exec \"$@\""), home.path()));
    let connection = handle.open().await.unwrap();
    let executor: u32 = std::fs::read_to_string(home.path().join("pid")).unwrap().trim().parse().unwrap();
    let (_running, events) = start(&connection, sh("sleep 300 & echo $!; wait")).await;
    let child = printed_pid(&events);
    let (_stubborn, stubborn_events) = start(&connection, sh("trap '' TERM; echo $$; while :; do sleep 1; done")).await;
    let stubborn = printed_pid(&stubborn_events);
    let (_done, done_events) = start(&connection, sh("sleep 300 </dev/null >/dev/null 2>&1 & echo $!")).await;
    let left: u32 = String::from_utf8(finish(&done_events).stdout).unwrap().trim().parse().unwrap();

    handle.close();
    for pid in [child, stubborn, left, executor] {
        dies(pid).await;
    }
    let error = connection.stat("/").await.unwrap_err();
    assert_eq!(error.code(), Some("ENV_CLOSED"));
    assert_eq!(handle.open().await.err().unwrap().code(), Some("ENV_CLOSED"));
    assert_eq!(handle.status().kind, StatusKind::Closed);
    match events.recv_timeout(WAIT).unwrap() {
        ProcessEvent::Lost(why) => assert_eq!(why.code(), Some("ENV_CLOSED")),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_process_nobody_holds_is_killed_unless_it_already_exited() {
    let (_home, handle) = environment("dev-box");
    let connection = handle.open().await.unwrap();
    let (process, events) = start(&connection, sh("sleep 300 & echo $!; wait")).await;
    let child = printed_pid(&events);
    drop(process);
    dies(child).await;

    let (process, events) = start(&connection, sh("sleep 300 </dev/null >/dev/null 2>&1 & echo $!")).await;
    let left: u32 = String::from_utf8(finish(&events).stdout).unwrap().trim().parse().unwrap();
    drop(process);
    // Answered after the kill a drop would have sent.
    assert_eq!(finish(&start(&connection, sh("echo next")).await.1).stdout, b"next\n");
    assert!(pid_alive(left), "what an exited command left running is not the handle's");
    handle.close();
    dies(left).await;
}

// kimi-code packages/agent-core-v2/test/remote/process.test.ts:161
#[tokio::test]
async fn a_character_split_between_two_packets_arrives_whole() {
    let (_home, handle) = environment("dev-box");
    let connection = handle.open().await.unwrap();
    // "é世" with a pause inside each character.
    let script = "printf '\\303'; sleep 0.2; printf '\\251\\344\\270'; sleep 0.2; printf '\\226'";
    let (_process, events) = start(&connection, sh(script)).await;
    assert_eq!(String::from_utf8(finish(&events).stdout).unwrap(), "é世");
}

#[tokio::test]
async fn files_answer_like_the_local_ones() {
    let env = TestEnv::new().await;
    let dir = env.cwd.join("dir");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("text"), "one\ntwo\nthree\n").unwrap();
    std::fs::write(dir.join("binary"), b"a\0b\xff\xfe").unwrap();
    std::fs::write(dir.join("latin1"), b"caf\xe9\n").unwrap();
    std::os::unix::fs::symlink("text", dir.join("link")).unwrap();
    let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
    let (_home, handle) = environment("dev-box");
    let connection = handle.open().await.unwrap();

    local(async {
        let h = env.host().no_session().build().await;
        // A result as JSON, or the kind and message of its failure.
        let local = async |call: &str| -> Value {
            let code = format!(
                "local r, err, kind = {call}
                if r == nil then return mare.json.encode({{ kind = kind, message = err }}) end
                return mare.json.encode({{ ok = r }})"
            );
            let mut value: Value = serde_json::from_str(&eval::<String>(&h, &code).await).unwrap();
            // An empty Lua table does not say that it is a list.
            if value["ok"]["truncated_lines"] == json!({}) {
                value["ok"]["truncated_lines"] = json!([]);
            }
            value
        };
        fn remote<T: serde::Serialize>(result: Result<T, ExecError>) -> Value {
            match result {
                Ok(ok) => json!({ "ok": ok }),
                Err(e) => json!({ "kind": e.kind(), "message": e.to_string() }),
            }
        }
        let window = |name: &str| ReadWindowParams {
            path: path(name),
            offset: 2,
            limit: 1,
            max_line_bytes: 100,
            max_output_bytes: 1000,
        };
        let window_opts = "{ offset = 2, limit = 1, max_line_bytes = 100, max_output_bytes = 1000 }";
        for name in ["text", "link", "latin1", "binary", "missing", "."] {
            let p = path(name);
            assert_eq!(
                remote(connection.stat(&p).await),
                local(&format!("mare.fs.stat({p:?}, {{ strict = true }})")).await,
                "stat {name}"
            );
            assert_eq!(
                remote(connection.read_window(window(name)).await),
                local(&format!("mare.fs.read_window({p:?}, {window_opts})")).await,
                "read_window {name}"
            );
            assert_eq!(
                remote(connection.list(&p, true).await),
                local(&format!("mare.fs.list({p:?}, {{ strict = true }})")).await,
                "list {name}"
            );
            assert_eq!(
                remote(connection.realpath(&p).await),
                local(&format!("mare.fs.realpath({p:?})")).await,
                "realpath {name}"
            );
        }
        for name in ["text", "latin1", "binary"] {
            let p = path(name);
            assert_eq!(
                remote(connection.sniff(&p).await),
                local(&format!("mare.fs.sniff({p:?})")).await,
                "sniff {name}"
            );
        }
        for name in ["text", "missing", "."] {
            let p = path(name);
            let read = connection.read(&p, Some(5)).await.map(|data| String::from_utf8(data).unwrap());
            assert_eq!(remote(read), local(&format!("mare.fs.read({p:?}, {{ max_bytes = 5 }})")).await, "read {name}");
        }
        assert_eq!(connection.read(&path("missing"), None).await.unwrap_err().kind(), Some("not_found"));
        assert_eq!(connection.read(&path("text"), Some(5)).await.unwrap_err().kind(), Some("too_large"));
        assert_eq!(connection.read_window(window("latin1")).await.unwrap_err().kind(), Some("not_text"));
        assert_eq!(connection.list(&path("missing"), false).await.unwrap(), []);
        h.shutdown().await;
    })
    .await;
}

// kimi-code packages/agent-core-v2/src/remote/protocol/methods.ts:193-194
#[tokio::test]
async fn a_large_file_is_read_whole_or_not_at_all() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("large");
    let path = file.to_string_lossy().into_owned();
    // Over 16 ranges, and no two alike.
    let content: Vec<u8> = (0..4_300_000u32).flat_map(u32::to_le_bytes).collect();
    std::fs::write(&file, &content).unwrap();
    let (_home, handle) = environment("dev-box");
    let connection = handle.open().await.unwrap();
    assert!(connection.read(&path, None).await.unwrap() == content, "the bytes differ");

    // Something keeps writing to it for as long as the read takes.
    let (stop, stopped) = channel::<()>();
    let writer = std::thread::spawn(move || {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().append(true).open(file).unwrap();
        while stopped.try_recv() == Err(std::sync::mpsc::TryRecvError::Empty) {
            file.write_all(b"x").unwrap();
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    let torn = connection.read(&path, None).await;
    drop(stop);
    writer.join().unwrap();
    let error = torn.expect_err("a torn file was returned");
    assert_eq!(error.kind(), Some("io_failed"));
    assert!(error.to_string().contains("changed while reading"), "{error}");
}

/// How many executors a counting launcher started.
fn counting(home: &Path) -> Launch {
    launch(scripted("echo $$ >> \"$MARE_HOME/executors\"; exec \"$@\""), home)
}

fn executors(home: &Path) -> Vec<u32> {
    let started = std::fs::read_to_string(home.join("executors")).unwrap();
    started.lines().map(|pid| pid.parse().unwrap()).collect()
}

#[tokio::test]
async fn handles_of_two_threads_share_one_executor() {
    let home = tempfile::tempdir().unwrap();
    // Each caller has its own thread and runtime, as every Lua VM does; both open at once.
    let barrier = std::sync::Barrier::new(2);
    let open = || {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let handle = connect("dev-box", counting(home.path()));
        barrier.wait();
        let connection = runtime.block_on(handle.open()).unwrap();
        (handle, connection)
    };
    let ((first, _), (second, connection)) = std::thread::scope(|scope| {
        let threads = (scope.spawn(open), scope.spawn(open));
        (threads.0.join().unwrap(), threads.1.join().unwrap())
    });
    assert_eq!(executors(home.path()).len(), 1);
    assert_eq!((first.epoch(), first.generation()), (second.epoch(), second.generation()));

    first.close();
    assert_eq!(first.open().await.err().unwrap().code(), Some("ENV_CLOSED"));
    assert_eq!(second.status().kind, StatusKind::Ready);
    assert_eq!(connection.stat("/").await.unwrap().kind, "dir");

    // Another declaration of the same name is another executor.
    let mut other = counting(home.path());
    other.cwd = "/tmp".into();
    let other = connect("dev-box", other);
    other.open().await.unwrap();
    assert_ne!(other.generation(), second.generation());
    let started = executors(home.path());
    assert_eq!(started.len(), 2);

    second.close();
    dies(started[0]).await;
    assert!(pid_alive(started[1]));
}

#[tokio::test]
async fn a_dropped_connection_fails_what_was_in_flight_and_can_be_opened_again() {
    let home = tempfile::tempdir().unwrap();
    let handle = connect("dev-box", counting(home.path()));
    let connection = handle.open().await.unwrap();
    let (first_epoch, generation) = (handle.epoch(), handle.generation().to_owned());
    let mut status = handle.watch_status();
    let (_process, events) = start(&connection, sh("sleep 300 & echo $!; wait")).await;
    let child = printed_pid(&events);

    // Stopped, the executor takes the request and never answers it.
    let executor = executors(home.path())[0] as i32;
    unsafe { libc::kill(executor, libc::SIGSTOP) };
    let asked = connection.stat("/");
    let killed = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        unsafe { libc::kill(executor, libc::SIGKILL) };
    };
    let (error, ()) = tokio::join!(asked, killed);
    let error = error.unwrap_err();
    assert_eq!(error.code(), Some(EnvCode::Lost.as_str()));
    assert!(error.to_string().contains("unknown"), "{error}");
    match events.recv_timeout(WAIT).unwrap() {
        ProcessEvent::Lost(why) => assert_eq!(why.code(), Some("ENV_LOST")),
        other => panic!("{other:?}"),
    }
    status.wait_for(|status| status.kind == StatusKind::Lost).await.unwrap();
    assert_eq!(connection.stat("/").await.unwrap_err().code(), Some("ENV_LOST"), "a connection never heals");

    let again = handle.open().await.unwrap();
    assert_eq!(again.stat("/").await.unwrap().kind, "dir");
    assert_eq!(handle.generation(), generation);
    assert!(handle.epoch() > first_epoch);
    if pid_alive(child) {
        // Its executor was killed outright, which only Linux passes on to the command.
        unsafe { libc::kill(child as i32, libc::SIGKILL) };
    }
}

#[tokio::test]
async fn mare_target_lua_api_reads_runs_and_enforces_exec_policy_over_real_executor() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("hello.txt"), "line1\nline2\nline3\n").unwrap();
        let sub = env.cwd.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("a.txt"), "a").unwrap();

        let h = env.host().build_exposed().await;
        let argv = executor();
        let cwd = env.cwd.to_string_lossy().into_owned();
        let home_dir = env.home.path().to_string_lossy().into_owned();
        let sentinel = "MARE_TEST_TARGET_CTRL_SECRET_TOKEN";
        // SAFETY: only this test reads this unique env var name, and we remove it below.
        unsafe { std::env::set_var(sentinel, "must-not-leak") };

        let argv_lua = format!("{{ {} }}", argv.iter().map(|a| format!("{a:?}")).collect::<Vec<_>>().join(", "));
        let script = format!(
            r#"
            local loc = mare.target.localhost()
            assert(loc:is_local() and loc:id() == "local" and loc.fs == mare.fs and loc.proc == mare.proc)

            local statuses = {{}}
            local t = mare.target.connect("dev-box", {{
                argv = {argv_lua},
                cwd = {cwd:?},
                env = {{ MARE_HOME = {home_dir:?} }},
                connect_timeout_ms = 15000,
            }})
            local dispose = t:on_status(function(st) statuses[#statuses + 1] = st end)
            assert(t:id() == "dev-box" and not t:is_local() and t:epoch() == 0 and (t:status()) == "idle")
            assert(t.fs.resolve("sub/../hello.txt") == {cwd:?} .. "/hello.txt")

            -- Confined exec context refuses remote ops with SANDBOX_UNAVAILABLE; resolve stays pure.
            local ok_c, err_c = pcall(mare.exec.run, {{ sandbox = {{ level = "read-only" }} }}, function()
                return t.fs.read("hello.txt")
            end)
            assert(not ok_c and tostring(err_c):find("SANDBOX_UNAVAILABLE", 1, true), tostring(err_c))
            assert(mare.exec.run({{ sandbox = {{ level = "read-only" }} }}, function()
                return t.fs.resolve("a/./b/../c")
            end) == {cwd:?} .. "/a/c")

            -- Unconfined exec context runs the read subset and proc.run/which/shell.
            mare.exec.run({{ sandbox = "danger-full-access" }}, function()
                local info, err, code = t:open()
                assert(info, "open failed: " .. tostring(err) .. " " .. tostring(code))
                assert(info.protocol == 1 and t:epoch() >= 1 and (t:status()) == "ready")

                assert(assert(t.fs.read("hello.txt")) == "line1\nline2\nline3\n")
                local win = assert(t.fs.read_window("hello.txt", {{ offset = 2, limit = 1 }}))
                assert(win.total == 3 and #win.lines == 1 and win.lines[1] == "line2")

                local st = assert(t.fs.stat("hello.txt", {{ strict = true }}))
                assert(st.kind == "file" and st.size == 18)
                assert(t.fs.stat("missing.txt") == nil)
                local ms, _, mkind = t.fs.stat("missing.txt", {{ strict = true }})
                assert(ms == nil and mkind == "not_found", tostring(mkind))

                assert(t.fs.exists("hello.txt") == true)
                assert(t.fs.exists("missing.txt") == false)

                local entries = assert(t.fs.list("."))
                assert(#entries == 2 and entries[1].name == "hello.txt" and entries[2].name == "sub")

                local sn = assert(t.fs.sniff("hello.txt"))
                assert(sn.binary == false and sn.size == 18)

                local rp = assert(t.fs.realpath("sub/../hello.txt"))
                assert(rp:sub(-9) == "hello.txt")

                local idv, _, idc = t.fs.identity("hello.txt")
                assert(idv == nil and idc == "ENV_UNSUPPORTED", tostring(idc))

                assert(assert(t.proc.which("sh")):sub(1, 1) == "/")
                local sh_cfg = assert(t.proc.shell({{ login = false }}))
                assert(sh_cfg.transport == "argv" and sh_cfg.args[1] == "-c")

                local ok_in, err_in = pcall(t.proc.run, {{ cmd = "cat", input = "abc" }})
                assert(not ok_in and tostring(err_in):find("ENV_UNSUPPORTED", 1, true), tostring(err_in))

                local r = assert(t.proc.run({{
                    cmd = "sh",
                    args = {{ "-c", "printf 'out:%s:%s' \"$EXPLICIT_VAR\" \"${{{sentinel}:-ABSENT}}\"; printf 'err!' >&2" }},
                    env = {{ EXPLICIT_VAR = "ok" }},
                }}))
                assert(r.success and r.code == 0 and r.stdout == "out:ok:ABSENT" and r.stderr == "err!",
                    r.stdout .. "|" .. r.stderr)
            end)

            -- Wait up to 2s for async status notification before disposing.
            local saw_ready = false
            for _ = 1, 100 do
                for _, s in ipairs(statuses) do if s == "ready" then saw_ready = true end end
                if saw_ready then break end
                mare.task.sleep(20)
            end
            assert(saw_ready, "on_status never saw ready")

            dispose()
            t:close()
            assert((t:status()) == "closed")
            local closed_info, _, closed_code = t:open()
            assert(closed_info == nil and closed_code == "ENV_CLOSED", tostring(closed_code))
            return true
            "#,
        );

        let passed: bool = eval(&h, &script).await;
        unsafe { std::env::remove_var(sentinel) };
        assert!(passed);
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn mare_target_first_use_tilde_background_drain_and_cancel_while_connecting() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build_exposed().await;
        let argv = executor();
        let argv_lua = format!("{{ {} }}", argv.iter().map(|a| format!("{a:?}")).collect::<Vec<_>>().join(", "));
        let cwd = env.cwd.to_string_lossy().into_owned();
        let home_dir = env.home.path().to_string_lossy().into_owned();

        // 1. First-use `~` resolves after opening, not against the pre-open cwd.
        let tilde_script = format!(
            r#"
            local t = mare.target.connect("tilde-fs", {{
                argv = {argv_lua},
                cwd = {cwd:?},
                env = {{ MARE_HOME = {home_dir:?} }},
                connect_timeout_ms = 15000,
            }})
            local first_exists, e1, c1 = t.fs.exists("~")
            assert(first_exists == true, "first exists('~') failed: " .. tostring(e1) .. " " .. tostring(c1))
            local info = assert(t:info())
            assert(t.fs.resolve("~") == info.home)
            t:close()

            local u = mare.target.connect("tilde-proc", {{
                argv = {argv_lua},
                cwd = {cwd:?},
                env = {{ MARE_HOME = {home_dir:?} }},
                connect_timeout_ms = 15000,
            }})
            local r, re, rc = u.proc.run({{ cmd = "pwd", cwd = "~" }})
            assert(r and r.success, "first run cwd='~' failed: " .. tostring(re) .. " " .. tostring(rc))
            local uinfo = assert(u:info())
            local got = r.stdout:gsub("%s+$", "")
            assert(got == uinfo.home, "expected " .. uinfo.home .. ", got " .. got)
            u:close()
            return true
            "#,
        );
        assert!(eval::<bool>(&h, &tilde_script).await);

        // 2. Background child holding stdout open: run drains briefly after exit and leaves it alive.
        let bg_script = format!(
            r#"
            local t = mare.target.connect("bg-drain", {{
                argv = {argv_lua},
                cwd = {cwd:?},
                env = {{ MARE_HOME = {home_dir:?} }},
                connect_timeout_ms = 15000,
            }})
            assert(t:open())
            local started = mare.task.now()
            local r, err, code = t.proc.run({{
                cmd = "sh",
                args = {{ "-c", "sleep 6 & echo $!; echo hi" }},
                timeout_ms = 5000,
            }})
            local elapsed = mare.task.now() - started
            assert(r, "bg run failed: " .. tostring(err) .. " " .. tostring(code))
            assert(r.code == 0 and not r.timed_out and r.background_left == true,
                mare.json.encode({{ code = r.code, timed_out = r.timed_out, bg = r.background_left, elapsed = elapsed }}))
            assert(elapsed < 4000, "run waited for background child: " .. tostring(elapsed) .. "ms")
            local pid_s = r.stdout:match("^(%d+)")
            local bg_pid = assert(tonumber(pid_s), "missing bg pid in stdout: " .. r.stdout)
            assert(r.stdout:find("hi", 1, true), "missing hi in stdout: " .. r.stdout)
            assert(mare.proc.alive(bg_pid), "background child must stay alive after parent exit drain")
            t:close()
            return bg_pid
            "#,
        );
        let bg_pid = eval::<u32>(&h, &bg_script).await;
        dies(bg_pid).await;

        // 3. Cancel while connecting returns cancelled promptly instead of waiting for connect_timeout_ms.
        let cancel_script = format!(
            r#"
            local t = mare.target.connect("slow-connect", {{
                argv = {{ "sleep", "30" }},
                cwd = {cwd:?},
                connect_timeout_ms = 10000,
            }})
            local tok = mare.task.token()
            local off = t:on_status(function(st)
                if st == "connecting" then tok:cancel() end
            end)
            local started = mare.task.now()
            local r, err, code = t.proc.run({{ cmd = "true", cancel = tok }})
            local elapsed = mare.task.now() - started
            off()
            t:close()
            assert(r and r.cancelled == true, "expected cancelled result, got: " .. tostring(err) .. " " .. tostring(code))
            assert(elapsed < 5000, "cancel waited too long: " .. tostring(elapsed) .. "ms")
            return true
            "#,
        );
        assert!(eval::<bool>(&h, &cancel_script).await);

        h.shutdown().await;
    })
    .await;
}
