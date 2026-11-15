//! Real stdout backpressure: reader stays open, with kernel readiness as the barrier.
use crate::common::*;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::Stdio;
use std::time::{Duration, Instant};

struct FloodBarrier {
    addr: std::net::SocketAddr,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    rx: std::sync::mpsc::Receiver<std::io::Result<(std::net::TcpStream, std::net::SocketAddr)>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FloodBarrier {
    fn spawn(listener: std::net::TcpListener) -> Self {
        Self::spawn_with_done(listener, None)
    }

    fn spawn_with_done(
        listener: std::net::TcpListener,
        done: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Self {
        let addr = listener.local_addr().unwrap();
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancelled_thread = std::sync::Arc::clone(&cancelled);
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let res = listener.accept();
            if !cancelled_thread.load(std::sync::atomic::Ordering::Acquire) {
                let _ = tx.send(res);
            }
            if let Some(done) = done {
                done.store(true, std::sync::atomic::Ordering::Release);
            }
        });
        Self { addr, cancelled, rx, thread: Some(thread) }
    }

    fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<std::io::Result<(std::net::TcpStream, std::net::SocketAddr)>, std::sync::mpsc::RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }
}

impl Drop for FloodBarrier {
    fn drop(&mut self) {
        self.cancelled.store(true, std::sync::atomic::Ordering::Release);
        if let Some(thread) = self.thread.take() {
            if !thread.is_finished() {
                let _ = std::net::TcpStream::connect(self.addr);
            }
            let _ = thread.join();
        }
    }
}

pub(super) struct Pressure {
    pub(super) child: ChildGroup,
    output: BufReader<std::fs::File>,
    writer: std::fs::File,
    flood_listener: Option<std::net::TcpListener>,
    pub(super) _home: tempfile::TempDir,
}

impl Pressure {
    fn new(timeout: bool) -> Self {
        Self::configured(timeout, |_| String::new())
    }

