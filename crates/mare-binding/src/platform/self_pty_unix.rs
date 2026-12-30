//! A process that is its own terminal session: it opens a pseudo-terminal, runs on the slave as
//! its controlling terminal and keeps the master. Closing any other terminal can't hang it up.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

/// A terminal's size in cells and in pixels (0 = unknown).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PtySize {
    pub cols: u16,
    pub rows: u16,
    pub xpixel: u16,
    pub ypixel: u16,
}

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result == -1 { Err(io::Error::last_os_error()) } else { Ok(result) }
}

/// Start `cmd` as the leader of its own session with no terminal, and without the descriptors
/// this process inherited or left open: one that stayed open in a process that outlives this one
/// would keep the caller's shell or SSH connection waiting.
pub fn detach_child(cmd: &mut Command) {
    // SAFETY: setsid and `cloexec_inherited` are async-signal-safe and allocate nothing.
    unsafe {
        cmd.pre_exec(|| {
            check(libc::setsid())?;
            super::term::cloexec_inherited();
            Ok(())
        });
    }
}

/// Make a new pseudo-terminal this process's controlling terminal and its stdin, stdout and
/// stderr, and return the master. The process must be a session leader without a terminal
/// ([`detach_child`]).
pub fn adopt(size: PtySize) -> io::Result<File> {
    let (master, slave) = super::term::open_pty(size.cols, size.rows)?;
    resize(&master, size)?;
    // SAFETY: `slave` is an open terminal descriptor; 0, 1 and 2 are replaced with copies of it.
    unsafe {
        check(libc::ioctl(slave.as_raw_fd(), libc::TIOCSCTTY as _, 0))?;
        for fd in 0..=2 {
            check(libc::dup2(slave.as_raw_fd(), fd))?;
        }
    }
    Ok(master)
}

/// Set the terminal's size; the kernel sends SIGWINCH to its foreground group when it changed.
pub fn resize(master: &File, size: PtySize) -> io::Result<()> {
    let ws = libc::winsize { ws_row: size.rows, ws_col: size.cols, ws_xpixel: size.xpixel, ws_ypixel: size.ypixel };
    // SAFETY: TIOCSWINSZ reads one winsize through a valid pointer.
    check(unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ as _, &ws as *const libc::winsize) }).map(drop)
}

/// Send SIGWINCH to the terminal's foreground process group although the size is the same, so a
/// full-screen program draws itself again.
pub fn request_redraw(master: &File) -> io::Result<()> {
    // SAFETY: both calls take plain integers; the group belongs to this process's own terminal.
    unsafe {
        let group = check(libc::tcgetpgrp(master.as_raw_fd()))?;
        check(libc::killpg(group, libc::SIGWINCH)).map(drop)
    }
}

/// One descriptor to wait for in [`wait_ready`]: what is wanted, then what is possible.
#[derive(Clone, Copy, Debug)]
pub struct Ready {
    pub fd: RawFd,
    pub read: bool,
    pub write: bool,
}

/// Wait until one of `fds` can do what it asks for, or `timeout` passes (`None`: no limit). On
/// return `read` and `write` say what is possible now; end of file and errors count as readable
/// and writable, so the next call on the descriptor reports them.
pub fn wait_ready(fds: &mut [Ready], timeout: Option<std::time::Duration>) -> io::Result<()> {
    let result = wait_ready_once(fds, timeout);
    if let Err(e) = result {
        for fd in fds {
            (fd.read, fd.write) = (false, false);
        }
        // a signal: the caller's loop asks again
        return if e.kind() == io::ErrorKind::Interrupted { Ok(()) } else { Err(e) };
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn wait_ready_once(fds: &mut [Ready], timeout: Option<std::time::Duration>) -> io::Result<()> {
    let mut polled: Vec<libc::pollfd> = fds
        .iter()
        .map(|w| libc::pollfd {
            // a negative descriptor is skipped (a hangup is reported even when nothing is asked)
            fd: if w.read || w.write { w.fd } else { -1 },
            events: if w.read { libc::POLLIN } else { 0 } | if w.write { libc::POLLOUT } else { 0 },
            revents: 0,
        })
        .collect();
    let ms = timeout.map_or(-1, |t| t.as_millis().min(i32::MAX as u128) as libc::c_int);
    // SAFETY: `polled` holds `len` valid entries.
    check(unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, ms) })?;
    for (w, p) in fds.iter_mut().zip(&polled) {
        let ended = p.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0;
        w.read = w.read && (ended || p.revents & libc::POLLIN != 0);
        w.write = w.write && (ended || p.revents & libc::POLLOUT != 0);
    }
    Ok(())
}

/// macOS `poll(2)` does not support terminals.
#[cfg(target_os = "macos")]
fn wait_ready_once(fds: &mut [Ready], timeout: Option<std::time::Duration>) -> io::Result<()> {
    // SAFETY: the sets are zeroed before use and only hold descriptors below FD_SETSIZE.
    unsafe {
        let (mut readable, mut writable): (libc::fd_set, libc::fd_set) = (std::mem::zeroed(), std::mem::zeroed());
        let mut limit = 0;
        for w in fds.iter().filter(|w| w.read || w.write) {
            if w.fd as usize >= libc::FD_SETSIZE {
                return Err(io::Error::other("too many open files to wait for"));
            }
            if w.read {
                libc::FD_SET(w.fd, &mut readable);
            }
            if w.write {
                libc::FD_SET(w.fd, &mut writable);
            }
            limit = limit.max(w.fd + 1);
        }
        let mut tv = timeout.map(|t| libc::timeval {
            tv_sec: t.as_secs().min(i32::MAX as u64) as libc::time_t,
            tv_usec: t.subsec_micros() as libc::suseconds_t,
        });
        let tv = tv.as_mut().map_or(std::ptr::null_mut(), |t| t as *mut libc::timeval);
        check(libc::select(limit, &mut readable, &mut writable, std::ptr::null_mut(), tv))?;
        for w in fds.iter_mut() {
            w.read = w.read && libc::FD_ISSET(w.fd, &readable);
            w.write = w.write && libc::FD_ISSET(w.fd, &writable);
        }
    }
    Ok(())
}
