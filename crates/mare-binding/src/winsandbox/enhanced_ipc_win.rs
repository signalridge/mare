//! Account-runner transport adapted from Codex elevated/runner_client.rs, runner_pipe.rs and ipc_framed.rs
//! @5548c95d66e29aeb994a982db8a378d9453694b0; modified for mare stdio and job ownership.
//! Copyright 2025 OpenAI. Apache-2.0; see licenses/Codex-Apache-2.0.txt.

use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Console::{STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle};
use windows_sys::Win32::System::IO::CancelSynchronousIo;
use windows_sys::Win32::System::Pipes::*;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, WaitForSingleObject};

use super::{last, wide};
use crate::winsandbox::RunnerArgs;
use crate::winsandbox::runner_ipc::{SpawnRequest, VERSION, read_frame, write_frame};

const TIMEOUT: Duration = Duration::from_secs(15);
const PREFIX: &str = r"\\.\pipe\mare-runner-";

fn file(handle: HANDLE) -> Result<File, String> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        Err(last("opening runner pipe"))
    } else {
        Ok(unsafe { File::from_raw_handle(handle.cast()) })
    }
}

fn duplicate(handle: HANDLE) -> Result<File, String> {
    let mut copied = std::ptr::null_mut();
    if unsafe {
        DuplicateHandle(GetCurrentProcess(), handle, GetCurrentProcess(), &mut copied, 0, 0, DUPLICATE_SAME_ACCESS)
    } == 0
    {
        return Err(last("DuplicateHandle(runner stdio)"));
    }
    file(copied)
}

/// Validate and own every relay endpoint before account creation or SpawnRequest delivery.
pub(super) fn prepare_stdio(handles: [HANDLE; 3]) -> Result<[File; 3], String> {
    let mut files = Vec::new();
    for handle in handles {
        let file = duplicate(handle)?;
        if unsafe { GetFileType(file.as_raw_handle().cast()) } == FILE_TYPE_UNKNOWN {
            return Err("runner stdio is not a file, pipe, or console stream".into());
        }
        files.push(file);
    }
    Ok(files.try_into().unwrap())
}

pub(super) fn eof_input() -> Result<File, String> {
    let (read, write) = anonymous_pipe()?;
    drop(write);
    Ok(read)
}

fn io(error: std::io::Error) -> String {
    format!("runner IPC: {error}")
}

/// A nonce ties the two local pipe names to one invocation; process IDs authenticate peers.
fn pipe_names() -> [String; 2] {
    let base = format!("{PREFIX}{}-{:032x}", unsafe { GetCurrentProcessId() }, rand::random::<u128>());
    [format!("{base}-in"), format!("{base}-out")]
}

fn validate_names(names: &[String]) -> Result<u32, String> {
    if names.len() != 2 {
        return Err("runner IPC requires two pipe names".into());
    }
    let stem = names[0].strip_suffix("-in").ok_or("bad runner input pipe")?;
    if names[1] != format!("{stem}-out") {
        return Err("runner IPC pipe pair mismatch".into());
    }
    let suffix = stem.strip_prefix(PREFIX).ok_or("bad runner pipe prefix")?;
    let (pid, nonce) = suffix.split_once('-').ok_or("bad runner pipe identity")?;
    if nonce.len() != 32 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("bad runner pipe nonce".into());
    }
    pid.parse().map_err(|_| "bad runner server PID".into())
}

pub(super) struct Server {
    names: [String; 2],
    input: File,
    output: File,
}

impl Server {
    pub fn new(account_sid: &str) -> Result<Self, String> {
        let names = pipe_names();
        // Codex runner_pipe.rs:55: only the chosen sandbox account may connect.
        // The creating server retains its own handles; no extra user/SYSTEM ACE is needed.
        let sddl = wide(format!("D:P(A;;GA;;;{account_sid})"));
        let mut descriptor = std::ptr::null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(last("runner pipe security descriptor"));
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let make = |name: &str, access| {
            file(unsafe {
                CreateNamedPipeW(
                    wide(name).as_ptr(),
                    access | FILE_FLAG_FIRST_PIPE_INSTANCE,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    65536,
                    65536,
                    0,
                    &attributes,
                )
            })
        };
        let input = make(&names[0], PIPE_ACCESS_OUTBOUND);
        let output =
            if input.is_ok() { make(&names[1], PIPE_ACCESS_INBOUND) } else { Err("input pipe creation failed".into()) };
        unsafe { LocalFree(descriptor) };
        Ok(Self { names, input: input?, output: output? })
    }

    pub fn args(&self) -> Vec<String> {
        vec![
            crate::winsandbox::RUNNER_ARG.into(),
            "--pipe-in".into(),
            self.names[0].clone(),
            "--pipe-out".into(),
            self.names[1].clone(),
        ]
    }

