//! Platform backends (SPEC §2.2): process management (spawn isolation + process-tree kill),
//! PTY, the OS sandbox probe and local IPC each sit behind a trait. Every `cfg(unix)` /
//! `cfg(windows)` split of the primitives lives here (plus the sandbox profiles in
//! [`crate::ossandbox`]); the Lua APIs are identical on every platform.
//!
//! - Unix: process groups + signals, Unix domain sockets, Unix PTYs ([`Terminal`]: openpty +
//!   `std::process::Command` with a pre-exec hook, after Codex `utils/pty`).
//! - Windows: Job Objects (the whole tree dies with the job; children start suspended until they
//!   are inside it, after dsh `win32-process` / Codex `process.rs`), `CREATE_NO_WINDOW`, named
//!   pipes behind the same path-addressed IPC API, ConPTY processes created by mare itself
//!   ([`Terminal`], after Codex `utils/pty/src/win`) so they too start suspended inside a job.

use std::future::Future;
use std::io;

use tokio::io::{AsyncRead, AsyncWrite};

/// Error text for a capability a platform backend doesn't provide yet.
pub fn not_implemented(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, format!("{what} is not implemented on Windows yet"))
}

/// Portable signal names (mapped per platform).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    Term,
    Kill,
    Int,
    Hup,
    Quit,
}

impl Signal {
    pub fn parse(s: &str) -> Self {
        match s.trim_start_matches("SIG").to_ascii_uppercase().as_str() {
            "KILL" => Self::Kill,
            "INT" => Self::Int,
            "HUP" => Self::Hup,
            "QUIT" => Self::Quit,
            _ => Self::Term,
        }
    }
}

/// Spawning and stopping whole process trees.
pub trait ProcessBackend {
    /// Make the child the root of its own group (Unix process group / Windows job), so the whole
    /// tree it starts can be signalled at once.
    fn isolate(cmd: &mut tokio::process::Command);
    /// Called right after spawning a command prepared with [`ProcessBackend::isolate`] (Windows:
    /// put it into its job, then let it run).
    fn adopt(child: &tokio::process::Child) -> io::Result<()>;
    /// Signal the tree rooted at `pid` (bash children included).
    fn signal_tree(pid: u32, sig: Signal) -> io::Result<()>;
    /// Whether any process of the tree started as `pid` is still alive (process group / job).
    fn tree_alive(pid: u32) -> bool;
    /// Run `f` when the process exits normally (last-chance cleanup of live trees).
    fn at_exit(f: extern "C" fn());
    /// The signal that ended a process, if any.
    fn exit_signal(status: &std::process::ExitStatus) -> Option<i32>;
}

/// A connected local IPC stream (Unix domain socket; a named pipe on Windows later).
pub trait IpcStream: AsyncRead + AsyncWrite + Send + Unpin + 'static {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> IpcStream for T {}

/// Local IPC endpoints addressed by a filesystem path.
pub trait IpcBackend {
    type Stream: IpcStream;
    type Listener: 'static;
    fn connect(path: &str) -> impl Future<Output = io::Result<Self::Stream>>;
    /// Bind `path` with file mode `mode`; a stale endpoint is replaced, a live one refused.
    fn bind(path: &std::path::Path, mode: u32) -> io::Result<Self::Listener>;
    fn accept(l: &Self::Listener) -> impl Future<Output = io::Result<Self::Stream>>;
}

/// OS sandbox backends (SPEC §5.9): which mechanism can confine processes here.
pub trait SandboxBackend {
    fn probe() -> crate::ossandbox::Backend;
}

/// The platform this build runs on.
pub struct Host;

/// Process backend of this build.
pub type Process = Host;
/// IPC backend of this build.
pub type Ipc = Host;
/// Sandbox backend of this build.
pub type Sandbox = Host;

#[cfg(unix)]
impl SandboxBackend for Host {
    fn probe() -> crate::ossandbox::Backend {
        crate::ossandbox::probe_unix()
    }
}

/// Windows: the enhanced tier ([`crate::winsandbox_user`]: sandbox accounts, deny-read ACLs,
/// WFP) when `mare sandbox setup` installed it *and* its self-test passes in this process;
/// else the restricted-token + ACL default tier ([`crate::winsandbox`]) when the current token
/// can be restricted (it needs a logon SID); otherwise confined levels fail with
/// `SANDBOX_UNAVAILABLE` instead of running unconfined.
#[cfg(windows)]
impl SandboxBackend for Host {
    fn probe() -> crate::ossandbox::Backend {
        if crate::winsandbox::win::probe() {
            if matches!(crate::winsandbox_user::gate(), crate::winsandbox_user::Gate::Full(_)) {
                return crate::ossandbox::Backend::WinUser;
            }
            crate::ossandbox::Backend::WinAcl
        } else {
            crate::ossandbox::Backend::None
        }
    }
}

// ---- Unix --------------------------------------------------------------------------------------

