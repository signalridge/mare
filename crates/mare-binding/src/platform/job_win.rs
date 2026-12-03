//! Windows Job Objects: children start suspended and run only once inside their job.

use std::collections::HashMap;
use std::io;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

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

#[derive(Debug)]
pub(crate) struct JobHandle {
    handle: Mutex<Option<isize>>,
    dead: AtomicBool,
}

// SAFETY: Windows Job Object handles are process-wide kernel objects usable from any thread;
// handle ownership and closing are synchronized by `handle`.
unsafe impl Send for JobHandle {}
unsafe impl Sync for JobHandle {}

impl JobHandle {
    fn new(raw: HANDLE) -> Self {
        Self { handle: Mutex::new(Some(raw as isize)), dead: AtomicBool::new(false) }
    }

    #[cfg(test)]
    fn raw(&self) -> Option<isize> {
        *self.handle.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    fn take_raw(&self) -> Option<isize> {
        self.dead.store(true, Ordering::Release);
        self.handle.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    pub(crate) fn is_alive(&self) -> bool {
        use windows_sys::Win32::System::JobObjects::{
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation, QueryInformationJobObject,
        };
        if self.dead.load(Ordering::Acquire) {
            return false;
        }
        let mut g = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        let Some(j) = *g else {
            self.dead.store(true, Ordering::Release);
            return false;
        };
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
                *g = None;
                self.dead.store(true, Ordering::Release);
                CloseHandle(j as HANDLE);
                return false;
            }
            true
        }
    }

    pub(crate) fn terminate(&self) -> io::Result<()> {
        if self.dead.load(Ordering::Acquire) {
            return Ok(());
        }
        let g = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        let Some(j) = *g else {
            return Ok(());
        };
        unsafe { if TerminateJobObject(j as HANDLE, 1) == 0 { Err(last()) } else { Ok(()) } }
    }
}

impl Drop for JobHandle {
    fn drop(&mut self) {
        if let Some(j) = self.handle.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
            unsafe { CloseHandle(j as HANDLE) };
        }
    }
}

/// pid → job handle. Jobs are created with KILL_ON_JOB_CLOSE, so when mare exits — however it
/// exits — the OS closes the handles and every tree still running goes with them.
static JOBS: Mutex<Option<HashMap<u32, Arc<JobHandle>>>> = Mutex::new(None);

fn last() -> io::Error {
    io::Error::last_os_error()
}

/// Resume every thread of a process started with CREATE_SUSPENDED (tokio's `Child` doesn't
/// hand out the main-thread handle `CreateProcessW` returned). Fails immediately if opening
/// or resuming any thread of `pid` fails, or if no thread was resumed.
fn resume(pid: u32) -> io::Result<()> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snap as isize == -1 {
            return Err(last());
        }
        let mut e: THREADENTRY32 = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut ok = Thread32First(snap, &mut e) != 0;
        let mut resumed = 0usize;
        let mut resume_err: Option<io::Error> = None;
        while ok {
            if e.th32OwnerProcessID == pid {
                let t = OpenThread(THREAD_SUSPEND_RESUME, 0, e.th32ThreadID);
                if t.is_null() {
                    resume_err = Some(last());
                    break;
                }
                let prev = ResumeThread(t);
                let step_err = (prev == u32::MAX).then(last);
                CloseHandle(t);
                if let Some(err) = step_err {
                    resume_err = Some(err);
                    break;
                }
                resumed += 1;
            }
            ok = Thread32Next(snap, &mut e) != 0;
        }
        CloseHandle(snap);
        if let Some(err) = resume_err {
            return Err(io::Error::new(err.kind(), format!("resuming the new process: {err}")));
        }
        if resumed == 0 {
            return Err(io::Error::other("could not resume the new process"));
        }
        Ok(())
    }
}

