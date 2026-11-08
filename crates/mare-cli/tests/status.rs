//! SPEC §5.10 `status`: the unified state goes idle → working → blocked → idle, `status` shell
//! hooks are coalesced and skip unchanged states, and the `exit` hook always runs (and is waited
//! for) on shutdown. One test fn: MARE_HOME is process-wide.
// Unix shells, sockets and process groups; Windows has its own backends (SPEC §2.2)
#![cfg(unix)]

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

async fn eval<T: mlua::FromLuaMulti>(h: &Host, code: &str) -> T {
    h.lua().load(code).set_name("=test").eval_async::<T>().await.unwrap()
}

#[tokio::test]
async fn status_state_hooks_exit() {
    tokio::task::LocalSet::new().run_until(inner()).await
}

async fn inner() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(work.path()).unwrap();
    let hook_out = home.path().join("hook.log");
    let exit_out = home.path().join("exit.json");
    let init = format!(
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
        hook = hook_out.display(),
        exit = exit_out.display()
    );
    std::fs::create_dir_all(home.path().join("config")).unwrap();
    std::fs::write(home.path().join("config/init.lua"), init).unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let h = Host::new(HostOptions {
        cwd: cwd.clone(),
        mode: Mode::Print,
        config: serde_json::json!({}),
        load_init: true,
        project_trusted: false,
        args: serde_json::json!({}),
        no_user_plugins: false,
    })
    .await
    .unwrap();
    assert!(h.kernel.problems().is_empty(), "{:?}", h.kernel.problems());

    // working (a tool runs) → idle
    let res = h.prompt("go", serde_json::json!({})).await.unwrap();
    assert!(res.get("error").is_none_or(|e| e.is_null()), "{res}");
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    // blocked while a (replaced) prompt waits for the user → idle
    let _: () = eval(
        &h,
        r#"mare.ui.input = function() mare.task.sleep(400) return "x" end
           mare.ui.input({ title = "Password" })"#,
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;

    let seen: Vec<String> = eval(&h, "return mare._seen").await;
    let states: Vec<&str> = seen.iter().map(|s| s.split('|').next().unwrap()).collect();
    let mut transitions: Vec<&str> = states.clone();
    transitions.dedup();
    let pos = |from: usize, s: &str| transitions[from..].iter().position(|x| *x == s).map(|i| i + from);
    let w = pos(0, "working").expect("no working state");
    let i1 = pos(w, "idle").expect("no idle after working");
    let b = pos(i1, "blocked").expect("no blocked state");
    pos(b, "idle").expect("no idle after blocked");
    assert!(seen.iter().any(|s| s.starts_with("working|bash: sleep 0.4")), "{seen:?}");
    assert!(seen.iter().any(|s| s == "blocked|waiting: Password"), "{seen:?}");

    // hook runs: coalesced (fewer than the state changes), never the same state twice in a row,
    // env matches stdin, seq strictly increasing, and it saw the blocked wait and the final idle
    let log = std::fs::read_to_string(&hook_out).unwrap();
    let runs: Vec<(String, serde_json::Value)> = log
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| {
            let (env, json) = l.split_once('\t').unwrap();
            (env.to_string(), serde_json::from_str(json).unwrap())
        })
        .collect();
    assert!(!runs.is_empty() && runs.len() < seen.len(), "runs {} vs changes {}: {log}", runs.len(), seen.len());
    for (env, v) in &runs {
        assert_eq!(env, v["state"].as_str().unwrap());
    }
    for pair in runs.windows(2) {
        let key = |v: &serde_json::Value| (v["state"].clone(), v["message"].clone());
        assert_ne!(key(&pair[0].1), key(&pair[1].1), "unchanged state ran twice: {log}");
        assert!(pair[1].1["seq"].as_u64() > pair[0].1["seq"].as_u64(), "{log}");
    }
    assert!(runs.iter().any(|(s, _)| s == "blocked"), "{log}");
    assert_eq!(runs.last().unwrap().0, "idle", "{log}");
    let last = &runs.last().unwrap().1;
    assert_eq!(last["session"]["resume"][1], "-r");
    assert_eq!(last["cwd"], cwd.to_string_lossy().as_ref());

    // exit always fires and shutdown waits for the (slow) hook
    h.shutdown().await;
    let exit: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&exit_out).unwrap()).unwrap();
    assert_eq!(exit["state"], "idle");
    assert!(exit["seq"].as_u64() > last["seq"].as_u64());
}
