//! Windows named pipes behind the path-addressed IPC API.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};

pub enum PipeStream {
    Client(NamedPipeClient),
    Server(NamedPipeServer),
}

impl AsyncRead for PipeStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Client(c) => Pin::new(c).poll_read(cx, buf),
            Self::Server(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for PipeStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, b: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Client(c) => Pin::new(c).poll_write(cx, b),
            Self::Server(s) => Pin::new(s).poll_write(cx, b),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Client(c) => Pin::new(c).poll_flush(cx),
            Self::Server(s) => Pin::new(s).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Client(c) => Pin::new(c).poll_shutdown(cx),
            Self::Server(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

pub struct PipeListener {
    name: String,
    next: tokio::sync::Mutex<Option<NamedPipeServer>>,
    /// the marker file, exclusively locked while the listener lives: a second `bind` of the
    /// same path fails, and a crashed owner releases it automatically
    _marker: std::fs::File,
}

/// Owner-only access (the counterpart of mode 0600 on a socket file): full control for the
/// owner and SYSTEM, nobody else; remote clients are rejected.
fn create(name: &str, first: bool) -> io::Result<NamedPipeServer> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    let sddl: Vec<u16> = "D:P(A;;GA;;;OW)(A;;GA;;;SY)".encode_utf16().chain(std::iter::once(0)).collect();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let r = ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(name, &mut sa as *mut _ as *mut core::ffi::c_void);
        LocalFree(sd as _);
        r
    }
}

pub async fn connect(path: &str) -> io::Result<PipeStream> {
    let name = super::pipe_name(std::path::Path::new(path));
    let mut tries = 0;
    loop {
        match ClientOptions::new().open(&name) {
            Ok(c) => return Ok(PipeStream::Client(c)),
            // all instances busy: the server creates the next one right after accepting
            Err(e) if e.raw_os_error() == Some(231) && tries < 50 => {
                tries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

pub fn bind(path: &std::path::Path) -> io::Result<PipeListener> {
    let name = super::pipe_name(path);
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let in_use = || io::Error::new(io::ErrorKind::AddrInUse, format!("{}: already in use", path.display()));
    // liveness: the owner holds a lock on the marker file (probing with a client would steal
    // the listening instance); first_pipe_instance below is a second line of defence
    let mut marker = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
    if marker.try_lock().is_err() {
        return Err(in_use());
    }
    let server = create(&name, true).map_err(|e| if e.raw_os_error() == Some(5) { in_use() } else { e })?;
    // marker file: endpoints are discovered and cleaned up by path, like socket files
    {
        use std::io::Write;
        marker.set_len(0)?;
        marker.write_all(name.as_bytes())?;
    }
    Ok(PipeListener { name, next: tokio::sync::Mutex::new(Some(server)), _marker: marker })
}

pub async fn accept(l: &PipeListener) -> io::Result<PipeStream> {
    let mut g = l.next.lock().await;
    loop {
        let server = match g.take() {
            Some(s) => s,
            None => create(&l.name, false)?,
        };
        match server.connect().await {
            Ok(()) => {
                // the next client gets a fresh instance
                *g = Some(create(&l.name, false)?);
                return Ok(PipeStream::Server(server));
            }
            // a client connected and left before we accepted it (e.g. a liveness probe):
            // ERROR_NO_DATA / ERROR_BROKEN_PIPE — drop that instance and keep listening
            Err(e) if matches!(e.raw_os_error(), Some(232 | 109)) => {
                *g = Some(create(&l.name, false)?);
            }
            Err(e) => return Err(e),
        }
    }
}