pub(crate) fn job_handle(pid: u32) -> Option<Arc<JobHandle>> {
    JOBS.lock().unwrap().as_ref().and_then(|m| m.get(&pid).cloned())
}

/// Tests: the job handle of `pid`.
#[cfg(test)]
pub fn job_of(pid: u32) -> Option<isize> {
    job_handle(pid).and_then(|j| j.raw())
}

/// Tests: take the job handle of `pid` out of the registry (the caller closes it).
#[cfg(test)]
pub fn take_job(pid: u32) -> Option<isize> {
    JOBS.lock().unwrap().as_mut().and_then(|m| m.remove(&pid)).and_then(|j| j.take_raw())
}

/// Tests: make Job setup fail (the error path can't be provoked from outside).
#[cfg(test)]
pub static FAIL_JOB_SETUP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Tests: make post-job `ResumeThread` fail to exercise rollback and termination.
#[cfg(test)]
pub static FAIL_RESUME: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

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

fn resume_fails_in_test() -> bool {
    #[cfg(test)]
    {
        FAIL_RESUME.load(std::sync::atomic::Ordering::Relaxed)
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// A process still suspended because it couldn't be put in its job: end it before it runs
/// a single instruction — never resume it unconfined (a Job setup failure is a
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

fn rollback_failed_adopt(pid: u32, process: HANDLE, job: &Arc<JobHandle>) {
    prune_if_same(pid, job);
    end_suspended(pid, process);
    let _ = job.terminate();
}

/// Put `process`, started with CREATE_SUSPENDED, into a new KILL_ON_JOB_CLOSE job and only
/// then resume it: through `main_thread` (the handle `CreateProcessW` returned, ConPTY
/// children of [`super::Terminal`]) or, without one, every thread of the process. Any
/// failure removes the `JOBS` entry and ends the process.
pub fn adopt(pid: u32, process: HANDLE, main_thread: Option<HANDLE>) -> io::Result<()> {
    let job_arc = unsafe {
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
        let job_arc = Arc::new(JobHandle::new(job));
        JOBS.lock().unwrap().get_or_insert_with(HashMap::new).insert(pid, Arc::clone(&job_arc));
        job_arc
    };
    // only now may the process run: anything it starts is already inside the job
    let resume_res = match main_thread {
        Some(t) => {
            if resume_fails_in_test() {
                Err(io::Error::other("injected resume failure"))
            } else if unsafe { ResumeThread(t) } == u32::MAX {
                let e = last();
                Err(io::Error::new(e.kind(), format!("resuming the new process: {e}")))
            } else {
                Ok(())
            }
        }
        None => {
            if resume_fails_in_test() {
                Err(io::Error::other("injected resume failure"))
            } else {
                resume(pid)
            }
        }
    };
    if let Err(err) = resume_res {
        rollback_failed_adopt(pid, process, &job_arc);
        return Err(err);
    }
    Ok(())
}

/// Remove `pid` from the registry only if it still maps to this exact [`JobHandle`].
pub(crate) fn prune_if_same(pid: u32, job: &Arc<JobHandle>) {
    let mut g = JOBS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(m) = g.as_mut()
        && m.get(&pid).is_some_and(|cur| Arc::ptr_eq(cur, job))
    {
        m.remove(&pid);
    }
}

/// Whether the job of `pid` still has active processes. `terminate` keeps the job handle until
/// the tree is gone (TerminateJobObject is asynchronous), so this can confirm the stop.
pub fn alive(pid: u32) -> bool {
    let Some(job) = job_handle(pid) else { return false };
    let alive = job.is_alive();
    if !alive {
        prune_if_same(pid, &job);
    }
    alive
}

/// End the whole tree via its bound Job Object. Once the Job Object is gone, never fall back to
/// opening an arbitrary process by stale numeric PID.
pub fn terminate(pid: u32) -> io::Result<()> {
    let Some(job) = job_handle(pid) else { return Ok(()) };
    job.terminate()
}
