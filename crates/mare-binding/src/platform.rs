//! Platform backends (SPEC §2.2): process management (spawn isolation + process-tree kill),
//! PTY, the OS sandbox probe and local IPC each sit behind a trait. Every `cfg(unix)` /
//! `cfg(windows)` split of the primitives lives here (plus the sandbox profiles in
//! [`crate::ossandbox`]); the Lua APIs are identical on every platform.
//!
//! - Unix: process groups + signals, Unix domain sockets, Unix PTYs.
//! - Windows: Job Objects (the whole tree dies with the job; children start suspended until they
//!   are inside it, after dsh `win32-process` / Codex `process.rs`), `CREATE_NO_WINDOW`, named
//!   pipes behind the same path-addressed IPC API, ConPTY via portable-pty. The OS sandbox has no
//!   Windows backend yet: confined levels fail with `SANDBOX_UNAVAILABLE` (never run unconfined).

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

/// Pseudo-terminals.
pub trait PtyBackend {
    fn system() -> Box<dyn portable_pty::PtySystem + Send>;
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
/// PTY backend of this build.
pub type Pty = Host;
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

    /// Resume every thread of a process started with CREATE_SUSPENDED.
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

    pub fn adopt(pid: u32, process: HANDLE) -> io::Result<()> {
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
        resume(pid)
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
        win::adopt(pid, h as windows_sys::Win32::Foundation::HANDLE)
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

// portable-pty covers both platforms (ConPTY on Windows)
impl PtyBackend for Host {
    fn system() -> Box<dyn portable_pty::PtySystem + Send> {
        portable_pty::native_pty_system()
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
