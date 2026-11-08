//! SPEC §5.10 `status`: the unified state goes idle → working → blocked → idle; `status` shell
//! hooks are coalesced and skip unchanged states; the `exit` hook always runs and shutdown waits.
#![cfg(unix)]

use crate::common::*;
use serde_json::json;

fn init(hook: &std::path::Path, exit: &std::path::Path) -> String {
    format!(
        r#"
mare.setup {{ model = "faux/echo" }}
mare.plugin("provider-faux", {{ script = {{
  {{ tool_calls = {{ {{ name = "bash", arguments = {{ command = "sleep 0.4" }} }} }} }},
  {{ text = "done" }},
}} }})
mare._seen = {{}}
mare.on("status/changed", function(s) table.insert(mare._seen, s.state .. "|" .. s.message) end)
-- one line per run: $MARE_STATE <tab> state JSON (stdin)
mare.status.hook {{ on = {{ "status" }}, throttle_ms = 150,
  cmd = {{ "sh", "-c", 'printf "%s\t" "$MARE_STATE" >> "$0"; cat >> "$0"; echo >> "$0"', "{hook}" }} }}
-- slow exit hook: shutdown must wait for it
mare.status.hook {{ on = {{ "exit" }}, cmd = function(s)
  return {{ "sh", "-c", 'sleep 0.3; cat > "$0"', "{exit}" }}
end }}
"#,
        hook = hook.display(),
        exit = exit.display()
    )
}

/// Lines `state<TAB>json` written by the status hook so far.
fn runs(path: &std::path::Path) -> Vec<(String, serde_json::Value)> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter_map(|(e, j)| Some((e.to_string(), serde_json::from_str(j).ok()?)))
        .collect()
}

#[tokio::test]
async fn state_transitions_drive_coalesced_hooks_and_exit_always_fires() {
    local(async {
        let env = TestEnv::new().await;
        let (hook_out, exit_out) = (env.home.path().join("hook.log"), env.home.path().join("exit.json"));
        std::fs::create_dir_all(env.config_dir()).unwrap();
        std::fs::write(env.config_dir().join("init.lua"), init(&hook_out, &exit_out)).unwrap();
        let h = env.host().user_config(false).build().await;

        // working (a tool runs) → idle, then blocked while a (replaced) prompt waits → idle
        let res = h.prompt("go", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        exec(
            &h,
            r#"mare.ui.input = function() mare.task.sleep(400) return "x" end
                    mare.ui.input({ title = "Password" })"#,
        )
        .await;
        // the coalesced hook catches up with the final idle state (no fixed sleeps)
        wait_until(5, "status hook to record the final idle state", || {
            let p = hook_out.clone();
            async move {
                let r = runs(&p);
                r.iter().any(|(s, _)| s == "blocked") && r.last().is_some_and(|(s, _)| s == "idle")
            }
        })
        .await;

        let seen: Vec<String> = eval(&h, "return mare._seen").await;
        let mut states: Vec<&str> = seen.iter().map(|s| s.split('|').next().unwrap()).collect();
        states.dedup();
        let pos = |from: usize, s: &str| states[from..].iter().position(|x| *x == s).map(|i| i + from);
        let w = pos(0, "working").expect("no working state");
        let b = pos(pos(w, "idle").expect("no idle after working"), "blocked").expect("no blocked state");
        pos(b, "idle").expect("no idle after blocked");
        assert!(seen.iter().any(|s| s.starts_with("working|bash: sleep 0.4")), "{seen:?}");
        assert!(seen.iter().any(|s| s == "blocked|waiting: Password"), "{seen:?}");

        let runs = runs(&hook_out);
        assert!(runs.len() < seen.len(), "hooks are coalesced: {} runs for {} changes", runs.len(), seen.len());
        for (env_state, v) in &runs {
            assert_eq!(env_state, v["state"].as_str().unwrap(), "MARE_STATE matches stdin");
        }
        for pair in runs.windows(2) {
            let key = |v: &serde_json::Value| (v["state"].clone(), v["message"].clone());
            assert_ne!(key(&pair[0].1), key(&pair[1].1), "an unchanged state ran twice");
            assert!(pair[1].1["seq"].as_u64() > pair[0].1["seq"].as_u64());
        }
        let last = runs.last().unwrap().1.clone();
        assert_eq!(last["session"]["resume"][1], "-r");
        assert_eq!(last["cwd"], env.cwd.to_string_lossy().as_ref());

        h.shutdown().await;
        let exit: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&exit_out).unwrap()).unwrap();
        assert_eq!(exit["state"], "idle", "shutdown waited for the slow exit hook");
        assert!(exit["seq"].as_u64() > last["seq"].as_u64());
    })
    .await
}
