//! `mare exec-server --stdio`: this machine's end of a remote environment.
//!
//! Another mare starts it through a launcher (ssh, docker exec) and drives it over stdin and
//! stdout. It reads no configuration and no credentials, and it ends with its stdin.

use anyhow::{Context, Result};

pub(crate) async fn run() -> Result<i32> {
    // Whatever else writes to stdout would break the protocol: it goes to stderr from here on.
    crate::detach_protocol_stdout();
    let output = tokio::fs::File::from_std(crate::clone_protocol_stdout()?);
    // Ending on a signal still ends the commands it runs.
    mare_binding::exec_server::serve(tokio::io::stdin(), output, crate::signals::terminate())
        .await
        .context("the client broke the exec protocol")?;
    Ok(0)
}
