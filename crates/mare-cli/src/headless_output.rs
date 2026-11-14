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
        let mut file = {
            use std::os::fd::AsFd;
            File::from(std::io::stdout().as_fd().try_clone_to_owned()?)
        };
        #[cfg(windows)]
        let mut file = {
            use std::os::windows::io::AsHandle;
            File::from(std::io::stdout().as_handle().try_clone_to_owned()?)
        };
        #[cfg(not(any(unix, windows)))]
        let mut file = std::io::stdout();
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
        // Exactly one record is outstanding: callers await its flush before admitting the
        // next. Kernel tap backpressure and ordered Lagged records remain authoritative.
        self.sender
            .try_send((line, done))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "headless writer unavailable"))?;
        acknowledged.await.map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "headless writer stopped"))?
    }
}