#[cfg(unix)]
impl ProcessBackend for Host {
    fn isolate(cmd: &mut tokio::process::Command) {
        // own session (falls back to a process group when already a session leader), and on Linux
        // the parent-death signal — Codex utils/pty/src/process_group.rs (Apache-2.0)
        #[cfg(target_os = "linux")]
        let parent = unsafe { libc::getpid() };
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() == -1 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() != Some(libc::EPERM) || libc::setpgid(0, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                }
                #[cfg(target_os = "linux")]
                {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    // the parent died between fork and here: the signal would never come
                    if libc::getppid() != parent {
                        libc::raise(libc::SIGTERM);
                    }
                }
                Ok(())
            });
        }
    }
    fn adopt(_child: &tokio::process::Child) -> io::Result<()> {
        Ok(())
    }
    fn signal_tree(pid: u32, sig: Signal) -> io::Result<()> {
        let s = match sig {
            Signal::Term => libc::SIGTERM,
            Signal::Kill => libc::SIGKILL,
            Signal::Int => libc::SIGINT,
            Signal::Hup => libc::SIGHUP,
            Signal::Quit => libc::SIGQUIT,
        };
        if unsafe { libc::kill(-(pid as i32), s) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }
    fn tree_alive(pid: u32) -> bool {
        // signal 0 probes the group; EPERM still means a member exists
        let ok = unsafe { libc::kill(-(pid as i32), 0) } == 0;
        ok || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    fn at_exit(f: extern "C" fn()) {
        unsafe {
            libc::atexit(f);
        }
    }
    fn exit_signal(status: &std::process::ExitStatus) -> Option<i32> {
        std::os::unix::process::ExitStatusExt::signal(status)
    }
}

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

// ---- Windows ----------------------------------------------------------------------------------

#[cfg(windows)]
mod win {
    use std::collections::HashMap;
    use std::io;
    use std::sync::Mutex;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
        TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, OpenThread, PROCESS_TERMINATE, ResumeThread, THREAD_SUSPEND_RESUME, TerminateProcess,
    };

    /// pid → job handle (as isize: HANDLE is a raw pointer). Jobs are created with
    /// KILL_ON_JOB_CLOSE, so when mare exits — however it exits — the OS closes the handles and
    /// every tree still running goes with them.
    static JOBS: Mutex<Option<HashMap<u32, isize>>> = Mutex::new(None);

    fn last() -> io::Error {
        io::Error::last_os_error()
    }

    /// Resume every thread of a process started with CREATE_SUSPENDED (tokio's `Child` doesn't
    /// hand out the main-thread handle `CreateProcessW` returned).
    fn resume(pid: u32) -> io::Result<()> {
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snap as isize == -1 {
                return Err(last());
            }
            let mut e: THREADENTRY32 = std::mem::zeroed();
            e.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            let mut ok = Thread32First(snap, &mut e) != 0;
            let mut resumed = 0;
            while ok {
                if e.th32OwnerProcessID == pid {
                    let t = OpenThread(THREAD_SUSPEND_RESUME, 0, e.th32ThreadID);
                    if !t.is_null() {
                        ResumeThread(t);
                        CloseHandle(t);
                        resumed += 1;
                    }
                }
                ok = Thread32Next(snap, &mut e) != 0;
            }
            CloseHandle(snap);
            if resumed == 0 { Err(io::Error::other("could not resume the new process")) } else { Ok(()) }
        }
    }

    /// Tests: the job handle of `pid`.
    #[cfg(test)]
    pub fn job_of(pid: u32) -> Option<isize> {
        JOBS.lock().unwrap().as_ref().and_then(|m| m.get(&pid).copied())
    }

    /// Tests: take the job handle of `pid` out of the registry (the caller closes it).
    #[cfg(test)]
    pub fn take_job(pid: u32) -> Option<isize> {
        JOBS.lock().unwrap().as_mut().and_then(|m| m.remove(&pid))
    }

    /// Tests: make Job setup fail (the error path can't be provoked from outside).
    #[cfg(test)]
    pub static FAIL_JOB_SETUP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    fn job_setup_fails_in_test() -> bool {
        #[cfg(test)]
        {
            FAIL_JOB_SETUP.load(std::sync::atomic::Ordering::Relaxed)
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    /// A process still suspended because it couldn't be put in its job: end it before it runs
    /// a single instruction — never resume it unconfined (SPEC §8.1: a Job setup failure is a
    /// start failure, nothing escapes into the background).
    fn end_suspended(pid: u32, process: HANDLE) {
        unsafe {
            if TerminateProcess(process, 1) == 0 {
                let p = OpenProcess(PROCESS_TERMINATE, 0, pid);
                if !p.is_null() {
                    TerminateProcess(p, 1);
                    CloseHandle(p);
                }
            }
        }
    }

    /// Put `process`, started with CREATE_SUSPENDED, into a new KILL_ON_JOB_CLOSE job and only
    /// then resume it: through `main_thread` (the handle `CreateProcessW` returned, ConPTY
    /// children of [`super::Terminal`]) or, without one, every thread of the process. Any
    /// failure ends the process.
    pub fn adopt(pid: u32, process: HANDLE, main_thread: Option<HANDLE>) -> io::Result<()> {
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                let e = last();
                end_suspended(pid, process);
                return Err(io::Error::new(e.kind(), format!("creating the Job Object: {e}")));
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // without KILL_ON_JOB_CLOSE the tree would outlive mare: a failure is a spawn failure
            if SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) == 0
                || job_setup_fails_in_test()
            {
                let e = last();
                CloseHandle(job);
                // the new process is still suspended: end it rather than let it run unconfined
                end_suspended(pid, process);
                return Err(io::Error::new(e.kind(), format!("setting up the Job Object: {e}")));
            }
            if AssignProcessToJobObject(job, process) == 0 {
                let e = last();
                CloseHandle(job);
                end_suspended(pid, process);
                return Err(io::Error::new(e.kind(), format!("assigning the process to its Job Object: {e}")));
            }
            JOBS.lock().unwrap().get_or_insert_with(HashMap::new).insert(pid, job as isize);
        }
        // only now may the process run: anything it starts is already inside the job
        match main_thread {
            Some(t) => {
                if unsafe { ResumeThread(t) } == u32::MAX {
                    let e = last();
                    end_suspended(pid, process);
                    return Err(io::Error::new(e.kind(), format!("resuming the new process: {e}")));
                }
                Ok(())
            }
            None => resume(pid),
        }
    }

    /// Whether the job of `pid` still has active processes. `terminate` keeps the job handle until
    /// the tree is gone (TerminateJobObject is asynchronous), so this can confirm the stop.
    pub fn alive(pid: u32) -> bool {
        use windows_sys::Win32::System::JobObjects::{
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation, QueryInformationJobObject,
        };
        let job = JOBS.lock().unwrap().as_ref().and_then(|m| m.get(&pid).copied());
        let Some(j) = job else { return false };
        unsafe {
            let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
            let ok = QueryInformationJobObject(
                j as HANDLE,
                JobObjectBasicAccountingInformation,
                &mut info as *mut _ as *mut core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            );
            if ok == 0 {
                return true; // can't tell: don't claim it stopped
            }
            if info.ActiveProcesses == 0 {
                if let Some(h) = JOBS.lock().unwrap().as_mut().and_then(|m| m.remove(&pid)) {
                    CloseHandle(h as HANDLE);
                }
                return false;
            }
            true
        }
    }

    /// End the whole tree. Without a job (not started through `spawn`), the root only. The job
    /// handle is kept (until [`alive`] sees it empty) so the stop can be confirmed.
    pub fn terminate(pid: u32) -> io::Result<()> {
        let job = JOBS.lock().unwrap().as_ref().and_then(|m| m.get(&pid).copied());
        unsafe {
            match job {
                Some(j) => {
                    if TerminateJobObject(j as HANDLE, 1) == 0 {
                        Err(last())
                    } else {
                        Ok(())
                    }
                }
                None => {
                    let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
                    if h.is_null() {
                        return Err(last());
                    }
                    let r = TerminateProcess(h, 1);
                    CloseHandle(h);
                    if r == 0 { Err(last()) } else { Ok(()) }
                }
            }
        }
    }
}

