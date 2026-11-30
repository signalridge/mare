//! End-to-end integration tests for background cold compression of session logs (#559).

use std::time::{Duration, SystemTime};

use super::*;

fn set_age(path: &std::path::Path, age: Duration) {
    let target = SystemTime::now().checked_sub(age).unwrap();
    std::fs::OpenOptions::new().write(true).open(path).unwrap().set_modified(target).unwrap();
}

fn write_private_session(path: &std::path::Path, lines: &[Value], age: Duration) {
    mare_store::private_dir(path.parent().unwrap()).unwrap();
    let mut f = mare_shared::private::create_new(path).unwrap();
    use std::io::Write;
    for line in lines {
        writeln!(f, "{line}").unwrap();
    }
    f.sync_all().unwrap();
    drop(f);
    set_age(path, age);
}

async fn wait_cold_compression_done(h: &mare_host::Host) -> Value {
    let probe = "local c = mare.g['session.cold_compression']; return (type(c) == 'table' and c.done == true) and mare.json.encode(c) or ''";
    wait_until(WAIT_SECS, "startup cold compression sweep to finish", || async {
        !eval::<String>(h, probe).await.is_empty()
    })
    .await;
    let raw: String = eval(h, probe).await;
    serde_json::from_str(&raw).expect("completion record must be valid JSON")
}

#[tokio::test]
async fn background_cold_compression_runs_at_startup_and_preserves_resume_search_fork_and_history() {
    local(async {
        let env = TestEnv::new().await;
        let ws_dir = mare_shared::paths::sessions_dir().join(mare_store::cwd_slug(&env.cwd));
        let cold_path = ws_dir.join("2026-01-01T00-00-00_cold0001.jsonl");
        let fresh_path = ws_dir.join("2026-01-10T00-00-00_frsh0002.jsonl");
        let cold_gz = mare_store::compression::compressed_path(&cold_path);

        write_private_session(
            &cold_path,
            &[
                json!({"type":"session","version":3,"session_id":"cold0001","cwd":env.cwd,"created_at_ms":1000}),
                json!({"type":"message","entry_id":"u1","parent_entry_id":null,"created_at_ms":2000,
                       "message":{"role":"user","content":"remember cold secret needle"}}),
                json!({"type":"message","entry_id":"a1","parent_entry_id":"u1","created_at_ms":3000,
                       "message":{"role":"assistant","content":[{"type":"text","text":"stored safely"}]}}),
            ],
            Duration::from_secs(4 * 24 * 60 * 60),
        );
        write_private_session(
            &fresh_path,
            &[
                json!({"type":"session","version":3,"session_id":"frsh0002","cwd":env.cwd,"created_at_ms":4000}),
                json!({"type":"message","entry_id":"u2","parent_entry_id":null,"created_at_ms":5000,
                       "message":{"role":"user","content":"fresh prompt"}}),
            ],
            Duration::from_secs(24 * 60 * 60),
        );

        let cfg = json!({ "plugins": { "session": { "compress_after_days": 3 } } });
        let h = env.host().config(cfg).faux(json!([{ "text": "after resume" }])).build().await;
        expose(&h);

        let done = wait_cold_compression_done(&h).await;
        assert_eq!(done["ran"], true, "{done}");
        assert_eq!(done["stats"]["compressed"], 1, "{done}");
        assert_eq!(done["stats"]["skipped_not_cold"], 1, "{done}");
        assert!(cold_gz.is_file() && !cold_path.exists());
        assert!(
            index_rows()
                .iter()
                .any(|r| r["session_id"] == "cold0001" && r["path"].as_str().is_some_and(|p| p.ends_with(".jsonl.gz"))),
            "post-compression reconcile must update index path to .jsonl.gz"
        );
        assert!(fresh_path.is_file() && !mare_store::compression::compressed_path(&fresh_path).exists());

        // Artifact registry closure (including .jsonl.gz and compression.lock) must pass with 0600 permissions.
        assert_registered(env.home.path());

        // Search and fork snapshot work directly on the compressed log without decompressing it.
        let gz_str = cold_gz.to_string_lossy().replace('\\', "/");
        let snippet: String =
            eval(&h, &format!("return mare.store.search({gz_str:?}, 'cold secret needle') or ''")).await;
        assert!(snippet.contains("cold secret needle"), "search must read .jsonl.gz: {snippet}");
        let fork_len: String =
            eval(&h, &format!("return tostring(#mare.store.read_fork_snapshot({gz_str:?}, 'cold0001'))")).await;
        assert_eq!(fork_len, "3", "fork snapshot must read .jsonl.gz");
        assert!(cold_gz.is_file(), "search and fork must not decompress the cold log");

        // Resuming the compressed session restores history, materializes back to .jsonl, and appends.
        let loaded_id: String = eval(&h, "S:load({ session_id = 'cold0001' }); return S:info().session_id").await;
        assert_eq!(loaded_id, "cold0001");
        let history_len: String = eval(&h, "return tostring(#(S:entries()))").await;
        assert_eq!(history_len, "3", "resumed compressed session must restore header and all messages");
        assert!(cold_path.is_file() && !cold_gz.exists(), "resume must materialize .jsonl.gz back to .jsonl");

        let reply = h.prompt("continue", json!({})).await.unwrap();
        assert_eq!(reply["text"], "after resume");

        h.shutdown().await;
        assert_registered(env.home.path());
    })
    .await;
}

