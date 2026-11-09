//! The process terminal through termina (SPEC §2): raw mode, the window size and the input event
//! stream. Output never goes through here: every byte goes out through the single write exit
//! (`out`), and the modes mare turns on are its own bytes (`modes`).
//!
//! The terminal is opened once for the TUI and kept until it ends (`close`); handoffs (external
//! editor, Ctrl+Z) only switch it back to cooked mode and raw again.
//!
//! [`Events`] is mare's own async adapter over termina's blocking reader instead of termina's
//! `EventStream`, whose helper thread retries a failed read forever and never wakes the task: the
//! EOF / EIO of a terminal that disappeared without a SIGHUP must reach the event loop, which
//! quits on it like on SIGHUP (SPEC §8.1). Like termina's own stream, the reader only waits on
//! the terminal while the loop asks for input, so a program the terminal is handed to keeps its
//! keys; and whichever task polled last is the one woken (a `now_or_never` poll can't swallow the
//! wakeup).

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

pub use termina::event::{KeyCode, KeyEvent, KeyEventKind, Modifiers, MouseButton, MouseEvent, MouseEventKind};
pub use termina::{Event, WindowSize};
use termina::{EventReader, PlatformTerminal, PlatformWaker, Terminal as _};

static TERM: Mutex<Option<PlatformTerminal>> = Mutex::new(None);

fn term() -> MutexGuard<'static, Option<PlatformTerminal>> {
    TERM.lock().unwrap_or_else(|e| e.into_inner())
}

/// Open the terminal (once; stdin / stdout when they are terminals, else the controlling tty).
pub fn open() -> io::Result<()> {
    let mut t = term();
    if t.is_none() {
        *t = Some(PlatformTerminal::new()?);
    }
    Ok(())
}

/// Raw mode (opens the terminal first if needed).
pub fn enter_raw() -> io::Result<()> {
    open()?;
    match term().as_mut() {
        Some(t) => t.enter_raw_mode(),
        None => Ok(()),
    }
}

/// Back to the modes the terminal had when it was opened (handoff, exit).
pub fn leave_raw() {
    if let Some(t) = term().as_mut() {
        let _ = t.enter_cooked_mode();
    }
}

/// Give the terminal up for good (exit): cooked mode, and on Windows the console modes and code
/// pages as they were. An [`Events`] still alive keeps reading from its own handle.
pub fn close() {
    drop(term().take());
}

/// The window size as (columns, rows). Without an open terminal (the plain frontend), Unix opens
/// one just for the query; Windows asks the console directly, because closing a termina terminal
/// there flushes the console's unread input.
///
/// termina asks fd 1 for the size, and while the TUI runs `capture` points fd 1 at a pipe: then
/// the saved terminal fd is asked instead.
pub fn size() -> io::Result<(u16, u16)> {
    #[cfg(unix)]
    if let Some(fd) = crate::capture::tty_fd() {
        return fd_size(fd);
    }
    if let Some(t) = term().as_ref() {
        let ws = t.get_dimensions()?;
        return Ok((ws.cols, ws.rows));
    }
    #[cfg(windows)]
    {
        console_size()
    }
    #[cfg(not(windows))]
    {
        let ws = PlatformTerminal::new()?.get_dimensions()?;
        Ok((ws.cols, ws.rows))
    }
}

#[cfg(unix)]
fn fd_size(fd: i32) -> io::Result<(u16, u16)> {
    let mut ws = libc::winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: TIOCGWINSZ writes one winsize through a valid pointer
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if ws.ws_col == 0 || ws.ws_row == 0 {
        return Err(io::Error::other("the terminal reports a zero size"));
    }
    Ok((ws.ws_col, ws.ws_row))
}

/// termina's event source reads the new size from fd 1 on SIGWINCH; with fd 1 captured that
/// fails with ENOTTY although nothing is wrong with the input. That error is a resize.
fn is_capture_resize(e: &io::Error) -> bool {
    #[cfg(unix)]
    {
        e.raw_os_error() == Some(libc::ENOTTY) && crate::capture::tty_fd().is_some()
    }
    #[cfg(not(unix))]
    {
        let _ = e;
        false
    }
}

/// A resize event with the size asked from the terminal itself.
fn resize_event() -> Option<Event> {
    let (cols, rows) = size().ok()?;
    Some(Event::WindowResized(WindowSize { cols, rows, pixel_width: None, pixel_height: None }))
}

#[cfg(windows)]
fn console_size() -> io::Result<(u16, u16)> {
    use windows_sys::Win32::System::Console::{
        CONSOLE_SCREEN_BUFFER_INFO, GetConsoleScreenBufferInfo, GetStdHandle, STD_OUTPUT_HANDLE,
    };
    // SAFETY: the call fills a zeroed out-struct for the process's stdout handle
    let info = unsafe {
        let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
        if GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut info) == 0 {
            return Err(io::Error::last_os_error());
        }
        info
    };
    let w = info.srWindow;
    Ok(((w.Right - w.Left + 1) as u16, (w.Bottom - w.Top + 1) as u16))
}