#[cfg(windows)]
impl ProcessBackend for Host {
    fn isolate(cmd: &mut tokio::process::Command) {
        use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED};
        // no console window per child (pi's windowsHide); suspended until it is inside its job
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED);
    }
    fn adopt(child: &tokio::process::Child) -> io::Result<()> {
        let (Some(pid), Some(h)) = (child.id(), child.raw_handle()) else { return Ok(()) };
        win::adopt(pid, h as windows_sys::Win32::Foundation::HANDLE, None)
    }
    fn signal_tree(pid: u32, _sig: Signal) -> io::Result<()> {
        // console control events can't reach CREATE_NO_WINDOW children: every stop request ends
        // the job (the tree), like SIGKILL on the process group
        win::terminate(pid)
    }
    fn tree_alive(pid: u32) -> bool {
        win::alive(pid)
    }
    fn at_exit(_f: extern "C" fn()) {
        // nothing to do: KILL_ON_JOB_CLOSE ends live trees when mare's handles close at exit
    }
    fn exit_signal(_status: &std::process::ExitStatus) -> Option<i32> {
        None
    }
}

/// Named pipe for a path-addressed endpoint: the same path always maps to the same pipe, and a
/// marker file at the path keeps "exists / remove on close" semantics of a socket file.
pub fn pipe_name(path: &std::path::Path) -> String {
    use sha2::Digest;
    let norm = path.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    let h = sha2::Sha256::digest(norm.as_bytes());
    let hex: String = h.iter().take(12).map(|b| format!("{b:02x}")).collect();
    format!(r"\\.\pipe\mare-{hex}")
}

#[cfg(windows)]
pub mod pipe {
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

// ---- helpers used by the primitives ------------------------------------------------------------

/// Spawn a command prepared by [`crate::proc::build`] (which applied
/// [`ProcessBackend::isolate`]) and adopt it into its process group / job. Every isolated spawn
/// must go through here: on Windows the child starts suspended until adopted.
pub fn spawn(cmd: &mut tokio::process::Command) -> io::Result<tokio::process::Child> {
    let child = cmd.spawn()?;
    if let Err(e) = <Process as ProcessBackend>::adopt(&child) {
        // a child we can't contain must not keep running unattended
        if let Some(pid) = child.id() {
            let _ = <Process as ProcessBackend>::signal_tree(pid, Signal::Kill);
        }
        return Err(e);
    }
    Ok(child)
}

// ---- pseudo-terminals ---------------------------------------------------------------------------

/// A program running on a pseudo-terminal that mare created and started itself (SPEC §2.2 /
/// §8.1), so the child is contained from its first instruction:
/// - Unix: openpty (both ends close-on-exec) and `std::process::Command` with a pre-exec hook —
///   new session with the slave as controlling terminal, signal dispositions and mask reset, on
///   Linux `PR_SET_PDEATHSIG(SIGKILL)` plus the parent-alive re-check — after Codex
///   `utils/pty/src/pty.rs` (`spawn_process_preserving_fds`) / `process_group.rs`;
/// - Windows: `CreatePseudoConsole` + `CreateProcessW` with `CREATE_SUSPENDED`, put in a
///   KILL_ON_JOB_CLOSE Job Object, then resumed through the main-thread handle — after Codex
///   `utils/pty/src/win` (`psuedocon.rs`, `procthreadattr.rs`, `job.rs`). No grandchild can
///   start outside the job.
///
/// The child leads its own process group (Unix session / Windows job), so [`signal_tree`] and
/// [`tree_alive`] act on the whole tree.
pub struct Terminal {
    imp: term::Imp,
}

/// What a [`Terminal`] runs: the full environment is given (nothing inherited).
pub struct TerminalCommand<'a> {
    pub prog: &'a str,
    pub args: &'a [String],
    pub cwd: &'a str,
    pub env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    pub cols: u16,
    pub rows: u16,
}

/// A step run in a [`Terminal`]'s child right before exec ([`Terminal::spawn_restricted`]).
#[cfg(unix)]
pub type PreExec = Box<dyn FnMut() -> io::Result<()> + Send + Sync>;

/// A [`Terminal`]'s output (read on a blocking thread).
pub type TerminalReader = Box<dyn io::Read + Send>;
/// A [`Terminal`]'s input (written on a blocking thread).
pub type TerminalWriter = Box<dyn io::Write + Send>;

impl Terminal {
    /// Start the program; returns the terminal plus its output reader and input writer.
    pub fn spawn(c: TerminalCommand<'_>) -> io::Result<(Self, TerminalReader, TerminalWriter)> {
        #[cfg(unix)]
        let (imp, r, w) = term::Imp::spawn(c, None)?;
        #[cfg(windows)]
        let (imp, r, w) = term::Imp::spawn(c)?;
        Ok((Self { imp }, r, w))
    }
    /// [`Terminal::spawn`], with `restrict` run in the child as the last step before exec (after
    /// the session, signal and descriptor setup): a sandbox's Landlock ruleset / seccomp filter,
    /// exactly where `mare.proc` installs them. It must be async-signal-safe.
    #[cfg(unix)]
    pub fn spawn_restricted(
        c: TerminalCommand<'_>,
        restrict: PreExec,
    ) -> io::Result<(Self, TerminalReader, TerminalWriter)> {
        let (imp, r, w) = term::Imp::spawn(c, Some(restrict))?;
        Ok((Self { imp }, r, w))
    }
    pub fn pid(&self) -> u32 {
        self.imp.pid()
    }
    /// Exit code once the program ended (a signal counts as 1, as portable-pty reported it).
    pub fn try_wait(&mut self) -> io::Result<Option<u32>> {
        self.imp.try_wait()
    }
    /// End the root process (the caller ends the tree with [`signal_tree`]); fine if it already exited.
    pub fn kill(&mut self) -> io::Result<()> {
        self.imp.kill()
    }
    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        self.imp.resize(cols, rows)
    }
}

/// The master side, for polling it (the TUI e2e tests wait on it with a timeout so they can
/// close every master fd and produce a real hangup).
#[cfg(unix)]
impl std::os::fd::AsRawFd for Terminal {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.imp.master.as_raw_fd()
    }
}