#[tokio::test]
async fn compress_cold_logs_false_disables_background_compression() {
    local(async {
        let env = TestEnv::new().await;
        let ws_dir = mare_shared::paths::sessions_dir().join(mare_store::cwd_slug(&env.cwd));
        let cold_path = ws_dir.join("2026-01-01T00-00-00_off00001.jsonl");
        let cold_gz = mare_store::compression::compressed_path(&cold_path);

        write_private_session(
            &cold_path,
            &[json!({"type":"session","version":3,"session_id":"off00001","cwd":env.cwd,"created_at_ms":1000})],
            Duration::from_secs(30 * 24 * 60 * 60),
        );

        let cfg = json!({ "plugins": { "session": { "compress_cold_logs": false } } });
        let h = env.host().config(cfg).build().await;
        // Wait deterministically for the entire startup background task to finish.
        let done = wait_cold_compression_done(&h).await;
        assert_eq!(done["ran"], false, "compress_cold_logs = false must skip cold compression: {done}");
        assert!(done["stats"].is_null(), "{done}");
        h.shutdown().await;

        assert!(cold_path.is_file(), "cold log must stay uncompressed when compress_cold_logs = false");
        assert!(!cold_gz.exists());
        assert!(!mare_shared::paths::sessions_dir().join("compression.lock").exists());
    })
    .await;
}