    fn connect(pipe: &File, pid: u32, process: HANDLE) -> Result<(), String> {
        // Like Codex, use a cancellable synchronous connect. Keep pipe ownership in the
        // worker so timeout cleanup can never race a borrowed/reused HANDLE.
        let pipe = pipe.try_clone().map_err(io)?;
        let worker = std::thread::Builder::new()
            .name("mare-runner-connect".into())
            .spawn(move || {
                let connected = unsafe { ConnectNamedPipe(pipe.as_raw_handle().cast(), std::ptr::null_mut()) } != 0;
                let error = unsafe { GetLastError() };
                if !connected && error != ERROR_PIPE_CONNECTED {
                    return Err(format!("runner pipe connect failed: {error}"));
                }
                let mut actual = 0;
                if unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle().cast(), &mut actual) } == 0
                    || actual != pid
                {
                    return Err("runner pipe client PID mismatch".into());
                }
                Ok(())
            })
            .map_err(io)?;
        let deadline = Instant::now() + TIMEOUT;
        let failure = loop {
            if worker.is_finished() {
                return worker.join().map_err(|_| "runner connect worker panicked")?;
            }
            if unsafe { WaitForSingleObject(process, 0) } == WAIT_OBJECT_0 {
                break "account runner exited before pipe connection";
            }
            if Instant::now() >= deadline {
                break "timed out connecting account runner";
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        // Retry cancellation across the race before ConnectNamedPipe starts, with a bounded
        // cleanup deadline. A detached worker still owns its File; runner process exit closes
        // it, and the caller closes the job/terminates the account process on this error.
        let cancel_deadline = Instant::now() + Duration::from_secs(1);
        while !worker.is_finished() && Instant::now() < cancel_deadline {
            unsafe { CancelSynchronousIo(worker.as_raw_handle().cast()) };
            std::thread::sleep(Duration::from_millis(1));
        }
        if worker.is_finished() {
            let _ = worker.join();
        }
        Err(failure.into())
    }

    pub fn relay(mut self, pid: u32, process: HANDLE, args: &[String], stdio: [File; 3]) -> Result<i32, String> {
        Self::connect(&self.input, pid, process)?;
        Self::connect(&self.output, pid, process)?;
        let request = SpawnRequest {
            version: VERSION,
            args: args.to_vec(),
            env: std::env::vars_os().map(|(k, v)| (k.encode_wide().collect(), v.encode_wide().collect())).collect(),
        };
        let payload = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
        write_frame(&mut self.input, 0, &payload).map_err(io)?;
        let [mut stdin, mut stdout, mut stderr] = stdio;
        let input = std::thread::spawn(move || {
            let _ = std::io::copy(&mut stdin, &mut self.input);
        });
        let result = (|| {
            loop {
                let (kind, data) = read_frame(&mut self.output).map_err(io)?;
                match kind {
                    1 => stdout.write_all(&data).map_err(io)?,
                    2 => stderr.write_all(&data).map_err(io)?,
                    3 if data.len() == 4 => return Ok(i32::from_le_bytes(data.try_into().unwrap())),
                    4 => return Err(String::from_utf8_lossy(&data).into_owned()),
                    _ => return Err("invalid runner response frame".into()),
                }
            }
        })();
        // Cancel the specific synchronous stdio operation, including a race into its next read.
        // The job owner remains alive until this worker and all runner handles are closed.
        let cancel_deadline = Instant::now() + Duration::from_secs(1);
        while !input.is_finished() && Instant::now() < cancel_deadline {
            unsafe { CancelSynchronousIo(input.as_raw_handle().cast()) };
            std::thread::sleep(Duration::from_millis(1));
        }
        if !input.is_finished() {
            // The worker owns its handles. Do not wait forever or close handles under a
            // pending operation; the outer runner exits after returning this startup error.
            return Err("timed out cancelling runner stdin relay".into());
        }
        let _ = input.join();
        result
    }
}

fn client_pipe(name: &str, access: u32, expected_pid: u32) -> Result<File, String> {
    let pipe = file(unsafe {
        CreateFileW(wide(name).as_ptr(), access, 0, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut())
    })?;
    let mut actual = 0;
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle().cast(), &mut actual) } == 0 || actual != expected_pid {
        return Err("runner pipe server PID mismatch".into());
    }
    Ok(pipe)
}

fn anonymous_pipe() -> Result<(File, File), String> {
    let (mut read, mut write) = (std::ptr::null_mut(), std::ptr::null_mut());
    if unsafe { CreatePipe(&mut read, &mut write, std::ptr::null(), 0) } == 0 {
        return Err(last("CreatePipe(runner bridge)"));
    }
    Ok((file(read)?, file(write)?))
}

fn output_worker(mut read: File, output: Arc<Mutex<File>>, kind: u8) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buffer = [0; 8192];
        while let Ok(size) = read.read(&mut buffer) {
            if size == 0 {
                break;
            }
            if write_frame(&mut *output.lock().unwrap(), kind, &buffer[..size]).is_err() {
                break;
            }
        }
    })
}

