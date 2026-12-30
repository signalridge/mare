//! The real stdout of a mode that frames a protocol on it, kept apart from fd 1.

static PROTOCOL_STDOUT: std::sync::OnceLock<std::fs::File> = std::sync::OnceLock::new();

/// Redirect OS fd 1 onto stderr for protocol-framed stdout modes (`--json`, `--rpc`, `acp`)
/// while retaining a cloned handle to the real protocol stdout for the dedicated writer.
pub(crate) fn detach_protocol_stdout() {
    let _ = PROTOCOL_STDOUT.get_or_init(|| {
        #[cfg(unix)]
        {
            use std::os::fd::AsFd;
            let saved = std::io::stdout().as_fd().try_clone_to_owned().expect("clone stdout fd");
            // SAFETY: STDERR_FILENO (2) and STDOUT_FILENO (1) are valid standard descriptors.
            unsafe {
                libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO);
            }
            std::fs::File::from(saved)
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsHandle;
            let saved = std::io::stdout().as_handle().try_clone_to_owned().expect("clone stdout handle");
            std::fs::File::from(saved)
        }
    });
}

/// Clone the dedicated protocol stdout handle (or process stdout if not detached).
pub(crate) fn clone_protocol_stdout() -> std::io::Result<std::fs::File> {
    if let Some(file) = PROTOCOL_STDOUT.get() {
        return file.try_clone();
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        Ok(std::fs::File::from(std::io::stdout().as_fd().try_clone_to_owned()?))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        Ok(std::fs::File::from(std::io::stdout().as_handle().try_clone_to_owned()?))
    }
}

/// Raw fd of the real protocol stdout (falls back to `STDOUT_FILENO` when not detached).
#[cfg(unix)]
pub(crate) fn protocol_stdout_raw_fd() -> libc::c_int {
    use std::os::fd::AsRawFd;
    PROTOCOL_STDOUT.get().map_or(libc::STDOUT_FILENO, AsRawFd::as_raw_fd)
}

/// Write one newline-delimited protocol record to the dedicated protocol stdout.
pub(crate) fn write_protocol_stdout_line(line: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(file) = PROTOCOL_STDOUT.get() {
        let mut cloned = file.try_clone()?;
        writeln!(cloned, "{line}")?;
        return cloned.flush();
    }
    let mut out = std::io::stdout().lock();
    writeln!(out, "{line}")?;
    out.flush()
}
