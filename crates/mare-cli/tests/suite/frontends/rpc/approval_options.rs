//! `plugins.approvals.policy` over RPC `options.set` / `options.get` (SPEC 5.8.2 第 6 条, 5.9;
//! 协调 2026-11-16 方案 1, terra b12-1305 CFG #3 #4 #7 #8 #9): a write is applied by the approvals
//! plugin and waited for — a failed save fails the call and changes nothing, a later refusal in
//! the same batch puts an earlier plugin's write back, a leaf write keeps its siblings, a new
//! session starts from the policy now configured, and a leaf reads the same live state as its
//! option.
//!
//! Reference tests: Kimi `packages/agent-core-v2/test/app/config/config.test.ts:3244` (a failed
//! write leaves memory and file unchanged) and `:3048` (a multi-domain write is all or nothing);
//! dsh `packages/settings/settings/tests/configuration.spec.ts:130` (a nested update keeps its
//! siblings) and `editor-failures.spec.ts` (an injected I/O failure leaves the patch unchanged —
//! the failure here is injected the same way, by a double over the store); Codex
//! `codex-rs/app-server/src/config_manager_service_tests.rs:1717` (an invalid `approval_policy`
//! write is refused, the file unchanged). None of them tests a new session's default after a
//! runtime write; that case is written here.
use crate::common::*;
use serde_json::{Value, json};
use std::io::BufReader;
use std::process::{Child, Command, Stdio};

/// A store double (as in session/metadata_and_transitions.rs:905): writing the record that saves
/// approval policy `never` fails, every other write goes through.
const FAIL_NEVER_SAVE: &str = r#"
local open = mare.store.open
mare.store.open = function(path, opts)
  local f = open(path, opts)
  if not f then return f end
  return setmetatable({}, { __index = function(_, k)
    if k == "append" or k == "append_batch" then
      return function(_, entry, o)
        local ok, s = pcall(mare.json.encode, entry)
        if ok and s:find("approval/policy", 1, true) and s:find('"never"', 1, true) then
          error("injected policy save failure", 0)
        end
        return f[k](f, entry, o)
      end
    end
    local v = f[k]
    if type(v) == "function" then return function(_, ...) return v(f, ...) end end
    return v
  end })
end
"#;

/// A plugin whose option is applied live and refused on apply when set to "no".
const ZETA: &str = r#"
return { name = "zeta",
  config_schema = { mode = { type = "string", apply = "live", desc = "refused when no" } },
  apply = function(ctx)
    ctx:on("option/apply", function(ev)
      if ev.name == "plugins.zeta.mode" and ev.value == "no" then error("zeta refuses no") end
    end)
  end,
}
"#;

/// A plugin with an optional key and no refusal: written before `zeta` in a batch. Its
/// `servers.<name>.env` holds a credential the owner needs as it is: an applied leaf that is not
/// the real token (a redaction placeholder written back) is refused.
const ALPHA: &str = r#"
return { name = "alpha",
  config_schema = {
    extra = { type = "string", apply = "live", desc = "optional, no default" },
    servers = { type = "map", apply = "live", desc = "servers", values = { type = "object", fields = {
      tier = { type = "string", desc = "tier" },
      env = { type = "map", values = { type = "string" }, desc = "credentials" } } } },
  },
  apply = function(ctx)
    ctx:on("option/apply", function(ev)
      if ev.name == "plugins.alpha.servers.gh.env.TOKEN" and ev.value ~= "s3cret" then
        error("alpha lost its credential: " .. tostring(ev.value))
      end
    end)
  end,
}
"#;

fn spawn(
    home: &std::path::Path,
    init: &str,
    session: bool,
) -> (Child, LineRpc<BufReader<std::process::ChildStdout>, std::process::ChildStdin>) {
    let plugins = home.join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(home.join("config/init.lua"), init).unwrap();
    std::fs::write(plugins.join("zeta.lua"), ZETA).unwrap();
    std::fs::write(plugins.join("alpha.lua"), ALPHA).unwrap();
    let mut args = vec!["--rpc", "--model", "faux/echo"];
    if !session {
        args.push("--no-session");
    }
    let mut child = Command::new(mare_bin())
        .args(args)
        .env("MARE_HOME", home)
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({}), |_| json!(null));
    assert!(init.get("error").is_none(), "{init}");
    (child, rpc)
}

fn set<R: std::io::BufRead, W: std::io::Write>(rpc: &mut LineRpc<R, W>, values: Value) -> Value {
    rpc.call("options.set", json!({ "values": values }), |_| json!(null))
}

fn get<R: std::io::BufRead, W: std::io::Write>(rpc: &mut LineRpc<R, W>, key: &str) -> Value {
    let r = rpc.call("options.get", json!({ "keys": [key] }), |_| json!(null));
    r["result"][key].clone()
}

fn finish<R: std::io::BufRead, W: std::io::Write>(mut child: Child, mut rpc: LineRpc<R, W>) {
    rpc.call("shutdown", json!({}), |_| json!(null));
    drop(rpc);
    let _ = child.wait();
}

