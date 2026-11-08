//! Headless mode: `mare -p "prompt"` prints the final text; `--json` streams every event
//! as one JSON object per line (pi-style json mode).

use std::io::Write;
use std::sync::Arc;

use anyhow::Result;

use mare_host::Host;

pub async fn run(host: Arc<Host>, prompt: String, json: bool) -> Result<i32> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    if json {
        host.kernel.add_tap(tx);
    }
    let print = |ev: mare_kernel::TapEvent| {
        let line = serde_json::json!({ "type": ev.name, "data": ev.payload });
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    };
    let res = {
        // empty prompt + -c: continue the interrupted turn instead of starting a new one
        let fut = async {
            if prompt.trim().is_empty() {
                host.continue_turn().await
            } else {
                host.prompt(&prompt, serde_json::json!({})).await
            }
        };
        tokio::pin!(fut);
        let term = crate::signals::terminate();
        tokio::pin!(term);
        loop {
            tokio::select! {
                Some(ev) = rx.recv() => print(ev),
                r = &mut fut => break r,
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
    let code = match res {
        Ok(v) => {
            let err = v.get("error").and_then(|e| e.as_str()).map(str::to_string);
            if !json {
                let text = v.get("text").and_then(|t| t.as_str()).unwrap_or("");
                println!("{text}");
            } else {
                println!("{}", serde_json::json!({ "type": "result", "data": v }));
            }
            if let Some(e) = err {
                eprintln!("mare: {e}");
                1
            } else {
                0
            }
        }
        Err(e) => {
            eprintln!("mare: {e:#}");
            1
        }
    };
    Ok(code)
}
