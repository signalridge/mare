//! The OS hostname behind `mare.env.hostname()`: `gethostname` on Unix, `GetComputerNameExW` on
//! Windows; no subprocess.

#[cfg(unix)]
fn hostname_from_raw(mut fill: impl FnMut(&mut [u8]) -> std::io::Result<()>) -> std::io::Result<String> {
    let mut size = 256usize;
    loop {
        let mut buf = vec![0u8; size];
        match fill(&mut buf) {
            Ok(()) => {
                if let Some(nul) = buf.iter().position(|&b| b == 0) {
                    let raw = &buf[..nul];
                    if raw.is_empty() {
                        return Err(std::io::Error::other("system hostname is empty"));
                    }
                    let s = std::str::from_utf8(raw).map_err(|e| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("hostname is not valid UTF-8: {e}"),
                        )
                    })?;
                    return Ok(s.to_string());
                }
                if size >= 4096 {
                    return Err(std::io::Error::other("system hostname exceeds 4096 bytes"));
                }
                size *= 2;
            }
            Err(e) if e.raw_os_error() == Some(libc::ENAMETOOLONG) && size < 4096 => {
                size *= 2;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(unix)]
pub(crate) fn os_hostname() -> std::io::Result<String> {
    hostname_from_raw(|buf| {
        // SAFETY: `buf` is valid for `buf.len()` writable bytes.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
        if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
    })
}

#[cfg(windows)]
pub(crate) fn os_hostname() -> std::io::Result<String> {
    use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, GetLastError};
    use windows_sys::Win32::System::SystemInformation::{ComputerNamePhysicalDnsHostname, GetComputerNameExW};
    let mut size = 0u32;
    // SAFETY: Querying required UTF-16 length with a null pointer is documented by Win32.
    let ok = unsafe { GetComputerNameExW(ComputerNamePhysicalDnsHostname, std::ptr::null_mut(), &mut size) };
    if ok == 0 {
        // SAFETY: `GetLastError` reads the calling thread's Win32 error code.
        let err = unsafe { GetLastError() };
        if err != ERROR_MORE_DATA || size == 0 {
            return Err(std::io::Error::from_raw_os_error(err as i32));
        }
    }
    let mut buf = vec![0u16; size as usize];
    // SAFETY: `buf` has space for `size` UTF-16 code units.
    let ok = unsafe { GetComputerNameExW(ComputerNamePhysicalDnsHostname, buf.as_mut_ptr(), &mut size) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let len = (size as usize).min(buf.len());
    let s = String::from_utf16(&buf[..len]).map_err(|e| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, format!("hostname is not valid UTF-16: {e}"))
    })?;
    if s.is_empty() {
        return Err(std::io::Error::other("system hostname is empty"));
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn mare_env_hostname_uses_syscall_without_path() {
        use crate::{Env, Mode, install};
        use mlua::Lua;
        let prev_path = std::env::var_os("PATH");
        // SAFETY: nextest runs each unit test in its own process; restore PATH before returning.
        unsafe {
            std::env::set_var("PATH", "");
        }
        let res: mlua::Result<String> = async {
            let lua = Lua::new();
            let env = Env {
                cwd: std::env::current_dir().unwrap(),
                mode: Mode::Print,
                ui: mare_shared::ui::UiShared::new(),
                config: serde_json::json!({}),
                args: serde_json::json!({}),
            };
            install(&lua, &env)?;
            lua.load("return mare.env.hostname()").eval_async::<String>().await
        }
        .await;
        unsafe {
            match prev_path {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
        }
        let host = res.expect("mare.env.hostname() must succeed via OS syscall even with empty PATH");
        assert!(!host.trim().is_empty(), "mare.env.hostname() returned empty string with empty PATH");
    }

    #[cfg(unix)]
    #[test]
    fn hostname_from_raw_propagates_errors_and_grows_buffer() {
        use super::hostname_from_raw;

        let err = hostname_from_raw(|_| Err(std::io::Error::from_raw_os_error(libc::EFAULT))).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EFAULT));

        let empty = hostname_from_raw(|buf| {
            buf[0] = 0;
            Ok(())
        })
        .unwrap_err();
        assert!(empty.to_string().contains("empty"), "{empty}");

        let long = "a".repeat(300);
        let got = hostname_from_raw(|buf| {
            if buf.len() <= long.len() {
                return Err(std::io::Error::from_raw_os_error(libc::ENAMETOOLONG));
            }
            buf[..long.len()].copy_from_slice(long.as_bytes());
            buf[long.len()] = 0;
            Ok(())
        })
        .unwrap();
        assert_eq!(got, long);
    }
}
