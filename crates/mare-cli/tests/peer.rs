//! Peer socket + registry (SPEC §5.11): `mare --rpc --peer` serves the same RPC on
//! `<state>/peers/<pid>.sock` (0600, several clients, per-connection ctx) and registers
//! `<pid>.json` with its status; both disappear on shutdown.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Rpc<R: BufRead, W: Write> {
    r: R,
    w: W,
    next: u64,
}

impl<R: BufRead, W: Write> Rpc<R, W> {
    fn send(&mut self, v: Value) {
        writeln!(self.w, "{v}").unwrap();
        self.w.flush().unwrap();
    }
    fn read(&mut self) -> Value {
        let mut line = String::new();
        assert!(self.r.read_line(&mut line).unwrap() > 0, "connection closed");
        serde_json::from_str(&line).unwrap()
    }
    /// Request and wait for its response; `on_call` answers mare → host callbacks meanwhile.
    fn call(&mut self, method: &str, params: Value, mut on_call: impl FnMut(&Value) -> Value) -> Value {
        self.next += 1;
        let id = self.next;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let m = self.read();
            if m.get("method").is_some() {
                if let Some(cid) = m.get("id") {
                    let result = on_call(&m);
                    self.send(json!({ "jsonrpc": "2.0", "id": cid, "result": result }));
                }
                continue;
            }
            if m["id"] == id {
                return m;
            }
        }
    }
}

fn socket_client(path: &str) -> Rpc<BufReader<UnixStream>, UnixStream> {
    let s = UnixStream::connect(path).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    Rpc { r: BufReader::new(s.try_clone().unwrap()), w: s, next: 0 }
}

#[test]
fn peer_socket_and_registry() {
    let home = tempfile::tempdir().unwrap();
    let work = home.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let script = home.path().join("faux.json");
    let call = json!({ "tool_calls": [{ "name": "peer_tool", "arguments": { "q": 1 } }] });
    std::fs::write(&script, json!([call, { "text": "one" }, call, { "text": "two" }]).to_string()).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_mare"))
        .args(["--rpc", "--peer", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(&work)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    let peers = home.path().join("state/peers");
    let (json_path, sock) = (peers.join(format!("{pid}.json")), peers.join(format!("{pid}.sock")));
    let t0 = Instant::now();
    while !(json_path.exists() && sock.exists()) {
        assert!(t0.elapsed() < Duration::from_secs(20), "peer registry never appeared");
        std::thread::sleep(Duration::from_millis(50));
    }

    // registry entry + socket permissions
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600);
    let entry: Value = serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
    assert_eq!(entry["pid"], pid);
    assert_eq!(entry["socket"], sock.to_string_lossy().as_ref());
    assert!(entry["name"].as_str().unwrap().starts_with("work-"), "{entry}");
    assert!(entry["status"]["state"].is_string(), "{entry}");

    let mut primary = Rpc { r: BufReader::new(child.stdout.take().unwrap()), w: child.stdin.take().unwrap(), next: 0 };
    primary.call("initialize", json!({ "capabilities": {} }), |_| json!(null));

    // two concurrent socket clients; A registers a tool, B only reads state
    let sp = sock.to_string_lossy().to_string();
    let mut a = socket_client(&sp);
    let mut b = socket_client(&sp);
    let init = a.call("initialize", json!({ "capabilities": { "tools": true, "ui": true } }), |_| json!(null));
    assert_eq!(init["result"]["capabilities"]["callbacks"]["ui"], false, "a peer must not take over the UI");
    b.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    let reg = a.call(
        "tools.register",
        json!({ "tools": [{ "name": "peer_tool", "description": "answers", "parameters": { "type": "object" } }] }),
        |_| json!(null),
    );
    assert!(reg.get("error").is_none(), "{reg}");
    let st = b.call("state.get", json!({}), |_| json!(null));
    assert!(st.get("result").is_some(), "{st}");

    // the primary's prompt calls A's tool: A answers the tool.call over its socket
    let a_thread = std::thread::spawn(move || {
        // serve callbacks until the server's call arrives and is answered
        let m = loop {
            let m = a.read();
            if m.get("id").is_some() {
                break m; // notifications (events, status) are skipped
            }
        };
        assert_eq!(m["method"], "tool.call", "{m}");
        a.send(json!({ "jsonrpc": "2.0", "id": m["id"], "result": { "content": "from-peer" } }));
        a
    });
    let r = primary.call("prompt", json!({ "text": "go", "wait": true }), |_| json!(null));
    let a = a_thread.join().unwrap();
    assert!(r["result"]["result"].to_string().contains("from-peer"), "{r}");

    // A disconnects: its tool is disposed with its ctx
    drop(a);
    std::thread::sleep(Duration::from_millis(300));
    let r = primary.call("prompt", json!({ "text": "again", "wait": true }), |_| json!(null));
    let dump = r["result"]["result"].to_string();
    assert!(!dump.contains("from-peer") && dump.to_lowercase().contains("peer_tool"), "{r}");

    // shutdown removes the registry entry and the socket
    primary.call("shutdown", json!({}), |_| json!(null));
    drop(b);
    let _ = child.wait();
    assert!(!json_path.exists() && !sock.exists(), "registry not cleaned up");
}
