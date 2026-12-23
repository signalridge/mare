//! `/profile`: the callback timing table of the `profile` plugin.

#[test]
fn profile_plugin_renders_callback_timing_table_sorted_and_capped() {
    let lua = crate::new_lua().unwrap();
    for (plugin, event, micros) in [
        ("p_slow_one", "ev/b", 80_000),
        ("p_discarded", "ev/c", 20_000),
        ("p_fast_many", "ev/a", 30_000),
        ("p_fast_many", "ev/a", 30_000),
        ("p_fast_many", "ev/a", 30_000),
        ("p_fast_many", "ev/a", 30_000),
        ("p_fast_many", "ev/a", 500),
    ] {
        mare_shared::profile::record_callback_timing(std::time::Duration::from_micros(micros), plugin, event);
    }
    let timings = mare_shared::lua::reg::test_sync_fn(&lua, |lua, limit: usize| {
        let result = lua.create_table()?;
        for (i, row) in mare_shared::profile::callback_timings(limit).into_iter().enumerate() {
            let value = lua.create_table()?;
            value.set("plugin", row.plugin)?;
            value.set("event", row.event)?;
            value.set("count", row.count)?;
            value.set("total_ms", row.total_ms)?;
            value.set("max_ms", row.max_ms)?;
            result.raw_set(i + 1, value)?;
        }
        Ok(result)
    })
    .unwrap();
    lua.globals().set("__real_callback_timings", timings).unwrap();
    let profile_src =
        std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins/profile.lua"))
            .unwrap();
    let rendered: String = lua
            .load(format!(
                r#"
                mare = {{
                    o = {{ slow_callback_ms = 5, slow_callback_record_ms = 500, slow_callback_table_rows = 2 }},
                    task = {{ now = function() return 0 end }},
                    date = function(fmt) return fmt end,
                    -- the native plugin reads the profile through mare.profile (3c2d3be7)
                    profile = {{
                        report = function()
                            return {{ {{ at = 1.0, took = 2.0, label = "plugin profile" }} }}
                        end,
                        slow_callbacks = function() return {{}} end,
                        callback_timings = __real_callback_timings,
                        localset_busy = function()
                            return {{ busy_ms = 42.5, uptime_ms = 1000.0, busy_pct = 4.25, max_poll_ms = 15.0, poll_count = 7 }}
                        end,
                    }},
                    crypto = {{ sha256 = function(s) return s end }},
                    json = {{ encode = function() return "{{}}" end }},
                }}
                local overlay_title, overlay_lines
                local function make_obj(text)
                    local o = {{ text = text or "" }}
                    function o:hl() return self end
                    return o
                end
                ui = {{
                    Span = function(s) return make_obj(s) end,
                    Line = function(spans)
                        local parts = {{}}
                        for _, sp in ipairs(spans) do parts[#parts + 1] = sp.text end
                        return table.concat(parts)
                    end,
                    Gap = function() return "" end,
                    Lines = function(lines) return lines end,
                    overlay = function(title, lines)
                        overlay_title = title
                        overlay_lines = lines
                    end,
                }}
                local registered_run
                -- the native plugin's ctx: bus injected, commands followed (`ctx:inject({{ "commands" }}, fn)`)
                local ctx = {{
                    bus = {{ emit = function() end }},
                    on = function() end,
                    inject = function(_, names, fn)
                        assert(names[1] == "commands" and #names == 1, "only commands is followed")
                        fn({{
                            commands = {{
                                register = function(_, name, def)
                                    if name == "profile" then registered_run = def.run end
                                end,
                            }},
                        }})
                    end,
                }}
                local mod = (function() {profile_src} end)()
                mod.apply(ctx)
                registered_run()
                assert(overlay_title == "Profile")
                return table.concat(overlay_lines, "\n")
                "#
            ))
            .eval()
            .unwrap();

    assert!(rendered.contains("callback timing (> 2ms): 2"), "{rendered}");
    assert!(rendered.contains("count") && rendered.contains("total") && rendered.contains("max"), "{rendered}");
    assert!(rendered.contains("5    120.5ms     30.0ms  [p_fast_many] ev/a"), "{rendered}");
    assert!(rendered.contains("1     80.0ms     80.0ms  [p_slow_one] ev/b"), "{rendered}");
    let pos_a = rendered.find("[p_fast_many] ev/a").unwrap();
    let pos_b = rendered.find("[p_slow_one] ev/b").unwrap();
    assert!(pos_a < pos_b, "expected higher total_ms row first:\n{rendered}");
    assert!(!rendered.contains("p_discarded"), "row limit must be applied to real timings:\n{rendered}");
    assert!(
        rendered.contains("localset busy: 42.5ms / 1.0s (4.2% · polls=7 · max=15.0ms)")
            || rendered.contains("localset busy: 42.5ms / 1.0s (4.3% · polls=7 · max=15.0ms)"),
        "{rendered}"
    );
}