/// #9: the real approvals plugin's failed save fails `options.set` and the policy and the saved
/// records stay; a write it can save is the positive control. #3: in one batch, `alpha`'s new key
/// is removed and the approvals policy (set with `/approval`, not in the config) returns when a
/// later plugin refuses.
#[test]
fn a_failed_policy_save_or_a_later_refusal_leaves_everything_as_it_was() {
    let home = tempfile::tempdir().unwrap();
    let (child, mut rpc) =
        spawn(home.path(), &format!("mare.setup {{ model = 'faux/echo' }}\n{FAIL_NEVER_SAVE}"), true);

    let ok = set(&mut rpc, json!({ "plugins.approvals.policy": "untrusted" }));
    assert!(ok.get("error").is_none(), "positive control: {ok}");
    assert_eq!(get(&mut rpc, "plugins.approvals.policy"), "untrusted");

    // b35a should-fix: the saved policy records are the same before and after the failed call
    let records = |home: &std::path::Path| -> Vec<String> {
        walk(&home.join("state")).lines().filter(|l| l.contains("approval/policy")).map(str::to_string).collect()
    };
    let before = records(home.path());
    assert!(!before.is_empty(), "the positive control saved a record");
    let refused = set(&mut rpc, json!({ "plugins.approvals.policy": "never" }));
    let msg = refused["error"]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("injected policy save failure"), "the failed save is the call's failure: {refused}");
    assert_eq!(get(&mut rpc, "plugins.approvals.policy"), "untrusted", "the policy stays");
    assert_eq!(records(home.path()), before, "no policy record changed");

    // the live policy now differs from the config: `/approval` changes the session's only
    rpc.call("command.run", json!({ "text": "/approval ask" }), |_| json!(null));
    assert_eq!(get(&mut rpc, "plugins.approvals.policy"), "ask");
    let batch = set(
        &mut rpc,
        json!({ "plugins.alpha.extra": "x", "plugins.approvals.policy": "untrusted", "plugins.zeta.mode": "no" }),
    );
    assert!(batch["error"]["message"].as_str().unwrap_or_default().contains("zeta refuses no"), "{batch}");
    assert_eq!(get(&mut rpc, "plugins.alpha.extra"), Value::Null, "the key alpha's write introduced is gone");
    assert_eq!(get(&mut rpc, "plugins.approvals.policy"), "ask", "the live policy returns, not the config's");
    finish(child, rpc);

    let saved: String = walk(&home.path().join("state"));
    let never = saved.lines().filter(|l| l.contains("approval/policy") && l.contains(r#""never""#)).collect::<Vec<_>>();
    assert!(never.is_empty(), "no saved `never` policy record: {never:?}");
}

fn walk(dir: &std::path::Path) -> String {
    let mut out = String::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            out += &walk(&p);
        } else if let Ok(s) = std::fs::read_to_string(&p) {
            out += &s;
        }
    }
    out
}

/// #4: a leaf write changes that leaf of the current policy and keeps `mode` and the sibling
/// categories; #8: after the service changes the policy, a leaf and its option agree.
#[test]
fn a_leaf_write_keeps_its_siblings_and_a_leaf_reads_the_live_policy() {
    let home = tempfile::tempdir().unwrap();
    let (child, mut rpc) = spawn(home.path(), "mare.setup { model = 'faux/echo' }\n", false);
    let whole = json!({ "mode": "granular", "categories": { "tool": true, "network": true } });
    assert!(set(&mut rpc, json!({ "plugins.approvals.policy": whole })).get("error").is_none());
    let leaf = set(&mut rpc, json!({ "plugins.approvals.policy.categories.tool": false }));
    assert!(leaf.get("error").is_none(), "{leaf}");
    assert_eq!(
        get(&mut rpc, "plugins.approvals.policy"),
        json!({ "mode": "granular", "categories": { "tool": false, "network": true } })
    );
    assert_eq!(get(&mut rpc, "plugins.approvals.policy.categories.network"), true);

    rpc.call("command.run", json!({ "text": "/approval never" }), |_| json!(null));
    assert_eq!(get(&mut rpc, "plugins.approvals.policy"), "never");
    assert_eq!(get(&mut rpc, "plugins.approvals.policy.categories.network"), Value::Null, "not the stale config leaf");
    finish(child, rpc);
}

/// #7: a new session starts from the policy configured now, not the one at startup.
#[test]
fn a_new_session_starts_from_the_policy_written_at_runtime() {
    let home = tempfile::tempdir().unwrap();
    let (child, mut rpc) = spawn(home.path(), "mare.setup { model = 'faux/echo' }\n", true);
    assert_eq!(get(&mut rpc, "plugins.approvals.policy"), "ask");
    assert!(set(&mut rpc, json!({ "plugins.approvals.policy": "never" })).get("error").is_none());
    let new = rpc.call("session.new", json!({}), |_| json!(null));
    assert!(new.get("error").is_none(), "{new}");
    assert_eq!(get(&mut rpc, "plugins.approvals.policy"), "never");
    finish(child, rpc);
}

/// b35a CFG #1: a dotted write merges into the owner's real value, never the redacted one
/// `options.get` shows: changing `servers.gh.tier` keeps the sibling credential `env.TOKEN` for the
/// plugin (the old code wrote "[REDACTED]" back). Reference: dsh
/// `packages/settings/settings/tests/configuration.spec.ts:250` (an inherited secret is restored as
/// itself) and `packages/api/settings-controller/tests/settings-controller.host.spec.ts:24` (layers
/// are redacted only when described); Codex `codex-rs/app-server/tests/suite/v2/config_rpc.rs:791`
/// (redaction applies to what is read out).
#[test]
fn a_dotted_write_keeps_a_sibling_credential_as_it_is() {
    let home = tempfile::tempdir().unwrap();
    let init = "mare.setup { model = 'faux/echo' }\nmare.plugin('alpha', { servers = { gh = { tier = 'a', env = { TOKEN = 's3cret' } } } })\n";
    let (child, mut rpc) = spawn(home.path(), init, false);
    let r = set(&mut rpc, json!({ "plugins.alpha.servers.gh.tier": "b" }));
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(get(&mut rpc, "plugins.alpha.servers.gh.tier"), "b");
    let shown = get(&mut rpc, "plugins.alpha.servers.gh.env.TOKEN");
    assert_ne!(shown, "s3cret", "options.get still redacts what it shows");
    finish(child, rpc);
}
