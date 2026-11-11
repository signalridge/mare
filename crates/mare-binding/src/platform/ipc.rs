//! Local IPC endpoints: Unix domain sockets, named pipes on Windows.

use std::io;

#[cfg(windows)]
use super::pipe;
use super::{Host, IpcBackend};

#[cfg(unix)]
impl IpcBackend for Host {
    type Stream = tokio::net::UnixStream;
    type Listener = tokio::net::UnixListener;
    async fn connect(path: &str) -> io::Result<Self::Stream> {
        tokio::net::UnixStream::connect(path).await
    }
    fn bind(path: &std::path::Path, mode: u32) -> io::Result<Self::Listener> {
        use std::os::unix::fs::PermissionsExt;
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        if path.exists() {
            if std::os::unix::net::UnixStream::connect(path).is_ok() {
                return Err(io::Error::new(io::ErrorKind::AddrInUse, format!("{}: already in use", path.display())));
            }
            std::fs::remove_file(path)?;
        }
        let l = tokio::net::UnixListener::bind(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
        Ok(l)
    }
    async fn accept(l: &Self::Listener) -> io::Result<Self::Stream> {
        l.accept().await.map(|(s, _)| s)
    }
}

#[cfg(windows)]
impl IpcBackend for Host {
    type Stream = pipe::PipeStream;
    type Listener = pipe::PipeListener;
    async fn connect(path: &str) -> io::Result<Self::Stream> {
        pipe::connect(path).await
    }
    fn bind(path: &std::path::Path, _mode: u32) -> io::Result<Self::Listener> {
        pipe::bind(path)
    }
    async fn accept(l: &Self::Listener) -> io::Result<Self::Stream> {
        pipe::accept(l).await
    }
}