#[cfg(unix)]
mod term {
    use std::fs::File;
    use std::io::{self, Write};
    use std::os::fd::{AsRawFd, FromRawFd, RawFd};
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    pub struct Imp {
        pub(super) master: File,
        child: Child,
    }

    fn winsize(cols: u16, rows: u16) -> libc::winsize {
        libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 }
    }

    fn set_winsize(fd: RawFd, cols: u16, rows: u16) -> io::Result<()> {
        let ws = winsize(cols, rows);
        if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ as _, &ws as *const libc::winsize) } == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Linux: master and slave opened close-on-exec atomically, so no process spawned
    /// concurrently by another thread can inherit them (a held master keeps the terminal open:
    /// the child never sees the hangup).
    #[cfg(target_os = "linux")]
    fn open_pty(cols: u16, rows: u16) -> io::Result<(File, File)> {
        let last = io::Error::last_os_error;
        unsafe {
            let m = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
            if m < 0 {
                return Err(last());
            }
            let master = File::from_raw_fd(m);
            if libc::grantpt(m) != 0 || libc::unlockpt(m) != 0 {
                return Err(last());
            }
            let mut name = [0 as libc::c_char; 256];
            let r = libc::ptsname_r(m, name.as_mut_ptr(), name.len());
            if r != 0 {
                return Err(io::Error::from_raw_os_error(r));
            }
            let s = libc::open(name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
            if s < 0 {
                return Err(last());
            }
            let slave = File::from_raw_fd(s);
            set_winsize(m, cols, rows)?;
            Ok((master, slave))
        }
    }

    /// Elsewhere openpty, then close-on-exec on both ends right away (Codex `open_unix_pty`).
    #[cfg(not(target_os = "linux"))]
    fn open_pty(cols: u16, rows: u16) -> io::Result<(File, File)> {
        let (mut m, mut s): (libc::c_int, libc::c_int) = (-1, -1);
        let mut ws = winsize(cols, rows);
        let r = unsafe {
            libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::addr_of_mut!(ws))
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        let (master, slave) = unsafe { (File::from_raw_fd(m), File::from_raw_fd(s)) };
        for fd in [m, s] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == -1 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok((master, slave))
    }

    /// In the child before exec: descriptors above stderr that someone opened without
    /// close-on-exec get it now, so the program inherits only its terminal. Marking (rather than
    /// closing, as portable-pty did) keeps std's exec-error pipe working. Linux: one
    /// async-signal-safe `close_range(CLOSE_RANGE_CLOEXEC)` (5.11+); else (and as the fallback)
    /// the `/dev/fd` walk Codex `close_inherited_fds_except` / portable-pty do.
    fn cloexec_inherited() {
        #[cfg(target_os = "linux")]
        {
            const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;
            if unsafe {
                libc::syscall(libc::SYS_close_range, 3 as libc::c_uint, libc::c_uint::MAX, CLOSE_RANGE_CLOEXEC)
            } == 0
            {
                return;
            }
        }
        if let Ok(dir) = std::fs::read_dir("/dev/fd") {
            let fds: Vec<RawFd> =
                dir.filter_map(|e| e.ok()?.file_name().into_string().ok()?.parse().ok()).filter(|fd| *fd > 2).collect();
            for fd in fds {
                unsafe {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags != -1 && flags & libc::FD_CLOEXEC == 0 {
                        libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                    }
                }
            }
        }
    }

    /// The input side: when the terminal goes away, a newline + the EOF character first, so a
    /// program reading the terminal sees end of input (what portable-pty's writer did on drop).
    struct Writer(File);

    impl Write for Writer {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.write(b)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }

    impl Drop for Writer {
        fn drop(&mut self) {
            let mut t: libc::termios = unsafe { std::mem::zeroed() };
            if unsafe { libc::tcgetattr(self.0.as_raw_fd(), &mut t) } == 0 {
                let eof = t.c_cc[libc::VEOF];
                if eof != 0 {
                    let _ = self.0.write_all(&[b'\n', eof]);
                }
            }
        }
    }

    impl Imp {
        pub fn spawn(
            c: super::TerminalCommand<'_>,
            mut restrict: Option<super::PreExec>,
        ) -> io::Result<(Self, super::TerminalReader, super::TerminalWriter)> {
            let (master, slave) = open_pty(c.cols, c.rows)?;
            let mut cmd = Command::new(c.prog);
            cmd.args(c.args)
                .current_dir(c.cwd)
                .env_clear()
                .envs(c.env)
                // the same terminal on all three streams (dup'd close-on-exec; dup2 in the child)
                .stdin(Stdio::from(slave.try_clone()?))
                .stdout(Stdio::from(slave.try_clone()?))
                .stderr(Stdio::from(slave));
            #[cfg(target_os = "linux")]
            let parent = unsafe { libc::getpid() };
            unsafe {
                cmd.pre_exec(move || {
                    // Linux: the terminal's program dies with mare however mare dies (SIGKILL
                    // included: atexit never runs, and only the master's hangup would remain —
                    // which a program ignoring SIGHUP survives)
                    #[cfg(target_os = "linux")]
                    {
                        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                            return Err(io::Error::last_os_error());
                        }
                        // mare died between fork and here: the signal would never come
                        if libc::getppid() != parent {
                            libc::_exit(1);
                        }
                    }
                    // dispositions mare ignores (SIGPIPE, job-control signals in the TUI) would
                    // survive exec; handlers don't, but reset everything catchable anyway
                    for sig in 1..32 {
                        if sig != libc::SIGKILL && sig != libc::SIGSTOP {
                            libc::signal(sig, libc::SIG_DFL);
                        }
                    }
                    let empty: libc::sigset_t = std::mem::zeroed();
                    libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
                    // own session, and the slave (stdin by now) as its controlling terminal:
                    // job control, Ctrl+C from the input, SIGWINCH on resize
                    if libc::setsid() == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    cloexec_inherited();
                    // the sandbox's own restrictions come last: nothing above needs what they forbid
                    if let Some(r) = restrict.as_mut() {
                        r()?;
                    }
                    Ok(())
                });
            }
            let child = cmd.spawn()?;
            // the slave copies were moved into `cmd`: drop it so only the child holds the slave
            drop(cmd);
            let reader = master.try_clone()?;
            let writer = Writer(master.try_clone()?);
            Ok((Self { master, child }, Box::new(reader), Box::new(writer)))
        }
        pub fn pid(&self) -> u32 {
            self.child.id()
        }
        pub fn try_wait(&mut self) -> io::Result<Option<u32>> {
            Ok(self.child.try_wait()?.map(|s| s.code().map(|c| c as u32).unwrap_or(1)))
        }
        pub fn kill(&mut self) -> io::Result<()> {
            match self.child.kill() {
                Ok(()) => Ok(()),
                Err(_) if matches!(self.child.try_wait(), Ok(Some(_))) => Ok(()),
                Err(e) => Err(e),
            }
        }
        pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
            set_winsize(self.master.as_raw_fd(), cols, rows)
        }
    }
}

