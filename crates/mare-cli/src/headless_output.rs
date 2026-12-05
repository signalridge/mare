//! One bounded, ordered stdout writer outside the current-thread Lua/Tokio runtime.
//! Uses a bounded I/O thread with completion acknowledgement and flush ordering,
//! owning a platform stdout duplicate to flush complete lines and report I/O errors without logging.
//! Copyright 2025 OpenAI (Apache-2.0).

use mare_shared::wire_projection::WireProjector;
use serde_json::Value;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

type Record = (String, oneshot::Sender<io::Result<()>>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StdoutError {
    BrokenPipe,
    Io(String),
}

fn classify_io_error(err: &io::Error) -> StdoutError {
    if err.kind() == io::ErrorKind::BrokenPipe { StdoutError::BrokenPipe } else { StdoutError::Io(err.to_string()) }
}

fn record_error_slot(slot: &Mutex<Option<StdoutError>>, err: StdoutError) {
    let mut guard = slot.lock().unwrap();
    if guard.is_none() {
        *guard = Some(err);
    }
}

pub(crate) struct Output {
    sender: mpsc::Sender<Record>,
    projector: Option<WireProjector>,
    first_error: Arc<Mutex<Option<StdoutError>>>,
    stdout_is_tty: bool,
    stderr_is_tty: bool,
    #[cfg(test)]
    stderr_sink: Option<Arc<Mutex<Vec<u8>>>>,
}

pub(crate) enum Line {
    Json(Value),
    Text(String),
    /// Events are already projected on entry to the session log.
    Event(String),
}

impl Output {
    pub fn new(projector: Option<WireProjector>) -> io::Result<Self> {
        use std::io::IsTerminal;
        // Use an owned duplicate, not stdout().lock(): a blocked writer must not hold the
        // process-wide stdio lock during shutdown, and must not occupy Tokio's blocking pool.
        let file = crate::clone_protocol_stdout()?;
        let stdout_is_tty = file.is_terminal();
        let stderr_is_tty = io::stderr().is_terminal();
        Self::from_writer_inner(
            file,
            projector,
            stdout_is_tty,
            stderr_is_tty,
            #[cfg(test)]
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn from_writer<W: Write + Send + 'static>(
        file: W,
        projector: Option<WireProjector>,
    ) -> io::Result<Self> {
        Self::from_writer_inner(
            file,
            projector,
            false,
            false,
            #[cfg(test)]
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn from_writer_with_stderr<W: Write + Send + 'static>(
        file: W,
        projector: Option<WireProjector>,
        stderr_sink: Arc<Mutex<Vec<u8>>>,
    ) -> io::Result<Self> {
        Self::from_writer_inner(file, projector, false, false, Some(stderr_sink))
    }

    #[cfg(test)]
    pub(crate) fn set_tty_for_test(&mut self, stdout_is_tty: bool, stderr_is_tty: bool) {
        self.stdout_is_tty = stdout_is_tty;
        self.stderr_is_tty = stderr_is_tty;
    }

    fn from_writer_inner<W: Write + Send + 'static>(
        mut file: W,
        projector: Option<WireProjector>,
        stdout_is_tty: bool,
        stderr_is_tty: bool,
        #[cfg(test)] stderr_sink: Option<Arc<Mutex<Vec<u8>>>>,
    ) -> io::Result<Self> {
        let (sender, mut receiver) = mpsc::channel::<Record>(1);
        let first_error = Arc::new(Mutex::new(None));
        let thread_error = Arc::clone(&first_error);
        std::thread::Builder::new().name("mare-headless-stdout".into()).spawn(move || {
            while let Some((line, done)) = receiver.blocking_recv() {
                let result =
                    file.write_all(line.as_bytes()).and_then(|_| file.write_all(b"\n")).and_then(|_| file.flush());
                if let Err(ref err) = result {
                    record_error_slot(&thread_error, classify_io_error(err));
                    let _ = done.send(result);
                    break;
                }
                let _ = done.send(result);
            }
        })?;
        Ok(Self {
            sender,
            projector,
            first_error,
            stdout_is_tty,
            stderr_is_tty,
            #[cfg(test)]
            stderr_sink,
        })
    }

    fn format_terminal_text(&self, text: &str, is_tty: bool) -> String {
        let projected = self.project_text(text);
        if is_tty { mare_shared::ansi::sanitize(&projected, false) } else { projected }
    }

    pub fn record_error(&self, err: &io::Error) {
        record_error_slot(&self.first_error, classify_io_error(err));
    }

    pub fn record_broken_pipe(&self) {
        record_error_slot(&self.first_error, StdoutError::BrokenPipe);
    }

    pub fn first_error(&self) -> Option<StdoutError> {
        self.first_error.lock().unwrap().clone()
    }

    pub fn has_error(&self) -> bool {
        self.first_error.lock().unwrap().is_some()
    }

    pub async fn line(&self, line: Line) -> io::Result<()> {
        let line = match line {
            Line::Json(mut value) => {
                if let Some(projector) = &self.projector {
                    projector.project_json(&mut value);
                }
                value.to_string()
            }
            Line::Text(text) => self.format_terminal_text(&text, self.stdout_is_tty),
            Line::Event(text) => text,
        };
        let (done, acknowledged) = oneshot::channel();
        // Normally one record is outstanding at a time, but cancelling `run_inner` on
        // `--timeout` can leave a record queued in the channel while the timeout path
        // emits `turn.failed` / `settled`. Await channel space rather than treating `Full`
        // as `BrokenPipe`.
        self.sender
            .send((line, done))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "headless writer unavailable"))?;
        acknowledged.await.map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "headless writer stopped"))?
    }

    fn project_text(&self, text: &str) -> String {
        self.projector.as_ref().map_or_else(|| text.to_owned(), |p| p.project_str(text))
    }

    pub fn stderr(&self, text: &str) {
        #[cfg(test)]
        if let Some(sink) = &self.stderr_sink {
            let mut guard = sink.lock().unwrap();
            let _ = self.write_stderr(text, &mut *guard);
            return;
        }
        let _ = self.write_stderr(text, io::stderr().lock());
    }

    fn write_stderr(&self, text: &str, mut writer: impl Write) -> io::Result<()> {
        writeln!(writer, "{}", self.format_terminal_text(text, self.stderr_is_tty))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{Line, Output};
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex, mpsc};
    use tokio::sync::oneshot;

    #[test]
    fn stderr_projects_registered_values_at_the_writer_boundary() {
        let lua = mlua::Lua::new();
        let mare = lua.create_table().unwrap();
        lua.globals().set("mare", mare.clone()).unwrap();
        mare_binding::projection::install(&lua, &mare).unwrap();
        let secret = "HEADLESS_STDERR_SECRET_42";
        lua.globals().set("SECRET", secret).unwrap();
        let _lease: mlua::Value = lua.load("return mare.projection.register(SECRET)").eval().unwrap();
        let projector = mare_shared::wire_projection::hook(&lua).unwrap();
        let output = Output::from_writer(io::sink(), Some(projector)).unwrap();
        let mut bytes = Vec::new();
        output.write_stderr(&format!("failure: {secret}"), &mut bytes).unwrap();
        let written = String::from_utf8(bytes).unwrap();
        assert!(!written.contains(secret), "stderr leaked registered text: {written}");
        assert!(written.contains("[[mare-value:"));
        assert!(written.ends_with('\n'));
    }

    pub(crate) struct GatedWriter {
        pub(crate) lines: Arc<Mutex<Vec<u8>>>,
        pub(crate) entered: Option<oneshot::Sender<()>>,
        pub(crate) release: Option<mpsc::Receiver<()>>,
        pub(crate) fail_with: Option<(io::ErrorKind, &'static str)>,
    }

    impl GatedWriter {
        pub(crate) fn new(
            lines: Arc<Mutex<Vec<u8>>>,
            entered: Option<oneshot::Sender<()>>,
            release: Option<mpsc::Receiver<()>>,
        ) -> Self {
            Self { lines, entered, release, fail_with: None }
        }

        pub(crate) fn failing(
            entered: oneshot::Sender<()>,
            release: mpsc::Receiver<()>,
            kind: io::ErrorKind,
            msg: &'static str,
        ) -> Self {
            Self {
                lines: Arc::new(Mutex::new(Vec::new())),
                entered: Some(entered),
                release: Some(release),
                fail_with: Some((kind, msg)),
            }
        }
    }

    impl Write for GatedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if let Some(tx) = self.entered.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release.take() {
                let _ = rx.recv();
            }
            if let Some((kind, msg)) = self.fail_with {
                return Err(io::Error::new(kind, msg));
            }
            self.lines.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn output_projects_json_and_text_at_the_writer_boundary() {
        let lua = mlua::Lua::new();
        let mare = lua.create_table().unwrap();
        lua.globals().set("mare", mare.clone()).unwrap();
        mare_binding::projection::install(&lua, &mare).unwrap();
        let secret = "HEADLESS_SECRET_42\nquoted\"value";
        lua.globals().set("SECRET", secret).unwrap();
        let _lease: mlua::Value = lua.load("return mare.projection.register(SECRET)").eval().unwrap();
        let projector = mare_shared::wire_projection::hook(&lua).unwrap();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let output = Output::from_writer(GatedWriter::new(bytes.clone(), None, None), Some(projector)).unwrap();

        output.line(Line::Json(serde_json::json!({ "type": "settled", "data": { "error": secret } }))).await.unwrap();
        output.line(Line::Text(format!("failure: {secret}"))).await.unwrap();
        output.line(Line::Event("already projected event".into())).await.unwrap();

        let written = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert!(!written.contains(secret), "headless output leaked registered text: {written}");
        let mut lines = written.lines();
        let record: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert!(record["data"]["error"].as_str().unwrap().contains("[[mare-value:"));
        assert!(lines.next().unwrap().contains("[[mare-value:"));
        assert_eq!(lines.next(), Some("already projected event"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelling_in_flight_write_does_not_drop_terminal_records() {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let buf = Arc::new(Mutex::new(Vec::new()));
        let output =
            Output::from_writer(GatedWriter::new(buf.clone(), Some(entered_tx), Some(release_rx)), None).unwrap();

        // First write enters the writer thread and blocks at the deterministic gate.
        let first = tokio::spawn({
            let sender = output.sender.clone();
            async move {
                let (done, ack) = oneshot::channel();
                sender.send(("event-1".into(), done)).await.unwrap();
                ack.await.unwrap().unwrap();
            }
        });
        entered_rx.await.unwrap();

        // Second write fills the capacity-1 channel and is then cancelled (simulating --timeout).
        let cancelled =
            tokio::time::timeout(std::time::Duration::ZERO, output.line(Line::Event("event-2".into()))).await;
        assert!(cancelled.is_err());

        // Unblock the writer thread, then emit the terminal records.
        release_tx.send(()).unwrap();
        first.await.unwrap();
        output.line(Line::Event("turn.failed".into())).await.unwrap();
        output.line(Line::Event("settled".into())).await.unwrap();

        let written = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines, ["event-1", "event-2", "turn.failed", "settled"]);
    }

    #[test]
    fn first_stdout_error_distinguishes_broken_pipe_from_other_io_errors() {
        let output = Output::from_writer(io::sink(), None).unwrap();
        assert!(!output.has_error());
        output.record_error(&io::Error::new(io::ErrorKind::StorageFull, "No space left on device"));
        // Subsequent BrokenPipe from the stopped writer thread must not overwrite the first error.
        output.record_broken_pipe();
        assert!(matches!(output.first_error(), Some(super::StdoutError::Io(msg)) if msg.contains("No space left")));

        let output_pipe = Output::from_writer(io::sink(), None).unwrap();
        output_pipe.record_error(&io::Error::new(io::ErrorKind::BrokenPipe, "Broken pipe"));
        assert_eq!(output_pipe.first_error(), Some(super::StdoutError::BrokenPipe));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelling_in_flight_write_preserves_writer_thread_error() {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let output = Output::from_writer(
            GatedWriter::failing(entered_tx, release_rx, io::ErrorKind::StorageFull, "No space left on device"),
            None,
        )
        .unwrap();

        let (cancelled_tx, cancelled_rx) = oneshot::channel();
        let mut fut = Box::pin(output.line(Line::Event("event-1".into())));
        tokio::select! {
            biased;
            _ = &mut fut => panic!("expected first write to block at gate"),
            _ = entered_rx => {
                // Simulate --timeout dropping the awaiting future before the writer returns its error.
                let _ = cancelled_tx.send(());
            }
        }
        drop(fut);
        cancelled_rx.await.unwrap();
        release_tx.send(()).unwrap();

        // Wait until the writer thread finishes processing the failure and closes the channel.
        let second_err = output.line(Line::Event("settled".into())).await.unwrap_err();
        output.record_error(&second_err);
        assert!(
            matches!(output.first_error(), Some(super::StdoutError::Io(ref msg)) if msg.contains("No space left")),
            "writer thread Io error must not be lost or overwritten: {:?}",
            output.first_error()
        );
    }

    #[tokio::test]
    async fn tty_sanitizes_ansi_after_secret_projection_while_piped_and_json_stay_raw() {
        let lua = mlua::Lua::new();
        let mare = lua.create_table().unwrap();
        lua.globals().set("mare", mare.clone()).unwrap();
        mare_binding::projection::install(&lua, &mare).unwrap();
        let ansi_secret = "tok-\x1b[31mhidden";
        lua.globals().set("SECRET", ansi_secret).unwrap();
        let _lease: mlua::Value = lua.load("return mare.projection.register(SECRET)").eval().unwrap();
        let projector = mare_shared::wire_projection::hook(&lua).unwrap();

        // 1. TTY mode: projects secrets BEFORE stripping ANSI escapes, preserves Line::Json raw, strips stderr ANSI.
        let tty_bytes = Arc::new(Mutex::new(Vec::new()));
        let mut tty_out =
            Output::from_writer(GatedWriter::new(tty_bytes.clone(), None, None), Some(projector.clone())).unwrap();
        tty_out.set_tty_for_test(true, true);
        tty_out
            .line(Line::Json(
                serde_json::json!({ "type": "msg", "data": { "raw": "keep\x1b[32mcolor", "s": ansi_secret } }),
            ))
            .await
            .unwrap();
        tty_out.line(Line::Text(format!("out {ansi_secret} and \x1b]52;c;pwnd\x07\x1b[31mend"))).await.unwrap();
        let mut tty_err = Vec::new();
        tty_out.write_stderr(&format!("err {ansi_secret} \x1b[2Jclear"), &mut tty_err).unwrap();

        let written_tty = String::from_utf8(tty_bytes.lock().unwrap().clone()).unwrap();
        let mut tty_lines = written_tty.lines();
        let json_line: serde_json::Value = serde_json::from_str(tty_lines.next().unwrap()).unwrap();
        assert_eq!(json_line["data"]["raw"], "keep\x1b[32mcolor");
        assert!(!json_line["data"]["s"].as_str().unwrap().contains("hidden"));
        let text_line = tty_lines.next().unwrap();
        assert!(!text_line.contains('\x1b') && !text_line.contains('\x07'), "{text_line:?}");
        assert!(!text_line.contains("hidden"), "projection must run before sanitize: {text_line}");
        assert!(text_line.contains("[[mare-value:"), "{text_line}");
        let err_line = String::from_utf8(tty_err).unwrap();
        assert!(!err_line.contains('\x1b') && !err_line.contains("hidden"), "{err_line:?}");

        // 2. Non-TTY piped mode: Text and stderr stay raw (only projected), preserving pipe contract.
        let pipe_bytes = Arc::new(Mutex::new(Vec::new()));
        let pipe_out = Output::from_writer(GatedWriter::new(pipe_bytes.clone(), None, None), Some(projector)).unwrap();
        pipe_out.line(Line::Text("plain \x1b[32mok".into())).await.unwrap();
        let mut pipe_err = Vec::new();
        pipe_out.write_stderr("err \x1b[32mok", &mut pipe_err).unwrap();
        assert_eq!(String::from_utf8(pipe_bytes.lock().unwrap().clone()).unwrap(), "plain \x1b[32mok\n");
        assert_eq!(String::from_utf8(pipe_err).unwrap(), "err \x1b[32mok\n");
    }
}
