//! Headless mode: `mare -p "prompt"` prints the final text; `--json` streams the public event
//! contract (`mare_protocol::headless`): a `session` record first, the public agent events one
//! per line (pi json mode / Codex `exec --json`), `turn.failed` on failure and `settled` last.
//! Internal plugin events are not forwarded.

use std::io::Write;
use std::sync::Arc;

use anyhow::Result;
use mare_protocol::headless;
use serde_json::{Value, json};

use mare_host::Host;

fn write_line(kind: &str, data: Value) {
    let line = json!({ "type": kind, "data": data });
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// The `session` record: id and file of the session the run writes (what `mare -r` takes).
async fn session_record(host: &Host) -> headless::SessionRecord {
    let mut rec = headless::SessionRecord { cwd: host.cwd().to_string_lossy().into_owned(), ..Default::default() };
    if let Some(s) = host.service_table("session")
        && let Ok(info) = s.get::<mlua::Function>("info")
        && let Ok(mlua::Value::Table(t)) = info.call_async::<mlua::Value>((s, mlua::Value::Nil)).await
    {
        rec.id = t.get::<Option<String>>("id").ok().flatten();
        rec.path = t.get::<Option<String>>("path").ok().flatten();
        rec.ephemeral = t.get::<Option<bool>>("ephemeral").ok().flatten().unwrap_or(false);
    }
    rec.model = host.state().await.get("model").and_then(|m| m.as_str()).map(str::to_string);
    rec
}

/// extra public event names from the `public_events` option (SPEC §1 "能增补")
pub(crate) fn public_extra(host: &Host) -> Vec<String> {
    host.kernel
        .config()
        .get("public_events")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

pub async fn run(host: Arc<Host>, prompt: String, json: bool) -> Result<i32> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    if json {
        write_line("session", serde_json::to_value(session_record(&host).await)?);
        host.kernel.add_tap(tx);
    }
    let extra = public_extra(&host);
    let print = |ev: mare_kernel::TapEvent| {
        if headless::is_public_with(&ev.name, &extra) {
            write_line(&ev.name, ev.payload);
        }
    };
    let res = {
        // empty prompt + -c: continue the interrupted turn instead of starting a new one
        let fut = async {
            if prompt.trim().is_empty() { host.continue_turn().await } else { host.prompt(&prompt, json!({})).await }
        };
        tokio::pin!(fut);
        let term = crate::signals::terminate();
        tokio::pin!(term);
        // SIGINT (SPEC §8.1 part three): the first cancels the turn (it then ends as aborted),
        // a second one exits right away
        let mut interrupts = 0u32;
        loop {
            tokio::select! {
                Some(ev) = rx.recv() => print(ev),
                r = &mut fut => break r,
                _ = tokio::signal::ctrl_c() => {
                    interrupts += 1;
                    if interrupts == 1 {
                        eprintln!("mare: interrupted — cancelling the turn (interrupt again to exit)");
                        let _ = host.abort().await;
                    } else {
                        break Err(anyhow::anyhow!("interrupted"));
                    }
                }
                // SIGTERM/SIGHUP: stop the turn, then shut down normally (plugins get app/shutdown)
                _ = &mut term => {
                    let _ = host.abort().await;
                    break Err(anyhow::anyhow!("terminated by signal"));
                }
            }
        }
    };
    while let Ok(ev) = rx.try_recv() {
        print(ev);
    }
    host.shutdown().await;
    while let Ok(ev) = rx.try_recv() {
        print(ev);
    }
    drop(host);
    let (settled, code) = match &res {
        Ok(v) => {
            let error = v.get("error").and_then(|e| e.as_str()).map(str::to_string);
            let text = v.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string();
            let code = i32::from(error.is_some());
            (headless::Settled { text, usage: v.get("usage").cloned(), error }, code)
        }
        Err(e) => (headless::Settled { error: Some(format!("{e:#}")), ..Default::default() }, 1),
    };
    if json {
        if let Some(e) = &settled.error {
            write_line("turn.failed", serde_json::to_value(headless::TurnFailed { error: e.clone() })?);
        }
        write_line("settled", serde_json::to_value(&settled)?);
    } else if res.is_ok() {
        println!("{}", settled.text);
    }
    if let Some(e) = &settled.error {
        eprintln!("mare: {e}");
    }
    Ok(code)
}
