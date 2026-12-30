//! The worker's end of one attach connection.

use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use mare_binding::platform::self_pty::{Ready, wait_ready};

use super::frame::Decoder;

const CHUNK: usize = 16 * 1024;

/// The user id of the process at the other end.
pub(super) fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
        let mut len = size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: SO_PEERCRED fills one `ucred` of the given size.
        let result = unsafe {
            libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len)
        };
        if result == 0 { Ok(cred.uid) } else { Err(io::Error::last_os_error()) }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let (mut uid, mut gid) = (0, 0);
        // SAFETY: getpeereid writes both ids through valid pointers.
        let result = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
        if result == 0 { Ok(uid) } else { Err(io::Error::last_os_error()) }
    }
}

/// One connection: a relay, or a process that has not said `hello` yet.
pub(super) struct Connection {
    pub(super) stream: UnixStream,
    pub(super) frames: Decoder,
    /// frames not written yet
    pub(super) out: Vec<u8>,
}

impl Connection {
    pub(super) fn new(stream: UnixStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self { stream, frames: Decoder::default(), out: Vec::new() })
    }

    /// Read what is there. `false`: the other end is gone.
    pub(super) fn read(&mut self) -> bool {
        let mut buf = [0u8; CHUNK];
        match self.stream.read(&mut buf) {
            Ok(0) => false,
            Ok(n) => {
                self.frames.feed(&buf[..n]);
                true
            }
            Err(e) => is_retry(&e),
        }
    }

    /// Write as much as the other end takes now. `false`: it is gone.
    pub(super) fn write(&mut self) -> bool {
        match self.stream.write(&self.out) {
            Ok(n) => {
                self.out.drain(..n);
                true
            }
            Err(e) => is_retry(&e),
        }
    }

    /// Write everything, for at most `within`.
    pub(super) fn flush(&mut self, within: Duration) {
        let deadline = Instant::now() + within;
        while !self.out.is_empty() && self.write() && !self.out.is_empty() {
            let left = deadline.saturating_duration_since(Instant::now());
            let mut fds = [Ready { fd: self.stream.as_raw_fd(), read: false, write: true }];
            if left.is_zero() || wait_ready(&mut fds, Some(left)).is_err() {
                return;
            }
        }
    }
}

pub(super) fn is_retry(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Admission compares this with the worker's own user ([`crate::peer::admit_uid`]).
    #[test]
    fn a_connection_carries_the_user_id_of_the_other_process() {
        let (ours, _theirs) = UnixStream::pair().unwrap();
        // SAFETY: geteuid has no preconditions.
        assert_eq!(peer_uid(&ours).unwrap(), unsafe { libc::geteuid() });
    }
}