#[cfg(windows)]
mod term {
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Console::{
        COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole,
    };
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Threading::{
        CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
        EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, InitializeProcThreadAttributeList,
        LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTF_USESTDHANDLES,
        STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
    };

    /// Codex `psuedocon.rs`: the console's size quirk flag (no win32-input-mode).
    const PSEUDOCONSOLE_RESIZE_QUIRK: u32 = 0x2;

    pub struct Imp {
        hpc: HPCON,
        process: HANDLE,
        pid: u32,
    }

    // the handles are owned by this value alone and usable from any thread
    unsafe impl Send for Imp {}

    impl Drop for Imp {
        fn drop(&mut self) {
            unsafe {
                ClosePseudoConsole(self.hpc);
                CloseHandle(self.process);
            }
        }
    }

    fn coord(cols: u16, rows: u16) -> COORD {
        COORD { X: cols.clamp(1, i16::MAX as u16) as i16, Y: rows.clamp(1, i16::MAX as u16) as i16 }
    }

    fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
        s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
    }

    fn os_err(what: &str) -> io::Error {
        let e = io::Error::last_os_error();
        io::Error::new(e.kind(), format!("{what}: {e}"))
    }

    type Env = [(OsString, OsString)];

    fn env_get<'a>(env: &'a Env, key: &str) -> Option<&'a OsStr> {
        env.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_os_str())
    }

    /// The program as `CreateProcessW` should start it, looked up on the *child's* `PATH` with
    /// its `PATHEXT` (what portable-pty's CommandBuilder / Codex `search_path` do); unchanged
    /// when it has a directory part or nothing matches.
    pub(super) fn search_path(prog: &str, env: &Env) -> String {
        let p = std::path::Path::new(prog);
        if p.components().count() > 1 || p.is_absolute() {
            return prog.to_string();
        }
        let exts: Vec<String> = env_get(env, "PATHEXT")
            .map(|e| e.to_string_lossy().into_owned())
            .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .filter(|e| !e.is_empty())
            .map(str::to_string)
            .collect();
        let has_ext = p.extension().is_some();
        for dir in std::env::split_paths(env_get(env, "PATH").unwrap_or_default()) {
            if has_ext && dir.join(prog).is_file() {
                return dir.join(prog).to_string_lossy().into_owned();
            }
            for ext in &exts {
                let cand = dir.join(format!("{prog}{ext}"));
                if cand.is_file() {
                    return cand.to_string_lossy().into_owned();
                }
            }
        }
        prog.to_string()
    }

    /// `CREATE_UNICODE_ENVIRONMENT` block: `k=v\0…\0`, names case-insensitively unique (the
    /// last one wins) and sorted, as Windows expects.
    pub(super) fn env_block(env: &Env) -> Vec<u16> {
        let mut vars: Vec<&(OsString, OsString)> = vec![];
        for kv in env {
            vars.retain(|(k, _)| !k.eq_ignore_ascii_case(&kv.0));
            vars.push(kv);
        }
        vars.sort_by_key(|(k, _)| k.to_string_lossy().to_uppercase());
        let mut block: Vec<u16> = vec![];
        for (k, v) in vars {
            block.extend(k.encode_wide());
            block.push(b'=' as u16);
            block.extend(v.encode_wide());
            block.push(0);
        }
        if block.is_empty() {
            block.push(0);
        }
        block.push(0);
        block
    }

    impl Imp {
        pub fn spawn(
            c: super::TerminalCommand<'_>,
        ) -> io::Result<(Self, super::TerminalReader, super::TerminalWriter)> {
            let argv: Vec<String> =
                std::iter::once(search_path(c.prog, &c.env)).chain(c.args.iter().cloned()).collect();
            let mut cmdline = wide(crate::winsandbox::argv_to_command_line(&argv));
            let cwd = wide(c.cwd);
            let mut env = env_block(&c.env);
            unsafe {
                // pipes: terminal input (we write, the console reads) and output (the reverse)
                let null = std::ptr::null_mut();
                let (mut in_rd, mut in_wr, mut out_rd, mut out_wr): (HANDLE, HANDLE, HANDLE, HANDLE) =
                    (null, null, null, null);
                if CreatePipe(&mut in_rd, &mut in_wr, std::ptr::null(), 0) == 0 {
                    return Err(os_err("CreatePipe (terminal input)"));
                }
                let input = File::from_raw_handle(in_wr as _);
                if CreatePipe(&mut out_rd, &mut out_wr, std::ptr::null(), 0) == 0 {
                    CloseHandle(in_rd);
                    return Err(os_err("CreatePipe (terminal output)"));
                }
                let output = File::from_raw_handle(out_rd as _);
                let mut hpc: HPCON = 0;
                let hr =
                    CreatePseudoConsole(coord(c.cols, c.rows), in_rd, out_wr, PSEUDOCONSOLE_RESIZE_QUIRK, &mut hpc);
                // the console holds its own references now
                CloseHandle(in_rd);
                CloseHandle(out_wr);
                if hr < 0 {
                    return Err(io::Error::other(format!("CreatePseudoConsole failed: HRESULT {hr:#x}")));
                }
                // from here on dropping `this` closes the console (and the process once set)
                let mut this = Self { hpc, process: null, pid: 0 };
                // the attribute list carrying the pseudoconsole (Codex `procthreadattr.rs`)
                let mut size = 0usize;
                InitializeProcThreadAttributeList(null, 1, 0, &mut size);
                // usize-aligned storage for the opaque list
                let mut attr_buf = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
                let attrs = attr_buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
                if InitializeProcThreadAttributeList(attrs, 1, 0, &mut size) == 0 {
                    return Err(os_err("InitializeProcThreadAttributeList"));
                }
                if UpdateProcThreadAttribute(
                    attrs,
                    0,
                    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                    hpc as *const core::ffi::c_void,
                    std::mem::size_of::<HPCON>(),
                    null,
                    std::ptr::null(),
                ) == 0
                {
                    let e = os_err("UpdateProcThreadAttribute(PSEUDOCONSOLE)");
                    DeleteProcThreadAttributeList(attrs);
                    return Err(e);
                }
                let mut si: STARTUPINFOEXW = std::mem::zeroed();
                si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
                // no inherited stdio: the console is the pseudoconsole (Codex `psuedocon.rs`)
                si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
                si.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
                si.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
                si.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
                si.lpAttributeList = attrs;
                let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
                // suspended: it runs only once it is inside its job (no grandchild escapes)
                let ok = CreateProcessW(
                    std::ptr::null(),
                    cmdline.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
                    env.as_mut_ptr() as *const core::ffi::c_void,
                    cwd.as_ptr(),
                    &si.StartupInfo,
                    &mut pi,
                );
                DeleteProcThreadAttributeList(attrs);
                if ok == 0 {
                    return Err(os_err(&format!("starting {:?} on a ConPTY (CreateProcessW)", argv[0])));
                }
                this.process = pi.hProcess;
                this.pid = pi.dwProcessId;
                let adopted = super::win::adopt(pi.dwProcessId, pi.hProcess, Some(pi.hThread));
                CloseHandle(pi.hThread);
                adopted?; // on failure the process was ended before it ran
                Ok((this, Box::new(output), Box::new(input)))
            }
        }
        pub fn pid(&self) -> u32 {
            self.pid
        }
        pub fn try_wait(&mut self) -> io::Result<Option<u32>> {
            unsafe {
                if WaitForSingleObject(self.process, 0) != WAIT_OBJECT_0 {
                    return Ok(None);
                }
                let mut code = 1u32;
                if GetExitCodeProcess(self.process, &mut code) == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Some(code))
            }
        }
        pub fn kill(&mut self) -> io::Result<()> {
            if unsafe { TerminateProcess(self.process, 1) } == 0 {
                let e = io::Error::last_os_error();
                // a process already on its way out (the job was just terminated: that is
                // asynchronous) refuses TerminateProcess with ERROR_ACCESS_DENIED; give the
                // exit a moment to land before calling it a failure
                if unsafe { WaitForSingleObject(self.process, 2000) } != WAIT_OBJECT_0 {
                    return Err(e);
                }
            }
            Ok(())
        }
        pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
            let hr = unsafe { ResizePseudoConsole(self.hpc, coord(cols, rows)) };
            if hr < 0 { Err(io::Error::other(format!("ResizePseudoConsole failed: HRESULT {hr:#x}"))) } else { Ok(()) }
        }
    }
}

