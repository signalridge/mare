//! A staged update is swapped in at startup, before anything of the old version runs.

/// Apply any staged standalone update at startup and re-exec the newly swapped binary.
pub(crate) fn maybe_relaunch_with_staged_update() {
    let applied = match mare_plugin::update::apply_staged_update() {
        Ok(Some(applied)) => applied,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!("staged update swap skipped: {e:#}");
            return;
        }
    };
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err =
            std::process::Command::new(&applied.exe_path).args(&args).env(mare_plugin::update::REEXEC_ENV, "1").exec();
        tracing::warn!("re-exec after staged update failed: {err}");
    }
    #[cfg(not(unix))]
    {
        match std::process::Command::new(&applied.exe_path)
            .args(&args)
            .env(mare_plugin::update::REEXEC_ENV, "1")
            .status()
        {
            Ok(status) => std::process::exit(status.code().unwrap_or(1)),
            Err(err) => tracing::warn!("re-exec after staged update failed: {err}"),
        }
    }
}
