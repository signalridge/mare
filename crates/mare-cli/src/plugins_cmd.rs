//! `mare plugins [--dump] [--json]`: the composed plugin tree (batch-10 §2.8 "visibility", like
//! dsh's `--dump-config`): every row with its source layer, whether it is disabled or refused, its
//! fiber state, and the services a PENDING plugin still waits for. Read from the `loader` host
//! plugin's `dump()` (CK-2 interface §4).

use anyhow::{Result, anyhow};
use mare_host::{Host, HostOptions};
use serde_json::Value;

/// Start a host with `opts` (built from the command line like a headless run's) and return the
/// loader's dump as JSON.
async fn load(opts: HostOptions) -> Result<Value> {
    let host = Host::new(opts).await?;
    // CK-2: the tree runs on the loader only with MARE_CORDIS_TREE=1 until the transition layer
    // carries every built-in (lifecycle.rs); otherwise there is no booted tree to ask
    let booted = match host.kernel.cordis_boot() {
        Ok(b) => b,
        Err(e) => {
            host.shutdown().await;
            return Err(anyhow!("the plugin tree is not run by the loader in this session (MARE_CORDIS_TREE=1): {e}"));
        }
    };
    let dump: Option<String> = host
        .lua()
        .load(
            r#"local booted = ...
            local loader = booted.root:get("loader")
            if not loader then return nil end
            return mare.json.encode(loader:dump())"#,
        )
        .set_name("=plugins --dump")
        .call_async(booted)
        .await?;
    host.shutdown().await;
    let dump = dump.ok_or_else(|| anyhow!("the plugin tree is not run by the loader host plugin in this build"))?;
    Ok(serde_json::from_str(&dump)?)
}

pub(crate) async fn run(opts: HostOptions, json: bool) -> Result<i32> {
    let dump = load(opts).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&dump)?);
    } else {
        print!("{}", render(&dump));
    }
    Ok(0)
}

fn text<'a>(item: &'a Value, key: &str) -> &'a str {
    item.get(key).and_then(Value::as_str).unwrap_or("")
}

fn names(item: &Value, key: &str) -> Vec<String> {
    item.get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default()
}

/// One line per row: `id  origin  status  details`. Status is the fiber state, `disabled`, or
/// `refused`; details name what a PENDING plugin waits for, what a refused one conflicts with, and
/// the layer an override replaced.
pub(crate) fn render(dump: &Value) -> String {
    let rows = dump.as_array().cloned().unwrap_or_default();
    let width = rows.iter().map(|r| text(r, "id").len()).max().unwrap_or(0).max(6);
    let mut out = String::new();
    for r in &rows {
        let refused = text(r, "refused");
        let disabled = r.get("disabled").and_then(Value::as_bool).unwrap_or(false);
        let status = if !refused.is_empty() {
            "refused".to_string()
        } else if disabled {
            "disabled".to_string()
        } else {
            text(r, "state").to_lowercase()
        };
        let mut details = vec![];
        let startup = text(r, "startup");
        if !startup.is_empty() && startup != "eager" && startup != "deferred" {
            details.push(startup.to_string());
        }
        let missing = names(r, "missing");
        if !missing.is_empty() {
            details.push(format!("waits for {}", missing.join(", ")));
        }
        if !refused.is_empty() {
            details.push(refused.to_string());
        }
        let overrides = text(r, "overrides");
        if !overrides.is_empty() {
            details.push(format!("overrides {overrides}"));
        }
        let path = text(r, "path");
        if !path.is_empty() {
            details.push(path.to_string());
        }
        let line =
            format!("{:<width$}  {:<8}  {:<8}  {}", text(r, "id"), text(r, "origin"), status, details.join("; "));
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::render;
    use serde_json::json;

    #[test]
    fn renders_state_disabled_refused_and_missing_services() {
        let dump = json!([
            { "id": "llm", "origin": "builtin", "state": "ACTIVE", "disabled": false, "provides": ["llm"] },
            { "id": "usage", "origin": "builtin", "state": "PENDING", "disabled": false, "missing": ["llm"] },
            { "id": "theme", "origin": "user", "state": "ACTIVE", "disabled": false, "overrides": "builtin",
              "path": "/u/plugins/theme/init.lua" },
            { "id": "web", "disabled": true },
            { "id": "review", "origin": "builtin", "state": "DEFERRED", "disabled": false, "startup": "deferred" },
            { "id": "query", "origin": "builtin", "state": "ACTIVE", "disabled": false, "startup": "eager (needed by mine)" },
            { "id": "dup", "origin": "user", "disabled": true, "refused": "provides llm already provided by llm (<builtin>)" }
        ]);
        assert_eq!(
            render(&dump),
            concat!(
                "llm     builtin   active\n",
                "usage   builtin   pending   waits for llm\n",
                "theme   user      active    overrides builtin; /u/plugins/theme/init.lua\n",
                "web               disabled\n",
                "review  builtin   deferred\n",
                "query   builtin   active    eager (needed by mine)\n",
                "dup     user      refused   provides llm already provided by llm (<builtin>)\n",
            )
        );
    }
}