#[tokio::test]
async fn compress_after_days_threshold_is_respected() {
    local(async {
        let env = TestEnv::new().await;
        let sessions_dir = mare_shared::paths::sessions_dir();
        let ws_dir = sessions_dir.join(mare_store::cwd_slug(&env.cwd));
        let age5_path = ws_dir.join("2026-01-05T00-00-00_age00005.jsonl");
        let age10_path = ws_dir.join("2026-01-01T00-00-00_age00010.jsonl");
        let age5_gz = mare_store::compression::compressed_path(&age5_path);
        let age10_gz = mare_store::compression::compressed_path(&age10_path);
        let marker = sessions_dir.join("compression.lock");

        write_private_session(
            &age5_path,
            &[json!({"type":"session","version":3,"session_id":"age00005","cwd":env.cwd,"created_at_ms":2000})],
            Duration::from_secs(5 * 24 * 60 * 60),
        );
        write_private_session(
            &age10_path,
            &[json!({"type":"session","version":3,"session_id":"age00010","cwd":env.cwd,"created_at_ms":1000})],
            Duration::from_secs(10 * 24 * 60 * 60),
        );

        // 1. Default 7-day threshold via startup config wiring compresses 10d log and skips 5d log.
        let h1 = env.host().config(json!({ "plugins": { "session": { "compress_after_days": 7 } } })).build().await;
        let done1 = wait_cold_compression_done(&h1).await;
        assert_eq!(done1["ran"], true, "{done1}");
        assert_eq!(done1["stats"]["scanned"], 2, "{done1}");
        assert_eq!(done1["stats"]["compressed"], 1, "{done1}");
        assert_eq!(done1["stats"]["skipped_not_cold"], 1, "{done1}");
        assert!(age10_gz.is_file() && !age10_path.exists() && marker.is_file());
        assert!(age5_path.is_file() && !age5_gz.exists(), "5-day-old log must remain uncompressed at 7-day threshold");
        h1.shutdown().await;

        // 2. After run marker expires (>= 6h), a 3-day threshold via startup config compresses the 5d log.
        set_age(&marker, Duration::from_secs(7 * 60 * 60));
        let h2 = env.host().config(json!({ "plugins": { "session": { "compress_after_days": 3 } } })).build().await;
        let done2 = wait_cold_compression_done(&h2).await;
        assert_eq!(done2["ran"], true, "{done2}");
        assert_eq!(done2["stats"]["compressed"], 1, "{done2}");
        assert!(age5_gz.is_file() && !age5_path.exists());
        h2.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn pre_compression_jsonl_path_remains_usable_across_session_apis_and_cli() {
    local(async {
        let env = TestEnv::new().await;
        let ws_dir = mare_shared::paths::sessions_dir().join(mare_store::cwd_slug(&env.cwd));
        let plain_path = ws_dir.join("2026-01-01T00-00-00_stale001.jsonl");
        let gz_path = mare_store::compression::compressed_path(&plain_path);

        write_private_session(
            &plain_path,
            &[
                json!({"type":"session","version":3,"session_id":"stale001","cwd":env.cwd,"created_at_ms":1000}),
                json!({"type":"message","entry_id":"u1","parent_entry_id":null,"created_at_ms":2000,
                       "message":{"role":"user","content":"saved before compression"}}),
            ],
            Duration::from_secs(10 * 24 * 60 * 60),
        );
        assert_eq!(
            mare_store::compression::compress_file_if_cold(&plain_path, mare_store::compression::DEFAULT_MIN_AGE)
                .unwrap(),
            mare_store::compression::CompressionOutcome::Compressed
        );
        assert!(!plain_path.exists() && gz_path.is_file());

        let cfg = json!({ "plugins": { "session": { "compress_cold_logs": false } } });
        let h = env.host().config(cfg).build().await;
        expose(&h);
        exec(&h, "mare.store.index_reconcile()").await;

        let plain_str = plain_path.to_string_lossy().replace('\\', "/");
        let dir_str = ws_dir.to_string_lossy().replace('\\', "/");

        // 0. `mare.store.resolve_path` matches `compression::resolve_existing_path` (`is_file()`, never directories).
        let dir_resolved: bool = eval(&h, &format!("return mare.store.resolve_path({dir_str:?}) == nil")).await;
        assert!(dir_resolved, "resolve_path must reject directories");

        // 1. session.get(old_plain_path) resolves transparently to the compressed log.
        let got_id: String = eval(&h, &format!("return S:get({plain_str:?}).session_id")).await;
        assert_eq!(got_id, "stale001");

        // 2. session.archive / session.unarchive with pre-compression `.jsonl` path resolves, annotates, and updates index.
        exec(&h, &format!("S:archive({plain_str:?})")).await;
        let archived: bool = eval(&h, "return S:get('stale001').archived == true").await;
        assert!(archived, "session.archive with pre-compression .jsonl path must archive the compressed session");
        exec(&h, &format!("S:unarchive({plain_str:?})")).await;
        let unarchived: bool = eval(&h, "return S:get('stale001').archived == false").await;
        assert!(unarchived, "session.unarchive with pre-compression .jsonl path must unarchive the session");

        // Re-compress back to `.jsonl.gz` to also test `session.load({ path = old_plain_path })`.
        set_age(&plain_path, Duration::from_secs(10 * 24 * 60 * 60));
        assert_eq!(
            mare_store::compression::compress_file_if_cold(&plain_path, mare_store::compression::DEFAULT_MIN_AGE)
                .unwrap(),
            mare_store::compression::CompressionOutcome::Compressed
        );
        assert!(!plain_path.exists() && gz_path.is_file());
        exec(&h, "mare.store.index_reconcile()").await;

        // 3. session.load({ path = old_plain_path }) succeeds and restores the session.
        let loaded_id: String = eval(&h, &format!("S:load({{ path = {plain_str:?} }}); return S:info().session_id")).await;
        assert_eq!(loaded_id, "stale001");
        h.shutdown().await;

        // 4. Re-compress and verify real CLI `--rpc --resume <old_plain_path>` succeeds!
        set_age(&plain_path, Duration::from_secs(10 * 24 * 60 * 60));
        assert_eq!(
            mare_store::compression::compress_file_if_cold(&plain_path, mare_store::compression::DEFAULT_MIN_AGE)
                .unwrap(),
            mare_store::compression::CompressionOutcome::Compressed
        );
        assert!(!plain_path.exists() && gz_path.is_file());

        use std::io::{BufRead, BufReader, Write};
        use std::process::Stdio;
        let mut child = mare_cmd()
            .args(["--rpc", "--resume", plain_path.to_str().unwrap(), "--yolo", "--model", "faux/echo"])
            .env("MARE_HOME", env.home.path())
            .current_dir(&env.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocol_version": "3.0", "capabilities": {} } })
        )
        .unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        let init: Value = loop {
            line.clear();
            assert!(out.read_line(&mut line).unwrap() > 0, "unexpected EOF waiting for initialize");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id").and_then(Value::as_i64) == Some(1) {
                break v;
            }
        };
        assert!(init.get("error").is_none(), "{init}");
        assert_eq!(init["result"]["session"]["session_id"], "stale001", "CLI --resume with pre-compression .jsonl path must resume: {init}");
        writeln!(stdin, "{}", json!({ "jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": {} })).unwrap();
        stdin.flush().unwrap();
        drop(stdin);
        assert!(child.wait().unwrap().success());
    })
    .await;
}