/// A native desktop notification, for terminals that can't show OSC notifications (SPEC §6.8 /
/// §2.2: Windows legacy conhost, or a terminal other than Windows Terminal). Shown from a
/// background thread; returns false where unsupported (non-Windows: terminals handle OSC 9/777/99).
pub fn notify_native(title: &str, body: &str) -> bool {
    #[cfg(windows)]
    {
        win_notify::show(title, body)
    }
    #[cfg(not(windows))]
    {
        let _ = (title, body);
        false
    }
}

/// Windows notification-area balloon (rendered as a toast on Windows 10/11): a message-only
/// window owns a temporary tray icon for a few seconds. No AUMID / shortcut registration needed,
/// which a WinRT toast from an unpackaged console app would require.
#[cfg(windows)]
mod win_notify {
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_INFO, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, HWND_MESSAGE, IDI_INFORMATION, LoadIconW,
    };

    fn fill<const N: usize>(dst: &mut [u16; N], s: &str) {
        for (i, c) in s.encode_utf16().take(N - 1).enumerate() {
            dst[i] = c;
        }
    }

    pub fn show(title: &str, body: &str) -> bool {
        let (title, body) = (title.to_string(), body.to_string());
        std::thread::Builder::new()
            .name("mare-notify".into())
            .spawn(move || unsafe {
                let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
                let hwnd = CreateWindowExW(
                    0,
                    class.as_ptr(),
                    std::ptr::null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                );
                if hwnd.is_null() {
                    return;
                }
                let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
                nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                nid.hWnd = hwnd;
                nid.uID = 1;
                nid.uFlags = NIF_INFO | NIF_ICON | NIF_TIP;
                nid.hIcon = LoadIconW(std::ptr::null_mut(), IDI_INFORMATION);
                nid.dwInfoFlags = NIIF_INFO;
                fill(&mut nid.szTip, &title);
                fill(&mut nid.szInfoTitle, &title);
                fill(&mut nid.szInfo, &body);
                if Shell_NotifyIconW(NIM_ADD, &nid) != 0 {
                    std::thread::sleep(std::time::Duration::from_secs(6));
                    Shell_NotifyIconW(NIM_DELETE, &nid);
                }
                DestroyWindow(hwnd);
            })
            .is_ok()
    }
}

/// Signal the tree rooted at `pid`; errors (already gone, unsupported) are ignored.
pub fn signal_tree(pid: Option<u32>, sig: Signal) {
    if let Some(pid) = pid {
        let _ = <Process as ProcessBackend>::signal_tree(pid, sig);
    }
}

