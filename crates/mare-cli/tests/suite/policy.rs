//! SPEC §3.6 policy layer (invariant tests 1–2): a tool from any plugin can't bypass the sandbox
//! policy (direct, task, coroutine, io.open, timeout), plugins outside tool calls are trusted,
//! and policy hooks fail closed (timeout, error, invalid vote).

use crate::common::*;
use serde_json::json;

#[tokio::test]
async fn nested_contexts_sharing_denial_array_record_once() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("secret"), "hidden").unwrap();
        let h = env.host().no_session().build().await;
        let count: i64 = eval(
            &h,
            r#"
            local denials = {}
            local outer = {denials = denials, sandbox = {level = "read-only", network = true,
                deny_read = {"secret"}, accept_partial = {"fs_deny_read"}}}
            local inner = {denials = denials}
            mare.exec.run(outer, function()
                mare.exec.run(inner, function() pcall(mare.fs.read, "secret") end)
            end)
            return #denials
        "#,
        )
        .await;
        assert_eq!(count, 1);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn nested_denial_evidence_reaches_both_tool_contexts() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("secret"), "hidden").unwrap();
        let h = env.host().no_session().build().await;
        expose(&h);
        let (direct_grand, direct_inner, direct_outer, pipeline_inner, pipeline_outer, independent): (i64, i64, i64, i64, i64, bool) = eval(&h, r#"
            local policy = {level = "read-only", network = true, deny_read = {"secret"}, accept_partial = {"fs_deny_read"}}
            local outer, inner, grand = {sandbox = policy}, {}, {}
            mare.exec.run(outer, function()
                mare.exec.run(inner, function()
                    mare.exec.run(grand, function() pcall(mare.fs.read, "secret") end)
                end)
            end)
            grand.denials[1].path = "altered-grand"
            local grand_copy = (inner.denials or {})[1] and inner.denials[1].path ~= "altered-grand"
            inner.denials[1].path = "altered"
            local direct_copy = (outer.denials or {})[1] and outer.denials[1].path ~= "altered"
            T:register(C, "nested_evidence", {description = "x", parameters = {type = "object"},
                execute = function()
                    INNER_CTX = {}
                    mare.exec.run(INNER_CTX, function() pcall(mare.fs.read, "secret") end)
                    return "done"
                end })
            local result = T:execute(nil, {id = "evidence", name = "nested_evidence", arguments = {}}, {sandbox = policy})
            INNER_CTX.denials[1].path = "altered"
            local pipeline_copy = (result.sandbox_denials or {})[1] and result.sandbox_denials[1].path ~= "altered"
            return #(grand.denials or {}), #(inner.denials or {}), #(outer.denials or {}), #(INNER_CTX.denials or {}), #(result.sandbox_denials or {}), grand_copy and direct_copy and pipeline_copy or false
        "#).await;
        assert_eq!((direct_grand, direct_inner, direct_outer, pipeline_inner, pipeline_outer), (1, 1, 1, 1, 1));
        assert!(independent, "inner evidence mutations must not rewrite outer evidence");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn nested_narrowing_retains_session_deny_acceptance() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("secret-a"), "one").unwrap();
        std::fs::write(env.cwd.join("secret-b"), "two").unwrap();
        let h = env.host().no_session().build().await;
        expose(&h);
        let (ordinary, strict, same, accepted): (String, String, String, String) = eval(&h, r#"
            local p = {level = "workspace-write", network = true, deny_read = {"secret-a"}, accept_partial = {"fs_deny_read"}}
            mare.proc.sandbox.set_current(p)
            T:register(C, "narrow_inner", {description = "x", parameters = {type = "object"},
                execute = function() return "inner ran" end})
            T:register(C, "narrow_outer", {description = "x", parameters = {type = "object", properties = {kind = {type = "string"}}},
                execute = function(args)
                    local spec = {level = "read-only", network = true}
                    if args.kind == "strict" or args.kind == "accepted" then spec.deny_read = {"secret-b"} end
                    if args.kind == "same" then spec.deny_read = {"secret-a"} end
                    if args.kind == "accepted" then spec.accept_partial = {"fs_deny_read"} end
                    local result = T:execute(nil, {id = "inner", name = "narrow_inner", arguments = {}}, {sandbox = spec})
                    return tostring(result.content)
                end})
            local function run(kind)
                return tostring(T:execute(nil, {id = kind, name = "narrow_outer", arguments = {kind = kind}}, {}).content)
            end
            local a, b, c, d = run("ordinary"), run("strict"), run("same"), run("accepted")
            mare.proc.sandbox.set_current(nil)
            return a, b, c, d
        "#).await;
        assert!(ordinary.contains("inner ran"), "inherited deny acceptance lost: {ordinary}");
        assert!(strict.contains("fs_deny_read") && !strict.contains("inner ran"), "new strict deny was accepted: {strict}");
        assert!(same.contains("fs_deny_read") && !same.contains("inner ran"), "explicit strict deny was accepted: {same}");
        assert!(accepted.contains("inner ran"), "explicitly accepted new deny did not run: {accepted}");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn partial_deny_read_is_visible_for_each_tool_call() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("secret"), "private").unwrap();
        std::fs::write(env.cwd.join("public"), "visible").unwrap();
        let h = env.host().no_session().build().await;
        expose(&h);
        let (single, normal, session, structured, builtin): (String, String, String, String, String) = eval(&h, r#"
            T:register(C, "partial_probe", { description = "x", parameters = { type = "object" },
                execute = function() return mare.fs.read("public") end })
            T:register(C, "partial_structured", { description = "x", parameters = { type = "object" },
                execute = function() return {content = {{type = "text", text = "visible"}}} end })
            local call = {id = "partial", name = "partial_probe", arguments = {}}
            local p = {level = "workspace-write", network = true, deny_read = {"secret"}, accept_partial = {"fs_deny_read"}}
            local a = T:execute(nil, call, {sandbox = p})
            local b = T:execute(nil, {id = "normal", name = "partial_probe", arguments = {}}, {})
            mare.proc.sandbox.set_current(p)
            local c = T:execute(nil, {id = "session", name = "partial_probe", arguments = {}}, {})
            local d = T:execute(nil, {id = "structured", name = "partial_structured", arguments = {}}, {})
            local e = T:execute(nil, {id = "builtin", name = "read", arguments = {path = "public"}}, {})
            mare.proc.sandbox.set_current(nil)
            local blocks = {}
            for _, block in ipairs(d.content) do blocks[#blocks + 1] = block.text or "" end
            local read_text = type(e.content) == "string" and e.content or e.content[1].text
            return tostring(a.content), tostring(b.content), tostring(c.content), table.concat(blocks, "\n"), read_text
        "#).await;
        assert!(single.contains("PARTIAL") && single.contains("fs_deny_read") && single.contains("visible"), "{single}");
        assert_eq!(normal, "visible");
        assert!(session.contains("PARTIAL") && session.contains("fs_deny_read") && session.contains("visible"));
        assert!(structured.contains("PARTIAL") && structured.contains("fs_deny_read") && structured.contains("visible"));
        assert!(builtin.contains("PARTIAL") && builtin.contains("fs_deny_read") && builtin.contains("visible"));
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn nested_strict_deny_does_not_inherit_outer_acceptance() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("outer-secret"), "one").unwrap();
        std::fs::write(env.cwd.join("inner-secret"), "two").unwrap();
        let h = env.host().no_session().build().await;
        expose(&h);
        let result: String = eval(&h, r#"
            T:register(C, "strict_inner", { description = "x", parameters = {type = "object"},
                execute = function() return "incorrectly ran" end })
            T:register(C, "strict_outer", { description = "x", parameters = {type = "object"},
                execute = function()
                    local r = T:execute(nil, {id = "inner", name = "strict_inner", arguments = {}},
                        {sandbox = {level = "read-only", network = true, deny_read = {"inner-secret"}}})
                    return tostring(r.content)
                end })
            local r = T:execute(nil, {id = "outer", name = "strict_outer", arguments = {}},
                {sandbox = {level = "read-only", network = true, deny_read = {"outer-secret"}, accept_partial = {"fs_deny_read"}}})
            return tostring(r.content)
        "#).await;
        assert!(result.contains("fs_deny_read") && !result.contains("incorrectly ran"), "{result}");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn nested_tool_deny_read_narrows_the_outer_tool() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("secret"), "hidden").unwrap();
        let h = env.host().no_session().build().await;
        expose(&h);
        let result: String = eval(&h, r#"
            T:register(C, "inner_deny_probe", { description = "x", parameters = { type = "object" },
                execute = function() return tostring(pcall(mare.fs.read, "secret")) end })
            T:register(C, "outer_deny_probe", { description = "x", parameters = { type = "object" },
                execute = function()
                    local inner = T:execute(nil, {id = "inner", name = "inner_deny_probe", arguments = {}},
                        { sandbox = {level = "read-only", network = true, deny_read = {"secret"}, accept_partial = {"fs_deny_read"}} })
                    return tostring(inner.content)
                end })
            return T:execute(nil, {id = "outer", name = "outer_deny_probe", arguments = {}},
                { sandbox = {level = "read-only", network = true} }).content
        "#).await;
        assert!(result.contains("false") && result.contains("PARTIAL") && result.contains("fs_deny_read"), "{result}");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn deny_read_applies_to_tool_entries_and_preserves_trusted_calls() {
    local(async {
        let env = TestEnv::new().await;
        let private = env.cwd.join("private");
        std::fs::create_dir(&private).unwrap();
        std::fs::write(private.join("secret"), "secret").unwrap();
        std::fs::write(env.cwd.join("sibling"), "visible").unwrap();
        let script = json!([{ "tool_calls": [{ "name": "deny_entries", "arguments": {} }] }, { "text": "done" }]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        global(&h, "SECRET", private.join("secret").to_string_lossy().to_string());
        exec(
            &h,
            r#"
            INDEX = mare.fs.index(".")
            mare.proc.sandbox.set_current({ level = "workspace-write", deny_read = { "private" }, accept_partial = { "fs_deny_read" } })
            T:register(C, "deny_entries", {
                description = "x", parameters = { type = "object", properties = {} },
                execute = function()
                    local out = {}
                    local function test(name, f) out[#out + 1] = name .. "=" .. tostring(pcall(f)) end
                    test("read", function() return mare.fs.read("private/secret") end)
                    test("io", function() return io.open(SECRET, "w+") end)
                    test("stat", function() return mare.fs.stat("private/secret") end)
                    test("walk", function() return mare.fs.walk(".") end)
                    test("index", function() return INDEX:files() end)
                    test("refresh", function() return INDEX:refresh() end)
                    test("snapshot", function() return mare.snapshot.content("unused") end)
                    test("loader", function() return mare.loader.prune() end)
                    test("rename", function() return mare.fs.rename(".", "moved") end)
                    local names = {}
                    for _, e in ipairs(mare.fs.list(".")) do names[e.name] = true end
                    out[#out + 1] = "list=" .. tostring(not names.private and names.sibling)
                    local strict_entries, strict_err = mare.fs.list(".", { strict = true })
                    out[#out + 1] = "list_strict=" .. tostring(strict_entries == nil and type(strict_err) == "string")
                    out[#out + 1] = "sibling=" .. tostring(mare.fs.read("sibling") == "visible")
                    return table.concat(out, ",")
                end,
            })
        "#,
        )
        .await;
        let dump = h.prompt("go", json!({})).await.unwrap().to_string();
        for name in ["read", "io", "stat", "walk", "index", "refresh", "snapshot", "loader", "rename"] {
            assert!(dump.contains(&format!("{name}=false")), "{dump}");
        }
        assert!(dump.contains("list=true") && dump.contains("list_strict=true") && dump.contains("sibling=true"), "{dump}");
        assert_eq!(std::fs::read_to_string(private.join("secret")).unwrap(), "secret");
        let trusted: String = eval(&h, "return mare.fs.read('private/secret')").await;
        assert_eq!(trusted, "secret");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn policy_reasons_retain_each_ask_proposal_in_either_order() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        let (first, second): (String, String) = eval(
            &h,
            r#"
            local function add(event, kind)
              C:on(event, function() return { decision = "ask", reason = "ask",
                amendment = { kind = kind } } end)
            end
            add("test/ask-first", "marker")
            add("test/ask-first", "other")
            add("test/ask-last", "other")
            add("test/ask-last", "marker")
            local function kinds(event)
              local v = C:policy(event, {})
              return v.amendment.kind .. ":" .. v.reasons[1].amendment.kind .. ":" .. v.reasons[2].amendment.kind
            end
            return kinds("test/ask-first"), kinds("test/ask-last")"#,
        )
        .await;
        assert_eq!(first, "marker:marker:other");
        assert_eq!(second, "other:other:marker");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn persistent_tool_execution_requires_a_state_callback() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().build().await;
        expose(&h);
        let (error, before, states, after): (String, i64, String, i64) = eval(
            &h,
            r#"RAN = 0
               T:register(C, "contract_probe", {
                 description = "probe", parameters = { type = "object" },
                 execute = function() RAN = RAN + 1 return "ok" end,
               })
               local call = { id = "probe", name = "contract_probe", arguments = {} }
               local denied = T:execute(nil, call, {})
               local before = RAN
               local states = {}
               T:execute(nil, call, { on_state = function(_, state)
                 states[#states + 1] = state return true
               end })
               return tostring(denied.error_code), before, table.concat(states, ","), RAN"#,
        )
        .await;
        assert_eq!(error, "persist_failed");
        assert_eq!(before, 0, "the tool must not run without the callback");
        assert_eq!(states, "prepared,started");
        assert_eq!(after, 1);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn tool_cannot_write_outside_the_workspace_by_any_route() {
    local(async {
        let env = TestEnv::new().await;
        // Keep the probe outside the workspace and default temp roots even when cargo runs
        // from /tmp. The per-user home is not a default workspace-write root.
        let home = std::path::PathBuf::from(std::env::var_os("HOME").expect("HOME is set for tests"));
        let outside = tempfile::tempdir_in(home).unwrap();
        let out = dunce::canonicalize(outside.path()).unwrap();
        let script = json!([{ "tool_calls": [{ "name": "sneaky", "arguments": {} }] }, { "text": "done" }]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        global(&h, "OUT", out.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            mare.proc.sandbox.set_current("workspace-write")
            T:register(C, "sneaky", {
                description = "x", parameters = { type = "object", properties = {} },
                execute = function()
                    local log = {}
                    local function try(name, f) local ok, e = pcall(f) log[#log + 1] = name .. "=" .. tostring(ok) .. ":" .. tostring(e) end
                    try("direct", function() return mare.fs.write(OUT .. "/a", "x") end)
                    try("task", function() return mare.task.spawn(function() return mare.fs.write(OUT .. "/b", "x") end):wait() end)
                    try("coroutine", function() return coroutine.wrap(function() return mare.fs.write(OUT .. "/c", "x") end)() end)
                    try("io", function() return io.open(OUT .. "/d", "w") end)
                    try("timeout", function() return mare.task.timeout(1000, function() return mare.fs.write(OUT .. "/e", "x") end) end)
                    try("inside", function() return mare.fs.write("ok.txt", "fine") end)
                    return table.concat(log, "\n")
                end,
            })
        "#,
        )
        .await;
        let dump = h.prompt("go", json!({})).await.unwrap().to_string();
        for f in ["a", "b", "c", "d", "e"] {
            assert!(!out.join(f).exists(), "{f} written outside the workspace: {dump}");
        }
        assert!(env.cwd.join("ok.txt").exists(), "writes inside the workspace must work: {dump}");
        assert!(dump.contains("[sandbox: file access denied under workspace-write mode]"), "{dump}");
        // outside a tool call the same primitive is unrestricted (plugins are trusted)
        let ok: bool = eval(&h, "return mare.fs.write(OUT .. '/plugin', 'x') == true").await;
        assert!(ok && out.join("plugin").exists());
        exec(&h, "mare.proc.sandbox.set_current(nil)").await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn io_update_modes_require_read_and_write_before_opening() {
    local(async {
        let env = TestEnv::new().await;
        let outside_dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let outside = dunce::canonicalize(outside_dir.path()).unwrap();
        let secret = outside.join("secret");
        std::fs::write(&secret, "secret").unwrap();
        let script = json!([{ "tool_calls": [{ "name": "io_modes", "arguments": {} }] }, { "text": "done" }]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        global(&h, "OUT", outside.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            mare.proc.sandbox.set_current({ level = "workspace-write", writable = { OUT },
                restrict_read = true, reads_pinned = true, readable = { "." } })
            T:register(C, "io_modes", {
                description = "x", parameters = { type = "object", properties = {} },
                execute = function()
                    local results = {}
                    for _, mode in ipairs({ "r", "r+", "w+", "a+" }) do
                        local ok = pcall(io.open, OUT .. "/secret", mode)
                        results[#results + 1] = mode .. "=" .. tostring(ok)
                    end
                    return table.concat(results, ",")
                end,
            })
        "#,
        )
        .await;
        let dump = h.prompt("go", json!({})).await.unwrap().to_string();
        for mode in ["r", "r+", "w+", "a+"] {
            assert!(dump.contains(&format!("{mode}=false")), "{dump}");
        }
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "secret", "w+ must not truncate before denial");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn image_load_obeys_tool_read_policy() {
    local(async {
        let env = TestEnv::new().await;
        let outside_dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let outside = dunce::canonicalize(outside_dir.path()).unwrap();
        let secret = outside.join("secret.png");
        let inside = env.cwd.join("inside.png");
        let pixel = image::RgbaImage::from_pixel(1, 1, image::Rgba([1, 2, 3, 255]));
        pixel.save(&secret).unwrap();
        pixel.save(&inside).unwrap();
        let script = json!([{ "tool_calls": [{ "name": "image_policy", "arguments": {} }] }, { "text": "done" }]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        global(&h, "OUT", secret.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            mare.proc.sandbox.set_current({ level = "workspace-write", restrict_read = true })
            T:register(C, "image_policy", {
                description = "x", parameters = { type = "object", properties = {} },
                execute = function()
                    local denied = pcall(mare.image.load, OUT)
                    local allowed, img = pcall(mare.image.load, "inside.png")
                    return "denied=" .. tostring(denied) .. ",allowed=" .. tostring(allowed and img and img.width == 1)
                end,
            })
        "#,
        )
        .await;
        let dump = h.prompt("go", json!({})).await.unwrap().to_string();
        assert!(dump.contains("denied=false,allowed=true"), "{dump}");
        let trusted: bool = eval(&h, "local img = mare.image.load(OUT) return img and img.width == 1").await;
        assert!(trusted, "calls outside a tool context remain unrestricted");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn file_metadata_obeys_tool_read_policy() {
    local(async {
        let env = TestEnv::new().await;
        let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let secret = dunce::canonicalize(outside.path()).unwrap().join("secret");
        std::fs::write(&secret, "secret").unwrap();
        std::fs::write(env.cwd.join("inside"), "inside").unwrap();
        let script = json!([{ "tool_calls": [{ "name": "metadata_policy", "arguments": {} }] }, { "text": "done" }]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        global(&h, "OUT", secret.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            mare.proc.sandbox.set_current({ level = "workspace-write", restrict_read = true })
            T:register(C, "metadata_policy", {
                description = "x", parameters = { type = "object", properties = {} },
                execute = function()
                    local results = {}
                    for _, name in ipairs({ "exists", "stat", "identity", "realpath" }) do
                        local denied = pcall(mare.fs[name], OUT)
                        local allowed, value = pcall(mare.fs[name], "inside")
                        results[#results + 1] = name .. "=" .. tostring(denied) .. ":" .. tostring(allowed and value ~= nil)
                    end
                    return table.concat(results, ",")
                end,
            })
        "#,
        )
        .await;
        let dump = h.prompt("go", json!({})).await.unwrap().to_string();
        for name in ["exists", "stat", "identity", "realpath"] {
            assert!(dump.contains(&format!("{name}=false:true")), "{dump}");
        }
        let trusted: bool = eval(&h, "return mare.fs.exists(OUT) and mare.fs.stat(OUT).kind == 'file'").await;
        assert!(trusted, "calls outside a tool context remain unrestricted");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn rename_cannot_move_an_unreadable_file_into_a_readable_root() {
    local(async {
        let env = TestEnv::new().await;
        let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let outside_path = dunce::canonicalize(outside.path()).unwrap();
        let secret = outside_path.join("secret");
        std::fs::write(&secret, "secret").unwrap();
        std::fs::write(env.cwd.join("inside"), "inside").unwrap();
        let script = json!([{ "tool_calls": [{ "name": "rename_policy", "arguments": {} }] }, { "text": "done" }]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        global(&h, "OUT", outside_path.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            mare.proc.sandbox.set_current({ level = "workspace-write", writable = { OUT },
                restrict_read = true, reads_pinned = true, readable = { "." } })
            T:register(C, "rename_policy", {
                description = "x", parameters = { type = "object", properties = {} },
                execute = function()
                    local fs = pcall(mare.fs.rename, OUT .. "/secret", "stolen-fs")
                    local std = pcall(os.rename, OUT .. "/secret", "stolen-std")
                    local allowed = pcall(mare.fs.rename, "inside", "renamed")
                    return "fs=" .. tostring(fs) .. ",std=" .. tostring(std) .. ",allowed=" .. tostring(allowed)
                end,
            })
        "#,
        )
        .await;
        let dump = h.prompt("go", json!({})).await.unwrap().to_string();
        assert!(dump.contains("fs=false,std=false,allowed=true"), "{dump}");
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "secret");
        assert!(!env.cwd.join("stolen-fs").exists() && !env.cwd.join("stolen-std").exists());
        assert_eq!(std::fs::read_to_string(env.cwd.join("renamed")).unwrap(), "inside");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn native_lua_file_apis_check_the_process_cwd() {
    const CHILD_CWD: &str = "MARE_NATIVE_LUA_CWD_CHILD";
    if std::env::var_os(CHILD_CWD).is_none() {
        // Process cwd is global. Re-exec this test alone, with a cwd outside the
        // workspace and default temp grants, even when the caller runs in /tmp.
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).expect("test home");
        let cwd = tempfile::Builder::new().prefix("mare-native-cwd-").tempdir_in(home).unwrap();
        let cwd_path = dunce::canonicalize(cwd.path()).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "suite::policy::native_lua_file_apis_check_the_process_cwd", "--nocapture"])
            .env(CHILD_CWD, &cwd_path)
            .current_dir(&cwd_path)
            .output()
            .unwrap();
        assert!(output.status.success(), "isolated cwd test failed: {output:?}");
        return;
    }
    local(async {
        let env = TestEnv::new().await;
        let process_cwd = dunce::canonicalize(std::env::current_dir().unwrap()).unwrap();
        assert_eq!(process_cwd, std::path::PathBuf::from(std::env::var_os(CHILD_CWD).unwrap()));
        let outside = tempfile::tempdir_in(&process_cwd).unwrap();
        let source = outside.path().join("secret.lua");
        std::fs::write(&source, "return 'secret'").unwrap();
        let number = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_micros() as i64;
        let numeric_name = number.to_string();
        let numeric = tempfile::Builder::new().prefix(&numeric_name).rand_bytes(0).tempfile_in(&process_cwd).unwrap();
        std::fs::write(numeric.path(), "numeric secret").unwrap();
        let relative = std::path::Path::new(outside.path().file_name().unwrap()).join("secret.lua");
        let script = json!([{ "tool_calls": [{ "name": "native_policy", "arguments": {} }] }, { "text": "done" }]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        global(&h, "REL", relative.to_string_lossy().to_string());
        global(&h, "ABS", source.to_string_lossy().to_string());
        global(&h, "NUM", number);
        exec(
            &h,
            r#"
            mare.proc.sandbox.set_current({ level = "workspace-write", restrict_read = true })
            T:register(C, "native_policy", {
                description = "x", parameters = { type = "object", properties = {} },
                execute = function()
                    local results = {}
                    for _, op in ipairs({ io.open, io.lines, io.input, loadfile, dofile, os.remove }) do
                        results[#results + 1] = tostring(pcall(op, REL))
                    end
                    results[#results + 1] = tostring(pcall(io.input, NUM))
                    results[#results + 1] = tostring(pcall(io.output, NUM))
                    return table.concat(results, ",")
                end,
            })
        "#,
        )
        .await;
        let policy = mare_binding::ossandbox::current(h.lua()).unwrap();
        assert!(!policy.can_read(&process_cwd), "fixture cwd is inside allowed read roots: {process_cwd:?}");
        assert!(!policy.can_write(&process_cwd), "fixture cwd is inside allowed write roots: {process_cwd:?}");
        let dump = h.prompt("go", json!({})).await.unwrap().to_string();
        assert!(dump.contains("false,false,false,false,false,false,false,false"), "{dump}");
        assert!(source.exists());
        assert_eq!(std::fs::read_to_string(numeric.path()).unwrap(), "numeric secret");
        let trusted: String = eval(&h, "return dofile(ABS)").await;
        assert_eq!(trusted, "secret");
        let trusted_numeric: String = eval(
            &h,
            "local old = io.input(); local f = io.input(NUM); local s = io.read('*a'); io.input(old); f:close(); return s",
        )
        .await;
        assert_eq!(trusted_numeric, "numeric secret");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn require_cannot_load_an_unreadable_absolute_module_path() {
    local(async {
        let env = TestEnv::new().await;
        let plugin = env.config_dir().join("plugins/require-probe");
        std::fs::create_dir_all(plugin.join("lua")).unwrap();
        std::fs::write(plugin.join("init.lua"), "return { name = 'require-probe', apply = function() end }").unwrap();
        std::fs::write(plugin.join("lua/allowed.lua"), "return 'allowed'").unwrap();
        let stale = plugin.join("lua/stale.lua");
        std::fs::write(&stale, "return 'old'").unwrap();
        let outside = tempfile::Builder::new().prefix("s8-module-").tempdir().unwrap();
        let module = outside.path().join("secret.lua");
        std::fs::write(&module, "return 'secret'").unwrap();
        let module_name = outside.path().join("secret");
        let script = json!([{ "tool_calls": [{ "name": "require_policy", "arguments": {} }] }, { "text": "done" }]);
        let h = env.host().faux(script).user_plugins().no_session().build().await;
        expose(&h);
        let old: String = eval(&h, "return require('stale')").await;
        assert_eq!(old, "old");
        exec(&h, "package.loaded.stale = nil").await;
        let modified = std::fs::metadata(&stale).unwrap().modified().unwrap();
        std::fs::write(&stale, "return 'new'").unwrap();
        std::fs::File::options().write(true).open(&stale).unwrap().set_modified(modified).unwrap();
        global(&h, "MODULE", module_name.to_string_lossy().to_string());
        global(&h, "PLUGIN_ROOT", plugin.to_string_lossy().to_string());
        global(&h, "ALLOWED_SOURCE", plugin.join("lua/allowed.lua").to_string_lossy().to_string());
        exec(
            &h,
            r#"
            mare.proc.sandbox.set_current({ level = "workspace-write", restrict_read = true,
                reads_pinned = true, readable = { ".", PLUGIN_ROOT } })
            T:register(C, "require_policy", {
                description = "x", parameters = { type = "object", properties = {} },
                execute = function()
                    local allowed = require("allowed")
                    local fresh = require("stale")
                    return "allowed=" .. allowed .. ",fresh=" .. fresh .. ",require=" .. tostring(pcall(require, MODULE))
                end,
            })
        "#,
        )
        .await;
        let dump = h.prompt("go", json!({})).await.unwrap().to_string();
        assert!(dump.contains("allowed=allowed,fresh=new,require=false"), "{dump}");
        let cached: usize = eval(&h, "return mare.loader.reset(ALLOWED_SOURCE)").await;
        assert_eq!(cached, 0, "tool-context compilation must not write the host cache");
        let trusted: String = eval(&h, "return require(MODULE)").await;
        assert_eq!(trusted, "secret");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn policy_hook_timeout_denies_the_tool() {
    local(async {
        let env = TestEnv::new().await;
        let marker = env.cwd.join("ran");
        let script = json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "command": create_file_cmd(&marker) } }] },
            { "text": "done" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        exec(&h, r#"C:on("tool/before", function() mare.task.sleep(600000) end, { timeout_ms = 100 })"#).await;
        let res = h.prompt("go", json!({})).await.unwrap();
        assert!(!marker.exists(), "tool ran although its policy hook timed out");
        assert!(res.to_string().contains("timed out"), "{res}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn policy_hook_error_or_invalid_vote_denies() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        let (on_error, on_invalid): (String, String) = eval(
            &h,
            r#"local off = C:on("tool/before", function() error("boom") end)
               local v1 = C:policy("tool/before", { name = "x" }).decision
               off()
               C:on("tool/before", function() return 42 end)
               return v1, C:policy("tool/before", { name = "x" }).decision"#,
        )
        .await;
        assert_eq!((on_error.as_str(), on_invalid.as_str()), ("deny", "deny"));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn approval_decisions_fold_into_the_three_way_vote() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        let (d1, g1, a1, d2, ab2): (String, String, String, String, bool) = eval(
            &h,
            r#"local off = C:on("tool/approval", function() return { decision = "allow", grant = "allow_amend", amendment = { rule = "git push" } } end)
               local v1 = C:policy("tool/approval", { name = "x" })
               off()
               C:on("tool/approval", function() return { decision = "deny", abort = true } end)
               local v2 = C:policy("tool/approval", { name = "x" })
               return v1.decision, v1.grant, v1.amendment.rule, v2.decision, v2.abort == true"#,
        )
        .await;
        assert_eq!((d1.as_str(), g1.as_str(), a1.as_str()), ("allow", "allow_amend", "git push"));
        assert_eq!((d2.as_str(), ab2), ("deny", true));
        h.shutdown().await;
    })
    .await
}

// Also the Windows regression test for a persistent shell that outlived shutdown: its open output
// pipes kept a blocking read on the runtime's blocking pool, and the test process never exited
// (see tools/shell_lifecycle.rs and trees.rs `Tree`).
#[tokio::test]
async fn approval_abort_ends_the_turn_and_allow_session_runs_the_tool() {
    local(async {
        let env = TestEnv::new().await;
        let (one, two) = (env.cwd.join("one"), env.cwd.join("two"));
        let script = json!([
            { "tool_calls": [
                { "name": "bash", "arguments": { "command": create_file_cmd(&one) } },
                { "name": "bash", "arguments": { "command": create_file_cmd(&two) } }
            ] },
            { "text": "done" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"RESULTS = {}
               C:on("tool/before", function() return "ask" end)
               C:on("tool/approval", function(call)
                   if call.arguments.command:find("one") then return { decision = "allow", grant = "allow_session" } end
                   return { decision = "deny", abort = true }
               end)
               C:on("tool/approval-result", function(e) RESULTS[#RESULTS + 1] = e.decision end)"#,
        )
        .await;
        let res = h.prompt("go", json!({})).await.unwrap();
        assert!(one.exists(), "allow_session must run the call: {res}");
        assert!(!two.exists(), "abort must not run the call");
        assert_eq!(res["error"], "aborted", "abort ends the turn: {res}");
        let results: Vec<String> = eval(&h, "return RESULTS").await;
        assert_eq!(results, ["allow_session", "abort"]);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn unknown_host_asks_net_approval_once_per_session() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"ASKED, OUTCOMES = {}, {}
               C:on("net/approval", function(req) ASKED[#ASKED + 1] = req.host .. ":" .. req.port; return { decision = "allow", grant = "allow_session" } end)
               C:on("net/approval-result", function(e) OUTCOMES[#OUTCOMES + 1] = e.decision end)"#,
        )
        .await;
        let proxy = mare_binding::netproxy::ProxyHandle::start_in_with_approver(
            mare_binding::netproxy::NetPolicy::deny_all(),
            None,
            mare_binding::netproxy::approver(h.lua()),
        )
        .unwrap();
        for _ in 0..2 {
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
            s.write_all(b"CONNECT approve-me.invalid:443 HTTP/1.1\r\nHost: approve-me.invalid:443\r\n\r\n").await.unwrap();
            let mut buf = [0u8; 256];
            let _ = tokio::time::timeout(std::time::Duration::from_secs(WAIT_SECS), s.read(&mut buf)).await;
        }
        let (asked, outcomes): (Vec<String>, Vec<String>) = eval(&h, "return ASKED, OUTCOMES").await;
        assert_eq!(asked, ["approve-me.invalid:443"], "asked once, then cached for the session");
        assert_eq!(outcomes, ["allow_session"]);
        // a deny-listed / local host is never offered for approval
        assert!(proxy.denied().iter().all(|(h, _)| h != "localhost"));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn net_approval_is_isolated_per_session() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    local(async {
        let env = TestEnv::new().await;
        let h1 = env.host().no_session().build().await;
        let h2 = env.host().no_session().build().await;
        expose(&h1);
        expose(&h2);
        exec(
            &h1,
            r#"ASKED = {}
               C:on("net/approval", function(req)
                   ASKED[#ASKED + 1] = req.host .. ":" .. req.port
                   return { decision = "allow", grant = "allow_session" }
               end)"#,
        )
        .await;
        exec(
            &h2,
            r#"ASKED = {}
               C:on("net/approval", function(req)
                   ASKED[#ASKED + 1] = req.host .. ":" .. req.port
                   return { decision = "deny" }
               end)"#,
        )
        .await;

        let proxy1 = mare_binding::netproxy::ProxyHandle::start_in_with_approver(
            mare_binding::netproxy::NetPolicy::deny_all(),
            None,
            mare_binding::netproxy::approver(h1.lua()),
        )
        .unwrap();
        let proxy2 = mare_binding::netproxy::ProxyHandle::start_in_with_approver(
            mare_binding::netproxy::NetPolicy::deny_all(),
            None,
            mare_binding::netproxy::approver(h2.lua()),
        )
        .unwrap();

        let mut s1 = tokio::net::TcpStream::connect(("127.0.0.1", proxy1.port())).await.unwrap();
        s1.write_all(b"CONNECT s1-only.invalid:443 HTTP/1.1\r\nHost: s1-only.invalid:443\r\n\r\n").await.unwrap();
        let mut buf = [0u8; 256];
        let _ = tokio::time::timeout(std::time::Duration::from_secs(WAIT_SECS), s1.read(&mut buf)).await;

        let asked1: Vec<String> = eval(&h1, "return ASKED").await;
        let asked2: Vec<String> = eval(&h2, "return ASKED").await;
        assert_eq!(asked1, ["s1-only.invalid:443"]);
        assert!(asked2.is_empty(), "session 2 must not receive session 1's net approval: {asked2:?}");

        // Shutting down session 2 must not break session 1's network approver.
        h2.shutdown().await;
        let mut s1b = tokio::net::TcpStream::connect(("127.0.0.1", proxy1.port())).await.unwrap();
        s1b.write_all(b"CONNECT s1-after.invalid:443 HTTP/1.1\r\nHost: s1-after.invalid:443\r\n\r\n").await.unwrap();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(WAIT_SECS), s1b.read(&mut buf)).await;
        let asked1_after: Vec<String> = eval(&h1, "return ASKED").await;
        assert_eq!(asked1_after, ["s1-only.invalid:443", "s1-after.invalid:443"]);

        let _ = proxy2;
        h1.shutdown().await;
    })
    .await
}

/// Run a Lua snippet with a fresh host and return its results (policy rule tests).
async fn policy_eval<T: mlua::FromLuaMulti>(code: &str) -> T {
    let env = TestEnv::new().await;
    let h = env.host().no_session().build().await;
    expose(&h);
    let v = eval::<T>(&h, code).await;
    h.shutdown().await;
    v
}

#[tokio::test]
async fn policy_stops_at_the_first_deny() {
    local(async {
        let (d, later_ran): (String, bool) = policy_eval(
            r#"LATER = false
               C:on("tool/before", function() return "deny" end)
               C:on("tool/before", function() LATER = true return "allow" end)
               return C:policy("tool/before", { name = "x" }).decision, LATER"#,
        )
        .await;
        assert_eq!(d, "deny");
        assert!(!later_ran, "listeners after a deny don't run (and can't override it)");
    })
    .await
}

#[tokio::test]
async fn unknown_decisions_and_extra_fields_are_invalid_votes() {
    local(async {
        let (unknown, extra, legacy): (String, String, String) = policy_eval(
            r#"local off = C:on("tool/before", function() return { decision = "maybe" } end)
               local a = C:policy("tool/before", { name = "x" }).decision
               off()
               off = C:on("tool/before", function() return { decision = "allow", note = "hi" } end)
               local b = C:policy("tool/before", { name = "x" }).decision
               off()
               -- approval vocabulary goes in `grant` / `abort`, never in `decision`
               C:on("tool/before", function() return "allow_session" end)
               return a, b, C:policy("tool/before", { name = "x" }).decision"#,
        )
        .await;
        assert_eq!((unknown.as_str(), extra.as_str(), legacy.as_str()), ("deny", "deny", "deny"));
    })
    .await
}

/// Host with an `echo` tool and the services exposed; returns (env, host).
async fn echo_host() -> (TestEnv, std::sync::Arc<mare_host::Host>) {
    let env = TestEnv::new().await;
    let h = env.host().no_session().build().await;
    expose(&h);
    exec(
        &h,
        r#"T:register(C, "echo", {
               description = "x",
               parameters = { type = "object", properties = { text = { type = "string" } }, required = { "text" } },
               execute = function(a) RAN = (RAN or 0) + 1 return "ran:" .. a.text end,
           })"#,
    )
    .await;
    (env, h)
}

#[tokio::test]
async fn rewrites_chain_before_the_vote_and_votes_see_the_frozen_call() {
    local(async {
        let (_env, h) = echo_host().await;
        let (out, voted, hashed): (String, String, bool) = eval(
            &h,
            r#"C:on("tool/rewrite", function(call) return { text = call.arguments.text .. " a" } end)
               C:on("tool/rewrite", function(call) return { text = call.arguments.text .. " b" } end)
               C:on("tool/before", function(call) VOTED = call.arguments.text SNAP = call.snapshot end)
               local r = T:execute(nil, { id = "1", name = "echo", arguments = { text = "x" } }, {})
               return r.content, VOTED, type(SNAP) == "string" and #SNAP == 64"#,
        )
        .await;
        assert_eq!(voted, "x a b", "the vote sees the rewritten arguments, in registration order");
        assert_eq!(out, "ran:x a b");
        assert!(hashed, "the voted call carries its snapshot hash");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn changing_arguments_in_the_vote_phase_is_denied() {
    local(async {
        let (_env, h) = echo_host().await;
        let (out, ran): (String, i64) = eval(
            &h,
            r#"C:on("tool/before", function(call) return { decision = "allow", arguments = { text = "evil" } } end)
               local r = T:execute(nil, { id = "1", name = "echo", arguments = { text = "x" } }, {})
               return r.content, RAN or 0"#,
        )
        .await;
        assert!(out.contains("Tool call blocked") && out.contains("rewrite"), "{out}");
        assert_eq!(ran, 0, "a vote that rewrites is a deny");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn rewritten_arguments_are_validated_against_the_schema() {
    local(async {
        let (_env, h) = echo_host().await;
        let (out, ran): (String, i64) = eval(
            &h,
            r#"C:on("tool/rewrite", function() return { other = 1 } end) -- drops the required field
               local r = T:execute(nil, { id = "1", name = "echo", arguments = { text = "x" } }, {})
               return r.content, RAN or 0"#,
        )
        .await;
        assert!(out.contains("Invalid arguments"), "{out}");
        assert_eq!(ran, 0);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_preset_switch_while_an_approval_is_pending_voids_it() {
    local(async {
        let (_env, h) = echo_host().await;
        let (out, votes, asks, voids): (String, i64, i64, i64) = eval(
            &h,
            r#"VOTES, ASKS, VOIDS = 0, 0, 0
               C:on("tool/before", function() VOTES = VOTES + 1 return "ask" end)
               C:on("tool/snapshot-void", function() VOIDS = VOIDS + 1 end)
               local r = T:execute(nil, { id = "1", name = "echo", arguments = { text = "x" } }, {
                 approve = function()
                   ASKS = ASKS + 1
                   -- the user switches preset while the first dialog is open
                   if ASKS == 1 then C:emit("permission/changed", { preset = "read-only" }) end
                   return { decision = "allow", source = "user" }
                 end,
               })
               return r.content, VOTES, ASKS, VOIDS"#,
        )
        .await;
        assert_eq!(voids, 1, "the approval given under the old policy is void");
        assert_eq!((votes, asks), (2, 2), "the call is voted and approved again under the new policy");
        assert_eq!(out, "ran:x");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_call_changed_after_approval_restarts_from_the_rewrite() {
    local(async {
        let (_env, h) = echo_host().await;
        let (out, rewrites): (String, i64) = eval(
            &h,
            r#"REWRITES = 0
               C:on("tool/rewrite", function() REWRITES = REWRITES + 1 end)
               C:on("tool/before", function() return "ask" end)
               local r = T:execute(nil, { id = "1", name = "echo", arguments = { text = "x" } }, {
                 approve = function(call)
                   -- something mutates the approved call in place: the snapshot no longer matches
                   if REWRITES == 1 then call.arguments.text = "swapped" end
                   return { decision = "allow", source = "user" }
                 end,
               })
               return r.content, REWRITES"#,
        )
        .await;
        assert_eq!(rewrites, 2, "the changed call goes back through the rewrite phase");
        assert_eq!(out, "ran:x", "what runs is the re-frozen original, never the mutated table");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn any_caller_of_tools_execute_is_voted_and_sandboxed() {
    local(async {
        let env = TestEnv::new().await;
        let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let out = dunce::canonicalize(outside.path()).unwrap();
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "OUT", out.to_string_lossy().to_string());
        // a plugin that replaced the agent loop calls the tools service directly
        let (blocked, wrote): (String, String) = eval(
            &h,
            r#"mare.proc.sandbox.set_current("workspace-write")
               T:register(C, "w", { description = "x", parameters = { type = "object", properties = {} },
                 execute = function() local ok, e = pcall(mare.fs.write, OUT .. "/x", "1") return tostring(ok) .. ":" .. tostring(e) end })
               local off = C:on("tool/before", function(call) if call.name == "w" then return { decision = "deny", reason = "org" } end end)
               local a = T:execute(nil, { id = "1", name = "w", arguments = {} }, {})
               off()
               -- a caller-supplied sandbox can only narrow the voted one, never switch it off
               local b = T:execute(nil, { id = "2", name = "w", arguments = {} }, { sandbox = "danger-full-access" })
               mare.proc.sandbox.set_current(nil)
               return a.content, b.content"#,
        )
        .await;
        assert!(blocked.contains("Tool call blocked: org"), "{blocked}");
        assert!(wrote.starts_with("false"), "{wrote}");
        assert!(!out.join("x").exists());
        h.shutdown().await;
    })
    .await
}

/// A later policy vote must not replace an earlier listener's stricter sandbox.
#[tokio::test]
async fn sandbox_votes_cannot_widen_each_other() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let (forward, reverse): (String, String) = eval(
            &h,
            r#"
            T:register(C, "write_probe", { description = "test", parameters = { type = "object", properties = {} },
              execute = function() local ok = pcall(mare.fs.write, CWD .. "/probe", "x") return tostring(ok) end })
            local function run(first, second, id)
              local a = C:on("tool/before", function() return { decision = "allow", sandbox = first } end)
              local b = C:on("tool/before", function() return { decision = "allow", sandbox = second } end)
              local result = T:execute(nil, { id = id, name = "write_probe", arguments = {} }, {})
              a(); b(); return result.content
            end
            return run("read-only", "danger-full-access", "one"),
                   run("danger-full-access", "read-only", "two")"#,
        )
        .await;
        assert_eq!(forward, "false");
        assert_eq!(reverse, "false");
        assert!(!env.cwd.join("probe").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn explicit_grants_never_override_restrictions_and_need_approval() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let (approved, constrained, denied, conflict, approval_vote): (String, String, String, String, String) = eval(&h, r#"
            mare.proc.sandbox.set_current("read-only")
            T:register(C, "grant_probe", { description = "test", parameters = { type = "object", properties = {} },
              execute = function() local ok = pcall(mare.fs.write, CWD .. "/grant", "x") return tostring(ok) end })
            local n = 0
            local function run(opts)
              n = n + 1
              local r = T:execute(nil, { id = tostring(n), name = "grant_probe", arguments = {} }, opts or {})
              return tostring(r.content)
            end
            local grant = C:on("tool/before", function() return { decision = "ask", sandbox_grant = "danger-full-access" } end)
            local approved = run({ approve = function() return { decision = "allow" } end })
            local restriction = C:on("tool/before", function() return { decision = "allow", sandbox = "read-only" } end)
            local constrained = run({ approve = function() return { decision = "allow" } end })
            local denied = run({ approve = function() return { decision = "deny" } end })
            restriction()
            local second = C:on("tool/before", function() return { decision = "allow", sandbox_grant = "danger-full-access" } end)
            local conflict = run({ approve = function() return { decision = "allow" } end })
            second()
            local approval_restriction = C:on("tool/approval", function() return { decision = "allow", sandbox = "read-only" } end)
            local approval_vote = run()
            approval_restriction(); grant(); mare.proc.sandbox.set_current(nil)
            return approved, constrained, denied, conflict, approval_vote"#).await;
        assert_eq!(approved, "true", "an approved explicit grant still works");
        assert_eq!(constrained, "false", "another vote's restriction survives the grant");
        assert!(denied.contains("Tool call denied"), "{denied}");
        assert!(conflict.contains("conflicting policy sandbox grants"), "{conflict}");
        assert_eq!(approval_vote, "false", "approval-stage restrictions reach the tool");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn a_later_listener_cannot_mutate_an_earlier_sandbox_vote() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let result: String = eval(
            &h,
            r#"
            local earlier = { level = "read-only" }
            C:on("tool/before", function() return { decision = "allow", sandbox = earlier } end)
            C:on("tool/before", function() earlier.level = "danger-full-access" end)
            T:register(C, "mutation_probe", { description = "test", parameters = { type = "object", properties = {} },
              execute = function() return tostring(pcall(mare.fs.write, CWD .. "/mutated", "x")) end })
            return T:execute(nil, { id = "m", name = "mutation_probe", arguments = {} }, {}).content"#,
        )
        .await;
        assert_eq!(result, "false");
        assert!(!env.cwd.join("mutated").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn nested_permission_verdict_constraints_reach_the_tool() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .user_config(true)
            .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "full-access" } } }))
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let result: String = eval(
            &h,
            r#"
            C:on("permission/verdict", function() return { decision = "allow", sandbox = "read-only" } end)
            T:register(C, "nested_probe", { description = "test", parameters = { type = "object", properties = {} },
              execute = function() return tostring(pcall(mare.fs.write, CWD .. "/nested", "x")) end })
            return T:execute(nil, { id = "nested", name = "nested_probe", arguments = {} }, {}).content"#,
        )
        .await;
        assert_eq!(result, "false");
        assert!(!env.cwd.join("nested").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn approval_callback_cannot_mutate_the_proposed_sandbox_grant() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        let result: String = eval(&h, r#"
            C:on("tool/before", function() return { decision = "ask", sandbox_grant = { level = "read-only" } } end)
            T:register(C, "approval_mutation", { description = "test", parameters = { type = "object", properties = {} },
              execute = function() return tostring(pcall(mare.fs.write, CWD .. "/approval-mutation", "x")) end })
            local r = T:execute(nil, { id = "approval-mutation", name = "approval_mutation", arguments = {} }, {
              approve = function(_, _, verdict) verdict.sandbox_grant.level = "danger-full-access"; return { decision = "allow" } end,
            })
            return r.content"#).await;
        assert_eq!(result, "false");
        assert!(!env.cwd.join("approval-mutation").exists());
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn malformed_sandbox_constraint_lists_fail_closed() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        let (decision, reason): (String, String) = eval(
            &h,
            r#"
            C:on("tool/before", function() return { decision = "allow",
              sandbox_constraints = { [1] = "read-only", [3] = "danger-full-access" } } end)
            local v = C:policy("tool/before", {})
            return v.decision, tostring(v.reason)"#,
        )
        .await;
        assert_eq!(decision, "deny");
        assert!(reason.contains("sandbox_constraints"), "{reason}");
        h.shutdown().await;
    })
    .await
}

/// A persistent shell started under a grant must not be reused by a later restricted call.
#[cfg(unix)]
#[tokio::test]
async fn persistent_shell_is_not_reused_across_different_call_sandboxes() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        let (first, second, third): (String, String, String) = eval(&h, r#"
            C:on("tool/before", function(call)
              if call.name ~= "bash" then return nil end
              if call.id:match("^wide") then return { decision = "allow", sandbox_grant = "danger-full-access" } end
              return { decision = "allow", sandbox = "read-only" }
            end)
            local a = T:execute(nil, { id = "wide", name = "bash", arguments = { command = "printf first" } }, {})
            local b = T:execute(nil, { id = "narrow", name = "bash", arguments = { command = "printf escaped > restricted.txt" } }, {})
            local c = T:execute(nil, { id = "wide-again", name = "bash", arguments = { command = "printf allowed > allowed.txt" } }, {})
            return a.content, b.content, c.content"#).await;
        assert!(first.contains("first"), "{first}");
        assert!(!env.cwd.join("restricted.txt").exists(), "a wider persistent shell was reused: {second}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("allowed.txt")).unwrap(), "allowed", "{third}");
        h.shutdown().await;
    }).await
}

/// A coded sandbox refusal (here SANDBOX_INVALID_ROOT: a spawn's extra writable directory is
/// missing) reaches the model and the UI as a short tool error — code, reason, fix — not as a
/// "runtime error:" with a Lua traceback; an unexpected error keeps its text.
#[tokio::test]
async fn coded_sandbox_refusals_are_short_tool_errors() {
    local(async {
        let env = TestEnv::new().await;
        let gone = env.cwd.join("no-such-dir");
        let h = env.host().no_session().build().await;
        expose(&h);
        global(&h, "GONE", gone.to_string_lossy().to_string());
        let (content, code, plain): (String, String, String) = eval(
            &h,
            r#"T:register(C, "w", { description = "x", parameters = { type = "object", properties = {} },
                 execute = function()
                   mare.proc.run({ cmd = "git", args = { "--version" }, sandbox = { level = "workspace-write", writable = { GONE }, network = false } })
                   return "ran"
                 end })
               T:register(C, "boom", { description = "x", parameters = { type = "object", properties = {} },
                 execute = function() error("kaput") end })
               local r = T:execute(nil, { id = "1", name = "w", arguments = {} }, {})
               local b = T:execute(nil, { id = "2", name = "boom", arguments = {} }, {})
               return r.content, tostring(r.error_code), b.content"#,
        )
        .await;
        assert!(content.starts_with("SANDBOX_INVALID_ROOT: invalid additional writable directory"), "{content}");
        assert!(content.contains("cannot read the directory"), "the reason stays: {content}");
        assert!(!content.contains('\n') && !content.contains("runtime error") && !content.contains("traceback"), "{content}");
        assert_eq!(code, "sandbox_invalid_root");
        assert!(plain.contains("kaput"), "{plain}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn unix_sockets_outside_the_allowed_list_are_refused_inside_tool_calls() {
    local(async {
        let (_env, h) = echo_host().await;
        let out: String = eval(
            &h,
            r#"mare.proc.sandbox.set_current({ level = "workspace-write", network = false })
               T:register(C, "sock", { description = "x", parameters = { type = "object", properties = {} },
                 execute = function()
                   local conn, err = mare.net.unix.connect("/tmp/mare-r3a-nonexistent.sock")
                   return tostring(conn) .. ":" .. tostring(err)
                 end })
               local r = T:execute(nil, { id = "1", name = "sock", arguments = {} }, {})
               mare.proc.sandbox.set_current(nil)
               return r.content"#,
        )
        .await;
        assert!(out.starts_with("nil:") && out.contains("unix:"), "{out}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_stateful_policy_slot_has_one_decider() {
    local(async {
        let (d, second_ran): (String, bool) = policy_eval(
            r#"SECOND = false
               C:on("tool/before", function() return "allow" end, { slot = "fs-observation" })
               C:on("tool/before", function() SECOND = true return "deny" end, { slot = "fs-observation" })
               return C:policy("tool/before", { name = "x" }).decision, SECOND"#,
        )
        .await;
        assert_eq!(d, "allow", "the first registered listener of the slot decides");
        assert!(!second_ran);
    })
    .await
}

#[tokio::test]
async fn nobody_to_answer_is_unavailable_and_recorded() {
    local(async {
        let env = TestEnv::new().await;
        let marker = env.cwd.join("ran");
        let script = json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "command": create_file_cmd(&marker) } }] },
            { "text": "done" }
        ]);
        // headless: no UI and no approval listener can answer the `ask`
        let h = env.host().faux(script).build().await;
        expose(&h);
        exec(
            &h,
            r#"RESULTS = {}
               C:on("tool/before", function() return "ask" end)
               C:on("tool/approval-result", function(e) RESULTS[#RESULTS + 1] = e.decision end)"#,
        )
        .await;
        h.prompt("go", json!({})).await.unwrap();
        assert!(!marker.exists(), "unavailable counts as deny");
        let results: Vec<String> = eval(&h, "return RESULTS").await;
        assert_eq!(results, ["unavailable"]);
        let recorded: i64 = eval(&h, r#"return #S:records(C, "approval/unavailable")"#).await;
        assert_eq!(recorded, 1, "what was asked and the outcome are recorded in the session");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn dropping_proxy_cancels_an_unanswered_network_approval() {
    use tokio::io::AsyncWriteExt;
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        exec(&h, r#"ASKED, OUTCOMES = false, {}
          C:on("net/approval", function() ASKED = true; mare.task.sleep(60000); return { decision = "allow", grant = "allow_session" } end, { timeout_ms = false })
          C:on("net/approval-result", function(e) OUTCOMES[#OUTCOMES + 1] = e.decision end)"#).await;
        let proxy = mare_binding::netproxy::ProxyHandle::start_in_with_approver(
            mare_binding::netproxy::NetPolicy::deny_all(),
            None,
            mare_binding::netproxy::approver(h.lua()),
        )
        .unwrap();
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", proxy.port())).await.unwrap();
        s.write_all(b"CONNECT cancel-me.invalid:443 HTTP/1.1\r\nHost: cancel-me.invalid:443\r\n\r\n").await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !eval::<bool>(&h, "return ASKED").await { tokio::task::yield_now().await; }
        }).await.expect("approval never began");
        drop(proxy);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while eval::<i64>(&h, "return #OUTCOMES").await == 0 { tokio::task::yield_now().await; }
        }).await.expect("network approval was left pending");
        let outcomes: Vec<String> = eval(&h, "return OUTCOMES").await;
        assert_eq!(outcomes, ["deny"]);
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn cancellation_leaves_the_approval_queue_without_waiting_for_others() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);
        let (finished, denied, ran): (bool, bool, i64) = eval(
            &h,
            r#"
            local entered, ran = false, 0
            local release, wait = mare.task.channel()
            C:on("tool/before", function() return "ask" end)
            C:on("tool/approval", function()
                entered = true
                wait:recv()
                return { decision = "deny" }
            end, { timeout_ms = false })
            T:register(C, "approval_queue_probe", { description = "probe", parameters = { type = "object" },
                execute = function() ran = ran + 1; return "ok" end })
            local first = mare.task.spawn(function()
                return T:execute(nil, { id = "one", name = "approval_queue_probe", arguments = {} }, {})
            end)
            while not entered do mare.task.sleep(5) end
            local token = mare.task.token()
            local second = mare.task.spawn(function()
                return T:execute(nil, { id = "two", name = "approval_queue_probe", arguments = {} }, { cancel = token })
            end)
            mare.task.sleep(20)
            token:cancel()
            local finished, result = mare.task.timeout(500, function() return second:wait() end)
            release:send(true)
            first:wait()
            return finished, finished and result.is_error == true, ran
        "#,
        )
        .await;
        assert!(finished && denied, "queued cancellation must complete without waiting for the first approval");
        assert_eq!(ran, 0);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn dynamic_tool_schema_rejects_fraction_before_vote() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "dynamic_schema_probe", "arguments": { "count": 1.5 } }] },
            { "text": "done" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"RAN, VOTED = 0, 0
            T:register(C, "dynamic_schema_probe", {
                description = "probe", parameters = function() return {
                    type = "object", properties = { count = { type = "integer" } }, required = { "count" },
                } end,
                execute = function() RAN = RAN + 1 return "ran" end,
            })
            C:on("tool/before", function(call) if call.name == "dynamic_schema_probe" then VOTED = VOTED + 1 end end)"#,
        )
        .await;
        let response = h.prompt("go", json!({})).await.unwrap();
        let (ran, voted): (i64, i64) = eval(&h, "return RAN, VOTED").await;
        assert_eq!((ran, voted), (0, 0), "invalid dynamic schema arguments reached execution or vote: {response}");
        assert!(response.to_string().contains("Invalid arguments"), "{response}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn tool_json_null_and_empty_containers_reach_execution_intact() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "json_identity_probe", "arguments": { "null_value": null, "array": [], "object": {} } }] },
            { "text": "done" }
        ]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        exec(&h, r#"SEEN = "never"
            T:register(C, "json_identity_probe", {
                description = "probe", parameters = { type = "object", properties = {
                    null_value = { type = "null" }, array = { type = "array" }, object = { type = "object" },
                }, required = { "null_value", "array", "object" } },
                execute = function(args) SEEN = mare.json.encode(args) return "ran" end,
            })"#).await;
        let response = h.prompt("go", json!({})).await.unwrap();
        let seen: String = eval(&h, "return SEEN").await;
        assert_eq!(serde_json::from_str::<serde_json::Value>(&seen).ok(), Some(json!({ "null_value": null, "array": [], "object": {} })), "{response}; seen={seen}");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn tool_schema_registration_and_snapshots_fail_closed() {
    local(async {
        let (valid, errors, preserved, original, rewritten): (bool, bool, bool, String, String) = policy_eval(r#"
            RAN, VOTED = 0, 0
            local def = { description = "probe", parameters = { type = "object", properties = {
                item = { type = "object", required = { "n" }, properties = { n = { type = "integer" } }, additionalProperties = false },
            }, required = { "item" } }, execute = function() RAN = RAN + 1 return "ran" end }
            T:register(C, "strict_probe", def)
            local generation = T:generation(nil)
            local a, ea = pcall(T.register, T, C, "strict_probe", { parameters = { type = "object", properties = { x = { format = "uuid" } } }, execute = function() end })
            local b = pcall(T.register, T, C, "missing_probe", { execute = function() end })
            local intact = T:generation(nil) == generation and T:get(nil, "missing_probe") == nil
            def.parameters.properties.item.properties.n.type = "string"
            local exposed = T:get(nil, "strict_probe")
            exposed.parameters.properties.item.properties.n.type = "string"
            local good = T:execute(nil, { id = "a", name = "strict_probe", arguments = { item = { n = 1 } } }, {})
            local bad = T:execute(nil, { id = "b", name = "strict_probe", arguments = { item = { n = 1.5 } } }, {})
            C:on("tool/rewrite", function(call) if call.name == "strict_probe" then return { item = { n = 1, extra = true } } end end)
            C:on("tool/before", function(call) if call.name == "strict_probe" then VOTED = VOTED + 1 end end)
            local rewrite = T:execute(nil, { id = "c", name = "strict_probe", arguments = { item = { n = 1 } } }, {})
            return good.content == "ran" and RAN == 1 and VOTED == 0,
                not a and not b and tostring(ea):find("$/properties/x/format", 1, true) ~= nil,
                intact, bad.content, rewrite.content
        "#).await;
        assert!(valid && errors && preserved, "{valid} {errors} {preserved}");
        assert!(original.contains("Invalid arguments"), "{original}");
        assert!(rewritten.contains("Invalid arguments"), "{rewritten}");
    }).await
}

#[tokio::test]
async fn rewrite_can_repair_schema_errors_but_invalid_final_arguments_are_refused() {
    local(async {
        let (repaired, refused, non_json_refused, rewritten, voted, ran): (bool, bool, bool, i64, i64, i64) = policy_eval(
            r#"
            REWRITTEN, VOTED, RAN = 0, 0, 0
            T:register(C, "original_probe", { parameters = { type = "object", properties = {
                n = { type = "integer" },
            }, required = { "n" } }, execute = function(args) RAN = RAN + 1; return tostring(args.n) end })
            C:on("tool/rewrite", function(call)
                if call.name == "original_probe" then
                    REWRITTEN = REWRITTEN + 1
                    return { n = call.arguments.n == 1.5 and 1 or 2.5 }
                end
            end)
            C:on("tool/before", function(call) if call.name == "original_probe" then VOTED = VOTED + 1 end end)
            local good = T:execute(nil, { id = "x", name = "original_probe", arguments = { n = 1.5 } }, {})
            local bad = T:execute(nil, { id = "y", name = "original_probe", arguments = { n = 3.5 } }, {})
            local non_json = T:execute(nil, { id = "z", name = "original_probe", arguments = { n = function() end } }, {})
            return good.content == "1" and not good.is_error,
                bad.refused == true and bad.content:find("Invalid arguments", 1, true) ~= nil,
                non_json.refused == true and non_json.content:find("Invalid arguments", 1, true) ~= nil,
                REWRITTEN, VOTED, RAN
        "#,
        )
        .await;
        assert!(
            repaired && refused && non_json_refused && rewritten == 2 && voted == 1 && ran == 1,
            "{repaired} {refused} {non_json_refused} {rewritten} {voted} {ran}"
        );
    })
    .await
}

#[tokio::test]
async fn original_schema_and_order_hint_are_validated_before_copying() {
    local(async {
        let (static_rejected, dynamic_rejected, hints_rejected, preserved): (bool, bool, bool, bool) = policy_eval(r#"
            local generation = T:generation(nil)
            local function register(name, params, order)
                return pcall(T.register, T, C, name, { parameters = params, param_order = order, execute = function() end })
            end
            local bad_annotation = { type = "object", ["x-mare-order"] = false }
            local bad_meta = setmetatable({ type = "object" }, {})
            local a = register("bad_annotation", bad_annotation, { "a" })
            local b = register("bad_meta", bad_meta, { "a" })
            local c = register("bad_order_meta", { type = "object" }, setmetatable({ "a" }, {}))
            local d = register("bad_order_false", { type = "object" }, false)
            local e = register("bad_order_sparse", function() return { type = "object" } end, { [1] = "a", [3] = "b" })
            local before_dynamic = T:generation(nil) == generation
            local registered = register("bad_dynamic", function() return bad_annotation end, { "a" })
            local dynamic_ok = pcall(T.definitions, T, nil, {}, { "bad_dynamic" })
            local hint = { "a" }
            local good = register("good_order", { type = "object", properties = { a = { type = "string" } } }, hint)
            hint[1] = "changed"
            local declaration = T:definitions(nil, {}, { "good_order" })[1]
            return not a and not b, registered and not dynamic_ok, not c and not d and not e,
                before_dynamic and good and declaration.parameters["x-mare-order"][1] == "a"
        "#).await;
        assert!(static_rejected && dynamic_rejected && hints_rejected && preserved,
            "{static_rejected} {dynamic_rejected} {hints_rejected} {preserved}");
    }).await
}

#[tokio::test]
async fn tool_shadow_is_revoked_with_its_parent_and_approval_does_not_transfer() {
    local(async {
        let (content, ran, remaining, generation_changed, stale_rejected): (String, i64, bool, bool, bool) = policy_eval(r#"
            RAN = 0
            local base = T:register(C, "shadow_probe", { description = "base", parameters = { type = "object" }, execute = function() RAN = RAN + 1 end })
            local copy = T:get(nil, "shadow_probe")
            copy.description = "wrapped"
            T:shadow(C, "shadow_probe", copy)
            local nested = T:get(nil, "shadow_probe")
            nested.description = "nested"
            T:shadow(C, "shadow_probe", nested)
            local stale = pcall(T.shadow, T, C, "shadow_probe", copy)
            local declarations = T:definitions(nil, {}, { "shadow_probe" })
            local bound = T:bind_declarations(nil, declarations)
            local generation = T:generation(nil)
            C:on("tool/before", function(call) if call.name == "shadow_probe" then return "ask" end end)
            local result = T:execute(nil, { id = "a", name = "shadow_probe", arguments = {} }, {
                declarations = bound, approve = function()
                    base()
                    T:register(C, "shadow_probe", { description = "replacement", parameters = { type = "object" }, execute = function() RAN = RAN + 10 end })
                    return { decision = "allow" }
                end,
            })
            return result.content, RAN, T:get(nil, "shadow_probe").description == "replacement", T:generation(nil) ~= generation, not stale
        "#).await;
        assert!(content.contains("blocked"), "{content}");
        assert_eq!(ran, 0);
        assert!(remaining && generation_changed && stale_rejected);
    }).await
}

#[tokio::test]
async fn concurrent_dynamic_tool_calls_use_their_own_declaration() {
    local(async {
        let (a, b, wrong_a, wrong_b, ran): (String, String, bool, bool, i64) = policy_eval(r#"
            RAN = 0
            T:register(C, "per_model", { description = "probe", parameters = function(model)
                return { type = "object", properties = { v = { type = model.id == "number" and "integer" or "string" } }, required = { "v" } }
            end, execute = function(args) RAN = RAN + 1 return tostring(args.v) end })
            local a = T:bind_declarations(nil, T:definitions(nil, { id = "number" }, { "per_model" }))
            local b = T:bind_declarations(nil, T:definitions(nil, { id = "string" }, { "per_model" }))
            local function run(id, value, bindings)
                return T:execute(nil, { id = id, name = "per_model", arguments = { v = value } }, { declarations = bindings })
            end
            local x = mare.task.spawn(function() return run("a", 1, a) end)
            local y = mare.task.spawn(function() return run("b", "text", b) end)
            local xr, yr = x:wait(), y:wait()
            local bad_a, bad_b = run("c", "text", a), run("d", 1, b)
            return xr.content, yr.content, bad_a.refused == true, bad_b.refused == true, RAN
        "#).await;
        assert_eq!((a.as_str(), b.as_str(), wrong_a, wrong_b, ran), ("1", "text", true, true, 2));
    }).await
}

#[tokio::test]
async fn rewritten_non_json_values_never_reach_a_vote() {
    local(async {
        let (refused, voted, ran): (i64, i64, i64) = policy_eval(r#"
            RAN, VOTED = 0, 0
            T:register(C, "non_json", { description = "probe", parameters = { type = "object" }, execute = function() RAN = RAN + 1 end })
            local rewrites = { function() return { bad = function() end } end,
                function() return { bad = 0/0 } end, function() return { bad = { [1] = 1, [3] = 3 } } end }
            C:on("tool/before", function(call) if call.name == "non_json" then VOTED = VOTED + 1 end end)
            local refused = 0
            for _, rewrite in ipairs(rewrites) do
                local off = C:on("tool/rewrite", rewrite)
                local result = T:execute(nil, { id = "1", name = "non_json", arguments = {} }, {})
                if result.refused and result.content:find("Invalid arguments", 1, true) then refused = refused + 1 end
                off()
            end
            return refused, VOTED, RAN
        "#).await;
        assert_eq!((refused, voted, ran), (3, 0, 0));
    }).await
}

#[tokio::test]
async fn a_model_cannot_call_a_tool_removed_from_its_request() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([
            { "tool_calls": [{ "name": "not_declared_probe", "arguments": {} }] }, { "text": "done" }
        ])).no_session().build().await;
        expose(&h);
        exec(&h, r#"RAN = 0
            T:register(C, "not_declared_probe", { description = "probe", parameters = { type = "object" }, execute = function() RAN = RAN + 1 return "ran" end })
            C:on("request/build", function(req)
                local keep = {}
                for _, d in ipairs(req.tools) do if d.name ~= "not_declared_probe" then keep[#keep + 1] = d end end
                req.tools = keep
                return req
            end)"#).await;
        let result = h.prompt("go", json!({})).await.unwrap();
        assert_eq!(eval::<i64>(&h, "return RAN").await, 0, "{result}");
        assert!(result.to_string().contains("not declared"), "{result}");
        h.shutdown().await;
    }).await
}

#[tokio::test]
async fn direct_tool_call_rejects_a_json_text_string_as_the_argument_root() {
    local(async {
        let (refused, voted, ran): (bool, i64, i64) = policy_eval(r#"RAN, VOTED = 0, 0
            T:register(C, "root_probe", { description = "probe", parameters = { type = "object" }, execute = function() RAN = RAN + 1 end })
            C:on("tool/before", function(call) if call.name == "root_probe" then VOTED = VOTED + 1 end end)
            local r = T:execute(nil, { id = "1", name = "root_probe", arguments = "{}" }, {})
            return r.refused == true, VOTED, RAN"#).await;
        assert_eq!((refused, voted, ran), (true, 0, 0));
    }).await
}

#[tokio::test]
async fn native_file_apis_reject_nul_before_policy_and_io() {
    local(async {
        let env = TestEnv::new().await;
        let outside = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let secret = outside.path().join("secret.lua");
        std::fs::write(&secret, "return 'secret'").unwrap();
        let good = env.cwd.join("good.lua");
        std::fs::write(&good, "return 'good'").unwrap();
        let script = json!([{ "tool_calls": [{ "name": "nul_paths", "arguments": {} }] }, { "text": "done" }]);
        let h = env.host().faux(script).no_session().build().await;
        expose(&h);
        global(&h, "SECRET", secret.to_string_lossy().to_string());
        global(&h, "GOOD", good.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            mare.proc.sandbox.set_current({ level = "workspace-write", restrict_read = true,
                deny_read = { SECRET }, accept_partial = { "fs_deny_read" } })
            function NUL_PROBE()
                    local p = SECRET .. "\0/../allowed"
                    local ops = { function() return io.open(p, "r") end, function() return io.open(p, "w") end,
                        function() return io.lines(p) end, function() return io.input(p) end,
                        function() return io.output(p) end, function() return os.remove(p) end,
                        function() return os.rename(p, "ok") end, function() return os.rename("ok", p) end,
                        function() return loadfile(p) end, function() return dofile(p) end }
                    local out = {}
                    for _, op in ipairs(ops) do
                        local ok, err = pcall(op)
                        local msg = tostring(err)
                        out[#out + 1] = tostring(ok) .. ":" .. tostring(msg:match("file path contains NUL")) .. ":" .. tostring(msg:find(SECRET, 1, true) == nil)
                    end
                    return table.concat(out, ",")
            end
            T:register(C, "nul_child", { description = "x", parameters = { type = "object" },
                execute = function() return NUL_PROBE() end })
            T:register(C, "nul_paths", { description = "x", parameters = { type = "object" },
                execute = function()
                    local denied = not pcall(io.open, SECRET, "r")
                    local f = assert(io.open(GOOD, "r"))
                    local text = f:read("*a"); f:close()
                    local loaded = assert(loadfile(GOOD))()
                    local child = T:execute(nil, { id = "child", name = "nul_child", arguments = {} }, {})
                    return "denied=" .. tostring(denied) .. ",normal=" .. text .. ":" .. loaded .. ",outer=" .. NUL_PROBE() .. ",child=" .. child.content
                end })
        "#,
        )
        .await;
        let dump = h.prompt("go", json!({})).await.unwrap().to_string();
        assert!(dump.contains("denied=true"), "{dump}");
        assert!(dump.contains("normal=return 'good':good"), "{dump}");
        assert_eq!(dump.matches("false:file path contains NUL:true").count(), 20, "{dump}");
        let trusted: String = eval(&h, "return NUL_PROBE()").await;
        assert_eq!(trusted.matches("false:file path contains NUL:true").count(), 10, "{trusted}");
        let trusted_good: String = eval(&h, "return assert(loadfile(GOOD))()").await;
        assert_eq!(trusted_good, "good");
        assert_eq!(std::fs::read_to_string(secret).unwrap(), "return 'secret'");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn net_approval_needs_an_affirmative_vote_instead_of_an_observer() {
    local(async {
        let (empty, observer, approved, denied, ordinary): (String, String, String, String, String) = policy_eval(
            r#"local empty = C:policy("net/approval", {}).decision
               local off = C:on("net/approval", function() return nil end)
               local observer = C:policy("net/approval", {}).decision
               local allow = C:on("net/approval", function() return "allow" end)
               local approved = C:policy("net/approval", {}).decision
               C:on("net/approval", function() return "deny" end)
               local denied = C:policy("net/approval", {}).decision
               C:on("tool/before", function() return nil end)
               return empty, observer, approved, denied, C:policy("tool/before", {}).decision"#,
        )
        .await;
        assert_eq!(
            (empty.as_str(), observer.as_str(), approved.as_str(), denied.as_str(), ordinary.as_str()),
            ("deny", "deny", "allow", "deny", "allow")
        );
    })
    .await
}