/// What the reader thread and the stream share.
struct Shared {
    /// the task to wake when input arrives (the newest poll's waker)
    waker: Mutex<Option<Waker>>,
    /// a wait on the terminal is in flight on the reader thread
    waiting: AtomicBool,
    /// the stream was dropped: the reader thread ends
    shutdown: AtomicBool,
    /// the read that failed (EOF / EIO: the terminal is gone)
    error: Mutex<Option<io::Error>>,
    /// a resize termina could not measure (`is_capture_resize`)
    resized: AtomicBool,
}

impl Shared {
    fn wake(&self) {
        if let Some(w) = self.waker.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            w.wake_by_ref();
        }
    }
}

/// Terminal input events as an async stream: `None` never comes before an error does, and an
/// error (EOF / EIO) ends the stream.
pub struct Events {
    reader: EventReader,
    wake_reader: PlatformWaker,
    shared: Arc<Shared>,
    wait: mpsc::SyncSender<()>,
    done: bool,
}

/// The input stream of the open terminal.
pub fn events() -> io::Result<Events> {
    let reader = match term().as_ref() {
        Some(t) => t.event_reader(),
        None => return Err(io::Error::other("the terminal is not open")),
    };
    Events::new(reader)
}

impl Events {
    fn new(reader: EventReader) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            waker: Mutex::new(None),
            waiting: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            error: Mutex::new(None),
            resized: AtomicBool::new(false),
        });
        let (wait, requests) = mpsc::sync_channel::<()>(1);
        let (r, s) = (reader.clone(), shared.clone());
        std::thread::Builder::new().name("mare-input".into()).spawn(move || {
            // one wait per request: block until input is there (it stays queued in the reader
            // for the stream to take), the read failed, or the stream went away
            while requests.recv().is_ok() {
                loop {
                    match r.poll(None, |_| true) {
                        Ok(true) => break,
                        // woken (the stream was dropped) or interrupted
                        Ok(false) => {
                            if s.shutdown.load(Ordering::SeqCst) {
                                return;
                            }
                        }
                        Err(e) if is_capture_resize(&e) => {
                            s.resized.store(true, Ordering::SeqCst);
                            break;
                        }
                        Err(e) => {
                            *s.error.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
                            s.waiting.store(false, Ordering::SeqCst);
                            s.wake();
                            return;
                        }
                    }
                }
                s.waiting.store(false, Ordering::SeqCst);
                s.wake();
            }
        })?;
        Ok(Self { wake_reader: reader.waker(), reader, shared, wait, done: false })
    }

    /// The next event (`Err`: the terminal is gone; `None` after that).
    pub fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<io::Result<Event>>> {
        if self.done {
            return Poll::Ready(None);
        }
        {
            let mut w = self.shared.waker.lock().unwrap_or_else(|e| e.into_inner());
            if !w.as_ref().is_some_and(|w| w.will_wake(cx.waker())) {
                *w = Some(cx.waker().clone());
            }
        }
        if let Some(e) = self.shared.error.lock().unwrap_or_else(|e| e.into_inner()).take() {
            self.done = true;
            return Poll::Ready(Some(Err(e)));
        }
        if self.shared.resized.swap(false, Ordering::SeqCst)
            && let Some(ev) = resize_event()
        {
            return Poll::Ready(Some(Ok(ev)));
        }
        // what is already there (also reads what the terminal has sent without blocking); the
        // reader thread holds the reader while it waits, then this sees nothing and returns
        match self.reader.poll(Some(Duration::ZERO), |_| true) {
            Ok(true) => match self.reader.read(|_| true) {
                Ok(ev) => return Poll::Ready(Some(Ok(ev))),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.done = true;
                    return Poll::Ready(Some(Err(e)));
                }
            },
            Ok(false) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if is_capture_resize(&e) => {
                if let Some(ev) = resize_event() {
                    return Poll::Ready(Some(Ok(ev)));
                }
            }
            Err(e) => {
                self.done = true;
                return Poll::Ready(Some(Err(e)));
            }
        }
        if !self.shared.waiting.swap(true, Ordering::SeqCst) && self.wait.try_send(()).is_err() {
            self.shared.waiting.store(false, Ordering::SeqCst);
            // the reader thread is gone: it ended on an error, which is there now
            if let Some(e) = self.shared.error.lock().unwrap_or_else(|e| e.into_inner()).take() {
                self.done = true;
                return Poll::Ready(Some(Err(e)));
            }
        }
        Poll::Pending
    }

    /// The next event (`Err`: the terminal is gone; `None` after that).
    pub async fn next(&mut self) -> Option<io::Result<Event>> {
        std::future::poll_fn(|cx| self.poll_next(cx)).await
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        let _ = self.wake_reader.wake();
    }
}