/// Whether the tree started as `pid` still has live processes.
pub fn tree_alive(pid: Option<u32>) -> bool {
    pid.is_some_and(<Process as ProcessBackend>::tree_alive)
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn job_object_kills_the_tree() {
        // the child starts a grandchild that outlives it unless the job takes the whole tree
        let mut cmd = tokio::process::Command::new("cmd");
        cmd.args(["/c", "ping -n 30 127.0.0.1 >NUL"]);
        <Process as ProcessBackend>::isolate(&mut cmd);
        let mut child = spawn(&mut cmd).expect("spawn");
        let pid = child.id().unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        <Process as ProcessBackend>::signal_tree(pid, Signal::Kill).expect("terminate job");
        let st = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await;
        assert!(st.is_ok(), "the job's root did not exit after TerminateJobObject");
    }

    /// A Job that can't be set up fails the spawn, and the suspended process never runs
    /// (SPEC §8.1; dsh win32-process): no output file appears.
    #[tokio::test]
    async fn a_job_setup_failure_fails_the_spawn_without_running_the_process() {
        let marker = std::env::temp_dir().join(format!("mare-job-fail-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let mut cmd = tokio::process::Command::new("cmd");
        cmd.args(["/c", &format!("echo ran> \"{}\"", marker.display())]);
        <Process as ProcessBackend>::isolate(&mut cmd);
        win::FAIL_JOB_SETUP.store(true, std::sync::atomic::Ordering::Relaxed);
        let r = spawn(&mut cmd);
        win::FAIL_JOB_SETUP.store(false, std::sync::atomic::Ordering::Relaxed);
        let Err(err) = r else { panic!("the spawn must fail") };
        assert!(err.to_string().contains("Job Object"), "{err}");
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!marker.exists(), "the process ran although it was never put in its job");
    }

    fn conpty(prog: &str, args: &[&str]) -> (Terminal, TerminalReader, TerminalWriter) {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let cwd = std::env::temp_dir().to_string_lossy().into_owned();
        Terminal::spawn(TerminalCommand {
            prog,
            args: &args,
            cwd: &cwd,
            env: std::env::vars_os().collect(),
            cols: 80,
            rows: 24,
        })
        .expect("spawn on a ConPTY")
    }

    fn wait_until(mut f: impl FnMut() -> bool) -> bool {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !f() {
            if std::time::Instant::now() >= end {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        true
    }

    /// The ConPTY child mare creates itself starts suspended inside its KILL_ON_JOB_CLOSE job
    /// (SPEC §2.2 / §8.1): it and its grandchild (`ping` under `cmd`) are job members from the
    /// start, and closing the job — what happens when mare exits, however it exits — ends both.
    #[test]
    fn conpty_child_runs_inside_its_job_and_dies_when_the_job_closes() {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::System::JobObjects::{
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation, QueryInformationJobObject,
        };
        let (mut t, mut r, _w) = conpty("cmd", &["/c", "ping -n 30 127.0.0.1 >NUL"]);
        // drain the console's output so it never blocks on a full pipe
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while matches!(std::io::Read::read(&mut r, &mut buf), Ok(n) if n > 0) {}
        });
        let pid = t.pid();
        assert!(tree_alive(Some(pid)), "the ConPTY child must be inside its Job Object");
        let job = win::job_of(pid).expect("a job for the ConPTY child");
        let active = || unsafe {
            let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
            QueryInformationJobObject(
                job as HANDLE,
                JobObjectBasicAccountingInformation,
                &mut info as *mut _ as *mut core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            );
            info.ActiveProcesses
        };
        assert!(wait_until(|| active() >= 2), "cmd and its ping should both be in the job");
        // close the job's last handle, as the OS does when mare exits
        unsafe { CloseHandle(win::take_job(pid).expect("job handle") as HANDLE) };
        assert!(wait_until(|| matches!(t.try_wait(), Ok(Some(_)))), "the child outlived its job");
    }

    /// Input, output, resize, exit code and kill keep working on the ConPTY mare creates.
    #[test]
    fn conpty_terminal_echoes_resizes_and_reports_exit() {
        let (mut t, mut r, mut w) = conpty("cmd", &["/q", "/k"]);
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = std::io::Read::read(&mut r, &mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        std::io::Write::write_all(&mut w, b"echo mare-conpty-ok\r\n").unwrap();
        let mut out = String::new();
        assert!(
            wait_until(|| {
                while let Ok(b) = rx.try_recv() {
                    out.push_str(&String::from_utf8_lossy(&b));
                }
                out.contains("mare-conpty-ok")
            }),
            "{out:?}"
        );
        t.resize(100, 30).expect("resize");
        std::io::Write::write_all(&mut w, b"exit 7\r\n").unwrap();
        assert!(wait_until(|| matches!(t.try_wait(), Ok(Some(_)))));
        assert_eq!(t.try_wait().unwrap(), Some(7));
        t.kill().expect("killing an exited child is fine");
    }

    #[test]
    fn conpty_env_block_and_path_search() {
        let env: Vec<(std::ffi::OsString, std::ffi::OsString)> =
            vec![("b".into(), "1".into()), ("A".into(), "2".into()), ("B".into(), "3".into())];
        let block = String::from_utf16(&term::env_block(&env)).unwrap();
        assert_eq!(block, "A=2\0B=3\0\0", "sorted, case-insensitively unique, last wins");
        let sys = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let env = vec![
            ("PATH".into(), std::path::Path::new(&sys).join("System32").into_os_string()),
            ("PATHEXT".into(), ".COM;.EXE".into()),
        ];
        assert!(term::search_path("cmd", &env).to_ascii_lowercase().ends_with(r"\system32\cmd.exe"));
        assert_eq!(term::search_path(r"C:\x\y.exe", &env), r"C:\x\y.exe");
        assert_eq!(term::search_path("mare-no-such-program", &env), "mare-no-such-program");
    }

    #[tokio::test]
    async fn named_pipe_roundtrip() {
        let dir = std::env::temp_dir().join(format!("mare-pipe-test-{}", std::process::id()));
        let path = dir.join("peer.sock");
        let l = <Ipc as IpcBackend>::bind(&path, 0o600).expect("bind");
        assert!(path.exists(), "marker file");
        assert!(<Ipc as IpcBackend>::bind(&path, 0o600).is_err(), "a live endpoint is refused");
        let server = tokio::spawn(async move {
            let s = <Ipc as IpcBackend>::accept(&l).await.unwrap();
            let (r, mut w) = tokio::io::split(s);
            let mut line = String::new();
            BufReader::new(r).read_line(&mut line).await.unwrap();
            w.write_all(format!("echo:{line}").as_bytes()).await.unwrap();
            w.flush().await.unwrap();
        });
        let c = <Ipc as IpcBackend>::connect(path.to_str().unwrap()).await.expect("connect");
        let (r, mut w) = tokio::io::split(c);
        w.write_all(b"hi\n").await.unwrap();
        let mut line = String::new();
        BufReader::new(r).read_line(&mut line).await.unwrap();
        assert_eq!(line, "echo:hi\n");
        server.await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn pipe_names_are_stable_and_case_insensitive() {
        let a = super::pipe_name(std::path::Path::new(r"C:\Users\Me\.local\state\mare\peers\1.sock"));
        let b = super::pipe_name(std::path::Path::new("c:/users/me/.local/state/mare/peers/1.sock"));
        assert_eq!(a, b);
        assert!(a.starts_with(r"\\.\pipe\mare-"), "{a}");
        assert_ne!(a, super::pipe_name(std::path::Path::new(r"C:\other.sock")));
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    use super::*;

    fn path_env() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        vec![("PATH".into(), std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()))]
    }

    fn sh(script: &str) -> (Terminal, std::sync::mpsc::Receiver<Vec<u8>>) {
        let args = ["-c".to_string(), script.to_string()];
        let cwd = std::env::temp_dir().to_string_lossy().into_owned();
        let (t, mut r, _w) = Terminal::spawn(TerminalCommand {
            prog: "sh",
            args: &args,
            cwd: &cwd,
            env: path_env(),
            cols: 80,
            rows: 24,
        })
        .expect("spawn");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = r.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        (t, rx)
    }

    fn output_until(rx: &std::sync::mpsc::Receiver<Vec<u8>>, needle: &str) -> String {
        let end = Instant::now() + Duration::from_secs(10);
        let mut out = String::new();
        while !out.contains(needle) && Instant::now() < end {
            if let Ok(b) = rx.recv_timeout(Duration::from_millis(100)) {
                out.push_str(&String::from_utf8_lossy(&b));
            }
        }
        out
    }

    /// The child leads its own session with the slave as its controlling terminal (`/dev/tty`
    /// opens, the terminal's foreground group is the child's), and inherits nothing but the
    /// terminal: neither the master nor a descriptor someone opened without close-on-exec.
    #[test]
    fn terminal_child_has_its_own_session_and_controlling_tty_and_inherits_only_it() {
        let stray = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
        assert!(stray > 2);
        let (mut t, rx) = sh("exec 3</dev/tty && echo CTTY-OK; sleep 30");
        let master = t.imp.master.as_raw_fd();
        let out = output_until(&rx, "CTTY-OK");
        assert!(out.contains("CTTY-OK"), "no controlling terminal: {out:?}");
        let pid = t.pid() as libc::pid_t;
        assert_eq!(unsafe { libc::getsid(pid) }, pid, "the child must lead its own session");
        assert_eq!(unsafe { libc::tcgetpgrp(master) }, pid, "the child's group owns the terminal");
        assert_ne!(unsafe { libc::fcntl(master, libc::F_GETFD) } & libc::FD_CLOEXEC, 0, "master must be CLOEXEC");
        signal_tree(Some(t.pid()), Signal::Kill);
        t.kill().unwrap();

        let script =
            format!("for fd in {stray} {master}; do if [ -e /dev/fd/$fd ]; then echo LEAK:$fd; fi; done; echo CHECKED");
        let (mut t, rx) = sh(&script);
        let out = output_until(&rx, "CHECKED");
        assert!(out.contains("CHECKED") && !out.contains("LEAK"), "{out:?}");
        let _ = t.kill();
        unsafe { libc::close(stray) };
    }

    /// Exit codes, resize and kill keep working on the terminal mare starts itself.
    #[test]
    fn terminal_reports_exit_resizes_and_kills() {
        let (mut t, rx) = sh("stty size; exit 7");
        let out = output_until(&rx, "24 80");
        assert!(out.contains("24 80"), "{out:?}");
        let end = Instant::now() + Duration::from_secs(10);
        while t.try_wait().unwrap().is_none() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(t.try_wait().unwrap(), Some(7));

        let (mut t, rx) = sh("trap 'stty size; echo RESIZED' WINCH; echo READY; while :; do sleep 0.05; done");
        assert!(output_until(&rx, "READY").contains("READY"));
        t.resize(100, 30).unwrap();
        let out = output_until(&rx, "RESIZED");
        assert!(out.contains("30 100"), "{out:?}");
        t.kill().unwrap();
        signal_tree(Some(t.pid()), Signal::Kill);
        let end = Instant::now() + Duration::from_secs(10);
        while t.try_wait().unwrap().is_none() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(t.try_wait().unwrap().is_some(), "kill must end the child");
        t.kill().expect("killing an exited child is fine");
    }

    #[cfg(target_os = "linux")]
    fn gone(pid: libc::pid_t) -> bool {
        if unsafe { libc::kill(pid, 0) } != 0 {
            return true;
        }
        // an orphan nobody reaped yet is dead too
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| s.rsplit_once(") ").map(|(_, rest)| rest.starts_with('Z')))
            .unwrap_or(false)
    }

    /// Linux (SPEC §8.1): `kill -9` of the process owning the terminal ends the terminal's
    /// tree without mare's help. The child ignores SIGHUP, so only PR_SET_PDEATHSIG can end it;
    /// its background grandchild goes with the session's hangup when the leader dies. The owner
    /// is this test binary re-run as a helper (it holds the terminal, then gets SIGKILL).
    #[cfg(target_os = "linux")]
    #[test]
    fn terminal_tree_dies_with_its_killed_owner() {
        const NAME: &str = "platform::unix_tests::terminal_tree_dies_with_its_killed_owner";
        if let Some(dir) = std::env::var_os("MARE_PTY_OWNER_DIR") {
            let dir = std::path::PathBuf::from(dir);
            let gc = dir.join("grandchild");
            let script = format!("sleep 300 & echo $! > '{}'; trap '' HUP; exec sleep 300", gc.display());
            let (t, _rx) = sh(&script);
            std::fs::write(dir.join("child.tmp"), t.pid().to_string()).unwrap();
            std::fs::rename(dir.join("child.tmp"), dir.join("child")).unwrap();
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        let d = tempfile::tempdir().unwrap();
        let mut owner = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env("MARE_PTY_OWNER_DIR", d.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let read_pid = |name: &str| -> Option<libc::pid_t> {
            std::fs::read_to_string(d.path().join(name)).ok()?.trim().parse().ok()
        };
        let end = Instant::now() + Duration::from_secs(20);
        while (read_pid("child").is_none() || read_pid("grandchild").is_none()) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        let (child, grandchild) =
            (read_pid("child").expect("helper child"), read_pid("grandchild").expect("grandchild"));
        assert!(!gone(child) && !gone(grandchild), "the tree must be running before the owner dies");
        owner.kill().unwrap(); // SIGKILL: no atexit, no Drop
        owner.wait().unwrap();
        let end = Instant::now() + Duration::from_secs(10);
        while !(gone(child) && gone(grandchild)) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        let alive: Vec<_> = [child, grandchild].into_iter().filter(|p| !gone(*p)).collect();
        for p in &alive {
            unsafe { libc::kill(*p, libc::SIGKILL) };
        }
        assert!(alive.is_empty(), "outlived their killed owner: {alive:?} (child {child}, grandchild {grandchild})");
    }
}
