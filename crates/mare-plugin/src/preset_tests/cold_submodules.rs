//! Plugins whose `apply` defers cold submodules until first use (`review`, `plugins`, `session`).

#[test]
fn review_and_plugins_apply_defer_cold_ui_submodules() {
    let lua = mlua::Lua::new();
    let preset_plugins = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins");
    let review_src = std::fs::read_to_string(preset_plugins.join("review.lua")).unwrap();
    let plugins_src = std::fs::read_to_string(preset_plugins.join("plugins.lua")).unwrap();
    let eager: Vec<String> = lua
            .load(format!(
                r#"
                local loaded = {{}}
                local real_require = require
                function require(name)
                    loaded[#loaded + 1] = name
                    if name == "mare_lib" then
                        return {{
                            follow = function() return function() return nil end end,
                            service = function() end,
                        }}
                    elseif name == "plugins.watch" then
                        return {{ setup = function() end }}
                    elseif name == "plugins.extras_list" then
                        return {{ runner = function() return function() end end }}
                    elseif name == "plugins.panel" or name == "plugins.choose" or name == "review.viewer" or name == "review.runner" then
                        return {{ create = function() return function() end end }}
                    elseif name == "plugins.news" then
                        return {{ news = function() return {{}} end }}
                    end
                    return real_require(name)
                end
                mare = {{
                    i18n = {{ bind = function() return function(s) return s end end }},
                    shared = function() return {{}} end,
                    keymap = {{ set = function() return {{ remove = function() end }} end }},
                }}
                local ctx = {{
                    ui = {{ action = function() end }},
                    on = function() end,
                    effect = function() end,
                    inject = function() end,
                    spawn = function() end,
                }}
                local rev = (function() {review_src} end)()
                rev.apply(ctx, {{}})
                local pkg = (function() {plugins_src} end)()
                pkg.apply(ctx, {{ watch_ms = 0 }})
                return loaded
                "#
            ))
            .eval()
            .unwrap();
    for cold in [
        "review.viewer",
        "review.runner",
        "plugins.extras_list",
        "plugins.panel",
        "plugins.choose",
        "plugins.news",
        "plugins.agent_tool",
        "plugins.pending_reload",
    ] {
        assert!(
            !eager.iter().any(|m| m == cold),
            "cold UI submodule `{cold}` should be lazy-required on demand, not during apply(); loaded={eager:?}"
        );
    }
}

#[test]
fn session_apply_defers_cold_submodules_until_first_use() {
    let (lua, mare_lib_src) = super::mare_lib_vm();
    let preset_plugins = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins");
    let session_src = std::fs::read_to_string(preset_plugins.join("session.lua")).unwrap();
    let commands_src = std::fs::read_to_string(preset_plugins.join("lua/session/commands.lua")).unwrap();
    let startup_src = std::fs::read_to_string(preset_plugins.join("lua/session/startup.lua")).unwrap();
    let (eager, all_present, prep_path, prep_loads, poisoned_blocked, helper_res, helper_poisoned): (
            Vec<String>,
            bool,
            String,
            usize,
            bool,
            String,
            bool,
        ) = lua
            .load(format!(
                r###"
                mare = {{ i18n = {{ bind = function() return function(s) return s end end }} }}
                local real_mare_lib = load([===[{mare_lib_src}]===], "@mare_lib.lua")()
                local commands_mod = load([===[{commands_src}]===], "@session/commands.lua")()
                local startup_mod = load([===[{startup_src}]===], "@session/startup.lua")()
                local real_require = require

                local function run_instance()
                    local loaded = {{}}
                    local fork_loads = 0
                    local poisoned = nil
                    local registered_service = nil
                    local captured_D = nil
                    mare = {{
                        i18n = {{ bind = function() return function(s) return s end end }},
                        cwd = "/tmp",
                        mode = "tui",
                        args = {{}},
                        g = {{}},
                        store = {{
                            dir = function() return "/tmp/sessions" end,
                            index_warn_unsupported = function() return {{}} end,
                        }},
                        task = {{
                            session_error = function() return poisoned end,
                        }},
                    }}
                    function require(name)
                        loaded[#loaded + 1] = name
                        if name == "mare_lib" then
                            return {{
                                follow = function() return function() return nil end end,
                                service = function(_, _, svc) registered_service = svc end,
                                fail = function(code, msg) error(code .. ":" .. tostring(msg), 0) end,
                                lazy = real_mare_lib.lazy,
                                lazy_group = real_mare_lib.lazy_group,
                            }}
                        elseif name == "session.commands" then
                            return commands_mod
                        elseif name == "session.startup" then
                            return startup_mod
                        elseif name == "session.store" then
                            return function() return {{ add = function() end, ensure_file = function() end, retire_on_shutdown = function() end }} end
                        elseif name == "session.operations" then
                            return function() return {{}} end
                        elseif name == "session.history" then
                            return function() return {{ path_to = function() end, abandoned_messages = function() end, ensure_full = function() end, index_update = function() end }} end
                        elseif name == "session.lifecycle" then
                            return function(D)
                                captured_D = D
                                return {{ load_file = function() end, reset = function() end }}
                            end
                        elseif name == "session.transitions" or name == "session.snapshots" then
                            return function() return {{ touched_paths = function() return {{}} end }} end
                        elseif name == "session.queries" or name == "session.recorder" or name == "session.tool_state" then
                            return function() end
                        elseif name == "session.fork" then
                            fork_loads = fork_loads + 1
                            return function(D)
                                function D.session.set_leaf() end
                                function D.session.prepare_fork(_, _)
                                    return {{ path = "/tmp/sessions/s1.jsonl", images = {{ ["a.png"] = "raw" }} }}
                                end
                                function D.move_leaf() end
                                function D.validate_fork_source() end
                                function D.prepare_fork() end
                                function D.completed_fork_boundary() end
                                function D.completed_fork_source() end
                                function D.read_validated_fork_snapshot() end
                                function D.hydrate_verified_fork_images(snap, verified)
                                    return tostring(snap) .. ":" .. tostring(verified and verified["a.png"])
                                end
                                return {{
                                    fork_at = function() end,
                                    switch_fork = function() end,
                                    build_snapshot_state = function() end,
                                }}
                            end
                        elseif name == "session.children" or name == "session.compaction" or name == "session.fork_snapshot"
                            or name == "session.pickers" or name == "session.rewind" or name == "session.metadata" then
                            return function() return {{}} end
                        end
                        return real_require(name)
                    end
                    local inject_cbs = {{}}
                    local ctx = {{
                        on = function() end,
                        effect = function() end,
                        spawn = function() end,
                        inject = function(_, _, fn) inject_cbs[#inject_cbs + 1] = fn end,
                        policy = {{ voter = function() end }},
                        kernel = {{
                            reload_generation = function() return 0 end,
                        }},
                        commands = {{ register = function() end }},
                    }}
                    local sess = load([===[{session_src}]===], "@session.lua")()
                    sess.apply(ctx, {{}})
                    for _, fn in ipairs(inject_cbs) do fn(ctx) end
                    local eager_copy = {{}}
                    for i, m in ipairs(loaded) do eager_copy[i] = m end
                    return {{
                        eager = eager_copy,
                        svc = registered_service,
                        D = captured_D,
                        ctx = ctx,
                        set_poison = function(reason) poisoned = reason end,
                        fork_loads = function() return fork_loads end,
                    }}
                end

                local inst1 = run_instance()
                local expected = {{
                    "prepare_children", "child", "children", "load_transcript",
                    "append_compaction", "append_prune",
                    "set_leaf", "prepare_fork",
                    "snapshot_context", "snapshot",
                    "short_id",
                    "update", "label_item", "archive", "unarchive", "delete", "rewind",
                }}
                local all_present = true
                for _, m in ipairs(expected) do
                    if type(inst1.svc[m]) ~= "function" then
                        all_present = false
                    end
                end

                local prep = inst1.svc.prepare_fork(inst1.svc, inst1.ctx)
                local prep_path = type(prep) == "table" and tostring(prep.path) or ""
                local prep_loads = inst1.fork_loads()
                inst1.set_poison("disk full")
                local ok_after_poison, err_after_poison = pcall(inst1.svc.prepare_fork, inst1.svc, inst1.ctx)
                local poisoned_blocked = (not ok_after_poison) and tostring(err_after_poison):find("persist_failed", 1, true) ~= nil

                local inst2 = run_instance()
                local helper_res = inst2.D.hydrate_verified_fork_images("snap1", {{ ["a.png"] = "imgdata" }})
                inst2.set_poison("disk full")
                local ok_h, err_h = pcall(inst2.svc.prepare_fork, inst2.svc, inst2.ctx)
                local helper_poisoned = (not ok_h) and tostring(err_h):find("persist_failed", 1, true) ~= nil

                return inst1.eager, all_present, prep_path, prep_loads, poisoned_blocked, tostring(helper_res), helper_poisoned
                "###
            ))
            .eval()
            .unwrap();
    for cold in [
        "session.children",
        "session.compaction",
        "session.fork",
        "session.fork_snapshot",
        "session.pickers",
        "session.rewind",
        "session.metadata",
        "session.operations",
        "session.history",
        "session.recorder",
        "session.tool_state",
        "session.transitions",
        "session.snapshots",
    ] {
        assert!(
            !eager.iter().any(|m| m == cold),
            "cold session submodule `{cold}` must be lazy-required on demand, not during apply/commands; loaded={eager:?}"
        );
    }
    assert!(all_present, "all lazy session service methods must be present at service registration time");
    assert_eq!(prep_path, "/tmp/sessions/s1.jsonl");
    assert_eq!(prep_loads, 1, "session.fork must load exactly once on first prepare_fork call");
    assert!(poisoned_blocked, "poison guard must remain enforced after prepare_fork loads session.fork");
    assert_eq!(helper_res, "snap1:imgdata");
    assert!(helper_poisoned, "poison guard must remain enforced when session.fork loads via a D helper");
}