    pub(super) fn configured(timeout: bool, configure: impl FnOnce(&std::path::Path) -> String) -> Self {
        let home = tempfile::tempdir().unwrap();
        let script = home.path().join("faux.json");
        std::fs::write(&script, json!([{ "text":"unused" }]).to_string()).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let flood_url = format!("http://127.0.0.1:{}/flood", listener.local_addr().unwrap().port());
        let config = home.path().join("config");
        std::fs::create_dir_all(config.join("plugins")).unwrap();
        std::fs::write(config.join("init.lua"), "mare.setup { plugins = { agent = { enabled = false }, status = { enabled = false }, jobs = { enabled = false } } }").unwrap();
        let prepare = configure(home.path());
        std::fs::write(config.join("plugins/pressure.lua"), r#"
            return { name = "pressure", apply = function(ctx)
                ctx:on("frontend/abort", function() return {ok=true,cancelled=mare.json.array()} end)
                ctx:on("frontend/busy", function() return false end)
                local held
                ctx:on("frontend/prompt", function(req)
                    __PREPARE__
                    ctx:emit("agent/start", {turn_id=req.opts.turn_id or "pressure-turn",text=req.text})
                    ctx:emit("agent/notice", {level="info",text="pressure-block:" .. string.rep("x",524288)})
                    for i=1,6000 do ctx:emit("agent/notice", {level="info",text="pressure:" .. i}) end
                    mare.http.request({ url = __FLOOD_BARRIER__, timeout_ms = 15000 })
                    local message = {id="pressure-final",role="assistant",content=mare.json.array({{type="text",text="pressure-done"}})}
                    ctx:emit("agent/message", {message=message})
                    ctx:emit("agent/end", {text="pressure-done",messages=mare.json.array({message}),usage={},termination_reason="completed"})
                    return {text="pressure-done",messages=mare.json.array({message}),usage={},termination_reason="completed"}
                end)
            end }
        "# .replace("__PREPARE__", &prepare).replace("__FLOOD_BARRIER__", &json!(flood_url).to_string())).unwrap();
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let reader = unsafe { std::fs::File::from_raw_fd(fds[0]) };
        let writer = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        let mut command = mare_cmd();
        command.args(["-p", "--json", "--model", "faux/echo", "--no-session", "--yolo"]);
        if timeout {
            command.args(["--timeout", "300ms"]);
        }
        let child = ChildGroup(
            command
                .arg("go")
                .env("MARE_HOME", home.path())
                .env("MARE_FAUX_SCRIPT", &script)
                .current_dir(home.path())
                .stdin(Stdio::null())
                .stdout(writer.try_clone().unwrap())
                .stderr(std::fs::File::create(home.path().join("stderr.log")).unwrap())
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        let mut output = BufReader::new(reader);
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["type"], "session");
        Self { child, output, writer, flood_listener: Some(listener), _home: home }
    }

    fn accept_flood_barrier(&mut self, timeout: Duration) -> std::net::TcpStream {
        let listener = self.flood_listener.take().expect("flood_listener already taken");
        let barrier = FloodBarrier::spawn(listener);
        barrier.recv_timeout(timeout).expect("producer stopped polling behind stdout").unwrap().0
    }
    pub(super) fn blocked(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let mut available = 0;
            assert_eq!(unsafe { libc::ioctl(self.output.get_ref().as_raw_fd(), libc::FIONREAD, &mut available) }, 0);
            let mut ready = libc::pollfd { fd: self.writer.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
            assert!(unsafe { libc::poll(&mut ready, 1, 0) } >= 0);
            if available > 0 && ready.revents & libc::POLLOUT == 0 {
                return;
            }
            assert!(
                self.child.0.try_wait().unwrap().is_none(),
                "process exited before backpressure: {}",
                std::fs::read_to_string(self._home.path().join("stderr.log")).unwrap_or_default()
            );
            assert!(Instant::now() < deadline, "stdout never filled");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn timeout_still_expires_when_an_open_stdout_reader_does_not_read() {
    let mut pressure = Pressure::new(true);
    pressure.blocked();
    let deadline = Instant::now() + Duration::from_secs(8);
    let status = loop {
        if let Some(status) = pressure.child.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "--timeout was frozen behind stdout backpressure");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(4));
    // The actual reader has remained open and unread the entire time; this was not EPIPE.
}

#[test]
fn resumed_stdout_preserves_required_records_and_exact_lagged_order() {
    use std::io::Write;
    let mut pressure = Pressure::new(false);
    pressure.blocked();
    let mut stream = pressure.accept_flood_barrier(Duration::from_secs(15));
    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
    let _ = stream.flush();
    drop(stream);
    // There are no additional writers in the test. Closing this duplicate permits real EOF.
    drop(pressure.writer);
    let mut records = Vec::new();
    for line in pressure.output.lines() {
        records.push(serde_json::from_str::<Value>(&line.unwrap()).unwrap());
    }
    let status = pressure.child.0.wait().unwrap();
    assert!(
        status.success(),
        "status={status:?}, last={:?}, stderr={}",
        records.last(),
        std::fs::read_to_string(pressure._home.path().join("stderr.log")).unwrap_or_default()
    );
    let mut notices = 0;
    let mut skipped = 0;
    let mut last_notice = 0;
    let mut lagged = None;
    let mut message = None;
    for (index, record) in records.iter().enumerate() {
        match record["type"].as_str().unwrap() {
            "agent/notice" => {
                notices += 1;
                if let Some(number) = record["data"]["text"].as_str().unwrap().strip_prefix("pressure:") {
                    let number: usize = number.parse().unwrap();
                    assert!(number > last_notice, "notice order changed");
                    last_notice = number;
                }
                assert!(lagged.is_none(), "best-effort prefix appeared after its Lagged marker");
            }
            "lagged" => {
                skipped += record["data"]["skipped"].as_u64().unwrap() as usize;
                lagged = Some(index);
            }
            "agent/message" => {
                assert!(message.is_none());
                message = Some(index);
            }
            _ => {}
        }
    }
    assert!(skipped > 0, "the paused reader must produce visible best-effort loss");
    assert_eq!(notices + skipped, 6001, "skipped count must exactly account for selected notices");
    assert!(lagged.unwrap() < message.unwrap(), "Lagged must precede the required message");
    assert_eq!(records.last().unwrap()["type"], "settled");
    assert_eq!(records.last().unwrap()["data"]["text"], "pressure-done");
    assert_eq!(records.iter().filter(|r| r["type"] == "agent/end").count(), 1);
    assert_eq!(records.iter().filter(|r| r["type"] == "settled").count(), 1);
}

#[test]
fn flood_barrier_thread_is_reclaimed_on_drop() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let finished = Arc::new(AtomicBool::new(false));
    let barrier = FloodBarrier::spawn_with_done(listener, Some(Arc::clone(&finished)));
    drop(barrier);
    assert!(finished.load(Ordering::Acquire), "listener thread was not joined/reclaimed on drop");
}
