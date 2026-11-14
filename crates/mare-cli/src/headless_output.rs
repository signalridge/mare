//! One bounded, ordered stdout writer outside the current-thread Lua/Tokio runtime.
//! Adapted from Codex336b19ab26e0d4e36b16d8a21d668632cd800207
//! codex-rs/app-server-transport/src/transport/stdio.rs:79-99,136-149 (bounded I/O
//! thread and completion acknowledgement), plus dsh39163dd30f703a79079e2d2446545cff3c453738
//! packages/sdk/protocol/src/transport.ts:168-178 (flush ordering). Modified to own a
//! platform stdout duplicate, flush complete lines and report I/O errors without logging.
//! Copyright 2025 OpenAI. Apache-2.0; see licenses/Codex-Apache-2.0.txt.

use std::fs::File;
use std::io::{self, Write};
use tokio::sync::{mpsc, oneshot};

type Record = (String, oneshot::Sender<io::Result<()>>);

pub(crate) struct Output {
    sender: mpsc::Sender<Record>,
}

impl Output {
    pub fn new() -> io::Result<Self> {
        // Use an owned duplicate, not stdout().lock(): a blocked writer must not hold the
        // process-wide stdio lock during shutdown, and must not occupy Tokio's blocking pool.
        #[cfg(unix)]
        let file = {
            use std::os::fd::AsFd;
            File::from(std::io::stdout().as_fd().try_clone_to_owned()?)
        };
        #[cfg(windows)]
        let file = {
            use std::os::windows::io::AsHandle;
            File::from(std::io::stdout().as_handle().try_clone_to_owned()?)
        };
        #[cfg(not(any(unix, windows)))]
        let file = std::io::stdout();
        Self::from_writer(file)
    }

    pub(crate) fn from_writer<W: Write + Send + 'static>(mut file: W) -> io::Result<Self> {
        let (sender, mut receiver) = mpsc::channel::<Record>(1);
        std::thread::Builder::new().name("mare-headless-stdout".into()).spawn(move || {
            while let Some((line, done)) = receiver.blocking_recv() {
                let result =
                    file.write_all(line.as_bytes()).and_then(|_| file.write_all(b"\n")).and_then(|_| file.flush());
                let failed = result.is_err();
                let _ = done.send(result);
                if failed {
                    break;
                }
            }
        })?;
        Ok(Self { sender })
    }

    pub async fn line(&self, line: String) -> io::Result<()> {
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
}

#[cfg(test)]
mod tests {
    use super::Output;
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex, mpsc};
    use tokio::sync::oneshot;

    struct GatedWriter {
        lines: Arc<Mutex<Vec<u8>>>,
        entered: Option<oneshot::Sender<()>>,
        release: Option<mpsc::Receiver<()>>,
    }

    impl Write for GatedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if let Some(tx) = self.entered.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release.take() {
                let _ = rx.recv();
            }
            self.lines.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelling_in_flight_write_does_not_drop_terminal_records() {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let buf = Arc::new(Mutex::new(Vec::new()));
        let output = Output::from_writer(GatedWriter {
            lines: buf.clone(),
            entered: Some(entered_tx),
            release: Some(release_rx),
        })
        .unwrap();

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
        let cancelled = tokio::time::timeout(std::time::Duration::ZERO, output.line("event-2".into())).await;
        assert!(cancelled.is_err());

        // Unblock the writer thread, then emit the terminal records.
        release_tx.send(()).unwrap();
        first.await.unwrap();
        output.line("turn.failed".into()).await.unwrap();
        output.line("settled".into()).await.unwrap();

        let written = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines, ["event-1", "event-2", "turn.failed", "settled"]);
    }
}