pub(super) fn run_client(raw: &[String]) -> Result<i32, String> {
    if raw.len() != 4 || raw[0] != "--pipe-in" || raw[2] != "--pipe-out" {
        return Err("invalid account runner pipe arguments".into());
    }
    let names = [raw[1].clone(), raw[3].clone()];
    let pid = validate_names(&names)?;
    let mut input = client_pipe(&names[0], GENERIC_READ, pid)?;
    let output = client_pipe(&names[1], GENERIC_WRITE, pid)?;
    // The server connects both pipes before writing. Bound waiting for a request header.
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let mut available = 0;
        if unsafe {
            PeekNamedPipe(
                input.as_raw_handle().cast(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut available,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(last("PeekNamedPipe(spawn request)"));
        }
        if available >= 5 {
            break;
        }
        if Instant::now() >= deadline {
            return Err("timed out waiting for spawn request".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let (kind, data) = read_frame(&mut input).map_err(io)?;
    if kind != 0 {
        return Err("expected runner spawn request".into());
    }
    let request: SpawnRequest = serde_json::from_slice(&data).map_err(|e| e.to_string())?;
    if request.version != VERSION {
        return Err("unsupported runner protocol".into());
    }
    let args = RunnerArgs::parse(&request.args)?;
    if args.as_user.is_some() || args.account.is_none() {
        return Err("IPC request must target an account inner runner".into());
    }
    // Pass the request environment directly to child creation, including hidden =Drive
    // entries and non-Unicode UTF-16. Never mutate process-global environment around threads.
    let (stdin, mut stdin_write) = anonymous_pipe()?;
    let (stdout_read, stdout) = anonymous_pipe()?;
    let (stderr_read, stderr) = anonymous_pipe()?;
    for (which, handle) in [(STD_INPUT_HANDLE, &stdin), (STD_OUTPUT_HANDLE, &stdout), (STD_ERROR_HANDLE, &stderr)] {
        if unsafe { SetStdHandle(which, handle.as_raw_handle().cast()) } == 0 {
            return Err(last("SetStdHandle(runner bridge)"));
        }
    }
    let output = Arc::new(Mutex::new(output));
    let stdout_worker = output_worker(stdout_read, Arc::clone(&output), 1);
    let stderr_worker = output_worker(stderr_read, Arc::clone(&output), 2);
    // Process exit owns cancellation of this input reader, after run_client returns.
    let _input_worker = std::thread::spawn(move || {
        let _ = std::io::copy(&mut input, &mut stdin_write);
    });
    let result = crate::winsandbox::win::run_with_env(&args, &request.env);
    drop((stdin, stdout, stderr));
    let _ = stdout_worker.join();
    let _ = stderr_worker.join();
    let mut output = output.lock().unwrap();
    match result {
        Ok(code) => {
            write_frame(&mut *output, 3, &code.to_le_bytes()).map_err(io)?;
            Ok(code)
        }
        Err(error) => {
            write_frame(&mut *output, 4, error.as_bytes()).map_err(io)?;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_matching_nonce_pipe_pairs_are_accepted() {
        let names = pipe_names();
        assert_eq!(validate_names(&names).unwrap(), unsafe { GetCurrentProcessId() });
        assert!(validate_names(&[names[0].clone(), format!("{}x", names[1])]).is_err());
        assert!(validate_names(&[r"\\remote\pipe\x-in".into(), r"\\remote\pipe\x-out".into()]).is_err());
    }
    #[test]
    fn pipe_server_rejects_a_client_with_an_unexpected_process_id() {
        if std::env::var("CI").is_err() && std::env::var("MARE_WIN_SANDBOX_TEST").is_err() {
            return;
        }
        let (user, _) = crate::winsandbox::win::current_sids().unwrap();
        let sid = crate::winsandbox::win::sid_string(user.ptr()).unwrap();
        let server = Server::new(&sid).unwrap();
        let name = server.names[0].clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (close_tx, close_rx) = std::sync::mpsc::channel();
        let client = std::thread::spawn(move || {
            let pipe = client_pipe(&name, GENERIC_READ, unsafe { GetCurrentProcessId() }).unwrap();
            ready_tx.send(()).unwrap();
            close_rx.recv().unwrap();
            drop(pipe);
        });
        ready_rx.recv_timeout(TIMEOUT).unwrap();
        let error = Server::connect(&server.input, 0, unsafe { GetCurrentProcess() }).unwrap_err();
        assert!(error.contains("PID mismatch"), "{error}");
        close_tx.send(()).unwrap();
        client.join().unwrap();
    }
    fn enabled() -> bool {
        std::env::var("CI").is_ok() || std::env::var("MARE_WIN_SANDBOX_TEST").is_ok()
    }
    #[test]
    fn invalid_outer_stdio_and_explicit_eof_are_checked_without_host_input() {
        if !enabled() {
            return;
        }
        let stdin = eof_input().unwrap();
        let (mut read, mut write) = anonymous_pipe().unwrap();
        write.write_all(b"unread-host-input").unwrap();
        for index in 0..3 {
            let mut handles =
                [stdin.as_raw_handle().cast(), write.as_raw_handle().cast(), write.as_raw_handle().cast()];
            handles[index] = std::ptr::null_mut();
            assert!(prepare_stdio(handles).is_err());
        }
        let mut eof = eof_input().unwrap();
        assert_eq!(eof.read(&mut [0]).unwrap(), 0);
        let mut marker = [0; 17];
        read.read_exact(&mut marker).unwrap();
        assert_eq!(&marker, b"unread-host-input");
    }
}
