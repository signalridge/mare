//! `mare_lib.lua`: `lazy_group`, `followers` and `strip_utf8_bom`.

#[test]
fn mare_lib_lazy_group_preserves_wrappers_and_recovers_from_failed_loads() {
    let lua = mlua::Lua::new();
    let mare_lib_src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins/lua/mare_lib.lua"),
    )
    .unwrap();
    let ok: bool = lua
        .load(format!(
            r###"
                local lib = load([===[{mare_lib_src}]===], "@mare_lib.lua")()

                -- 1. Deferred loading, fast_unloaded, wrapper preservation, and failure recovery.
                local target, extra = {{}}, {{}}
                local loads = 0
                local should_fail = true
                local wrapper_calls = 0

                local ensure, proxy = lib.lazy_group(target, {{ "run", "status" }}, function()
                    loads = loads + 1
                    -- Mutate target before failing to verify failed loads roll back saved wrappers.
                    target.run = function(_, x) return "partial:" .. tostring(x) end
                    extra.helper = function(v) return "partial_h:" .. tostring(v) end
                    if should_fail then
                        error("boom during load", 0)
                    end
                    target.run = function(_, x) return "loaded:" .. tostring(x) end
                    target.status = function() return "ready" end
                    extra.helper = function(v) return "helper:" .. tostring(v) end
                    return {{ api_fn = function(v) return "api:" .. tostring(v) end }}
                end, {{
                    fast_unloaded = {{
                        status = function() return "idle" end,
                    }},
                    extra_target = extra,
                    extra_fields = {{ "helper" }},
                }})

                assert(loads == 0, "lazy_group must not invoke loader at registration")
                -- Install an outer wrapper (like mare_lib.service or session's poison guard).
                local orig_run = target.run
                local orig_status = target.status
                target.run = function(...)
                    wrapper_calls = wrapper_calls + 1
                    return orig_run(...)
                end
                target.status = function(...)
                    wrapper_calls = wrapper_calls + 1
                    return orig_status(...)
                end
                local wrapped_run = target.run
                local wrapped_helper = extra.helper

                -- fast_unloaded executes without loading the submodule.
                assert(target.status() == "idle")
                assert(loads == 0, "fast_unloaded must not trigger loader")
                assert(wrapper_calls == 1)

                -- Failing load restores saved wrappers and re-raises without caching.
                local ok_fail, err_fail = pcall(target.run, target, "first")
                assert(not ok_fail and tostring(err_fail):find("boom during load", 1, true), tostring(err_fail))
                assert(loads == 1)
                assert(target.run == wrapped_run, "failed load must restore outer wrapper on target")
                assert(extra.helper == wrapped_helper, "failed load must restore stub on extra_target")
                assert(target.status() == "idle", "failed load must not mark group as loaded")
                assert(loads == 1)

                -- Subsequent retry succeeds, preserves outer wrappers, and disables fast_unloaded.
                should_fail = false
                assert(target.run(target, "second") == "loaded:second")
                assert(loads == 2)
                assert(target.run == wrapped_run, "successful load must preserve outer wrapper on target")
                assert(target.status() == "ready", "loaded status must bypass fast_unloaded")
                assert(extra.helper("ok") == "helper:ok")
                assert(proxy.api_fn("z") == "api:z")
                assert(ensure().api_fn("y") == "api:y")
                assert(loads == 2, "loader must run only once after succeeding")

                -- Wrapper continues to run on subsequent calls.
                local before_calls = wrapper_calls
                assert(target.run(target, "third") == "loaded:third")
                assert(wrapper_calls == before_calls + 1, "outer wrapper must still intercept calls")

                -- 2. Loading via extra_target preserves outer wrapper on target.
                local t2, e2 = {{}}, {{}}
                local w2_hits = 0
                lib.lazy_group(t2, {{ "op" }}, function()
                    t2.op = function() return "op_ok" end
                    e2.aux = function() return "aux_ok" end
                end, {{ extra_target = e2, extra_fields = {{ "aux" }} }})
                local orig_op = t2.op
                t2.op = function(...)
                    w2_hits = w2_hits + 1
                    return orig_op(...)
                end
                assert(e2.aux() == "aux_ok")
                assert(t2.op() == "op_ok")
                assert(w2_hits == 1, "wrapper on target must survive load triggered via extra_target")

                -- 3. Missing declared method rolls back saved wrapper and raises.
                local t3 = {{}}
                lib.lazy_group(t3, {{ "present", "missing" }}, function()
                    t3.present = function() return true end
                end)
                local saved_present = t3.present
                local ok_m, err_m = pcall(t3.present)
                assert(not ok_m and tostring(err_m):find("missing", 1, true), tostring(err_m))
                assert(t3.present == saved_present, "incomplete load must restore saved wrapper")

                return true
                "###
        ))
        .eval()
        .unwrap();
    assert!(ok);
}

#[test]
fn mare_lib_followers_uses_single_effect_and_clears_on_unload() {
    let lua = mlua::Lua::new();
    let preset_plugins = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins");
    let mare_lib_src = std::fs::read_to_string(preset_plugins.join("lua/mare_lib.lua")).unwrap();
    let ok: bool = lua
            .load(format!(
                r###"
                local lib = assert(load({mare_lib_src:?}, "@mare_lib.lua"))()
                local effects = {{}}
                local services = {{ a = {{ id = "a1" }}, b = {{ id = "b1" }} }}
                local ctx = {{
                    effect = function(_, fn, label)
                        local cleanup = fn()
                        effects[#effects + 1] = {{ cleanup = cleanup, label = label }}
                    end,
                    get = function(_, name)
                        return services[name]
                    end,
                }}

                local svc = lib.followers(ctx, {{ "a", "b", "c" }})
                assert(#effects == 1, "followers must register exactly 1 shared effect, got " .. tostring(#effects))
                assert(svc.a == services.a and svc.b == services.b and svc.c == nil)
                assert(svc.unlisted == nil, "unlisted service must stay nil even if present")
                services.unlisted = {{ id = "x" }}
                assert(svc.unlisted == nil)
                services.c = {{ id = "c1" }}
                assert(svc.c == services.c, "dynamic service arrival must be visible immediately")

                local write_ok = pcall(function() svc.a = nil end)
                assert(not write_ok, "followers table must be read-only")

                -- Unload runs the single cleanup and clears every followed service.
                effects[1].cleanup()
                assert(svc.a == nil and svc.b == nil and svc.c == nil, "unload must return nil for all followed services")
                return true
                "###
            ))
            .eval()
            .unwrap();
    assert!(ok);
}

#[test]
fn mare_lib_strip_utf8_bom_strips_at_most_one_leading_bom() {
    let lua = mlua::Lua::new();
    let src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins/lua/mare_lib.lua"),
    )
    .unwrap();
    let (single, double, plain, empty): (String, String, String, String) = lua
        .load(format!(
            r###"
                local lib = (function() {src} end)()
                return lib.strip_utf8_bom("\239\187\191{{}}"),
                    lib.strip_utf8_bom("\239\187\191\239\187\191{{}}"),
                    lib.strip_utf8_bom("{{}}"),
                    lib.strip_utf8_bom("")
                "###
        ))
        .eval()
        .unwrap();
    assert_eq!(single, "{}");
    assert_eq!(double, "\u{FEFF}{}");
    assert_eq!(plain, "{}");
    assert_eq!(empty, "");
}
