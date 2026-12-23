//! The `plugins` plugin's file watcher: async setup and edits during startup.

#[test]
fn plugins_watch_setup_does_not_block_apply_with_sync_fs_reads() {
    let lua = mlua::Lua::new();
    let watch_src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins/lua/plugins/watch.lua"),
    )
    .unwrap();
    let (sync_stats, sync_reads, notified): (usize, usize, usize) = lua
        .load(format!(
            r#"
                STAT_CALLS, READ_CALLS, NOTIFIES = 0, 0, 0
                local mtime, body = 100, "initial"
                mare = {{
                    mode = "tui",
                    fs = {{
                        stat = function()
                            STAT_CALLS = STAT_CALLS + 1
                            return {{ mtime = mtime, size = #body }}
                        end,
                        read = function()
                            READ_CALLS = READ_CALLS + 1
                            return body
                        end,
                    }},
                    plugins = {{
                        watched = function() return {{ "/tmp/init.lua" }} end,
                    }},
                }}
                ui = {{
                    notify = function() NOTIFIES = NOTIFIES + 1 end,
                }}
                local spawned, tick_fn = {{}}, nil
                local ctx = {{
                    spawn = function(_, fn) spawned[#spawned + 1] = fn end,
                    every = function(_, _, fn) tick_fn = fn end,
                }}
                local watch = (function() {watch_src} end)()
                watch.setup(ctx, {{ watch_ms = 2000 }})
                local sync_s, sync_r = STAT_CALLS, READ_CALLS
                for _, fn in ipairs(spawned) do fn() end
                mtime, body = 200, "edited"
                tick_fn()
                return sync_s, sync_r, NOTIFIES
                "#
        ))
        .eval()
        .unwrap();
    assert_eq!(sync_stats, 1, "watch.setup() captures lightweight baseline stat stamps synchronously");
    assert_eq!(sync_reads, 0, "watch.setup() must not synchronously read watched files during apply");
    assert_eq!(notified, 1, "watch timer must still notify after background seed and file edit");
}

#[test]
fn plugins_watch_does_not_miss_edits_during_async_seed_or_startup_window() {
    let lua = mlua::Lua::new();
    let watch_src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins/lua/plugins/watch.lua"),
    )
    .unwrap();
    let (race_notifies, window_notifies, retry_notifies): (usize, usize, usize) = lua
        .load(format!(
            r#"
                local watch_factory = load([=[{watch_src}]=], "@watch.lua")

                -- Case A: ctx:every fires while seed() is yielded inside async mare.fs.read
                local function test_async_race()
                    local files = {{
                        ["/tmp/a.lua"] = {{ mtime = 100, body = "a0" }},
                        ["/tmp/b.lua"] = {{ mtime = 100, body = "b0" }},
                    }}
                    local notifies = 0
                    local yield_once = true
                    mare = {{
                        mode = "tui",
                        fs = {{
                            stat = function(p)
                                local f = files[p]
                                return f and {{ mtime = f.mtime, size = #f.body }} or nil
                            end,
                            read = function(p)
                                if p == "/tmp/a.lua" and yield_once then
                                    yield_once = false
                                    coroutine.yield("reading_a")
                                end
                                return files[p] and files[p].body or nil
                            end,
                        }},
                        plugins = {{
                            watched = function() return {{ "/tmp/a.lua", "/tmp/b.lua" }} end,
                        }},
                    }}
                    ui = {{ notify = function() notifies = notifies + 1 end }}
                    local spawned, tick_fn = {{}}, nil
                    local ctx = {{
                        spawn = function(_, fn) spawned[#spawned + 1] = fn end,
                        every = function(_, _, fn) tick_fn = fn end,
                    }}
                    local watch = watch_factory()
                    watch.setup(ctx, {{ watch_ms = 50 }})
                    local co = coroutine.create(spawned[1])
                    local ok1, tag = coroutine.resume(co)
                    assert(ok1 and tag == "reading_a", "seed should yield during async read")
                    -- Edit b.lua and fire ctx:every while seed() is mid-flight
                    files["/tmp/b.lua"] = {{ mtime = 200, body = "b1_edited" }}
                    tick_fn()
                    -- Resume seed() to completion and fire another tick
                    local ok2, err2 = coroutine.resume(co)
                    assert(ok2, tostring(err2))
                    tick_fn()
                    return notifies
                end

                -- Case B: file edited after watch.setup() before seed() runs
                local function test_startup_to_seed_window()
                    local files = {{ ["/tmp/init.lua"] = {{ mtime = 100, body = "v0" }} }}
                    local notifies = 0
                    mare = {{
                        mode = "tui",
                        fs = {{
                            stat = function(p)
                                local f = files[p]
                                return f and {{ mtime = f.mtime, size = #f.body }} or nil
                            end,
                            read = function(p) return files[p] and files[p].body or nil end,
                        }},
                        plugins = {{ watched = function() return {{ "/tmp/init.lua" }} end }},
                    }}
                    ui = {{ notify = function() notifies = notifies + 1 end }}
                    local spawned, tick_fn = {{}}, nil
                    local ctx = {{
                        spawn = function(_, fn) spawned[#spawned + 1] = fn end,
                        every = function(_, _, fn) tick_fn = fn end,
                    }}
                    local watch = watch_factory()
                    watch.setup(ctx, {{ watch_ms = 2000 }})
                    files["/tmp/init.lua"] = {{ mtime = 200, body = "v1_edited_before_seed" }}
                    spawned[1]()
                    tick_fn()
                    return notifies
                end

                -- Case C: seed() fails on first attempt, must retry on next tick and still detect edits
                local function test_seed_error_retry()
                    local files = {{ ["/tmp/init.lua"] = {{ mtime = 100, body = "v0" }} }}
                    local notifies, watched_calls = 0, 0
                    mare = {{
                        mode = "tui",
                        fs = {{
                            stat = function(p)
                                local f = files[p]
                                return f and {{ mtime = f.mtime, size = #f.body }} or nil
                            end,
                            read = function(p) return files[p] and files[p].body or nil end,
                        }},
                        plugins = {{
                            watched = function()
                                watched_calls = watched_calls + 1
                                if watched_calls == 2 then
                                    error("transient watched failure")
                                end
                                return {{ "/tmp/init.lua" }}
                            end,
                        }},
                    }}
                    ui = {{ notify = function() notifies = notifies + 1 end }}
                    local spawned, tick_fn = {{}}, nil
                    local ctx = {{
                        spawn = function(_, fn) spawned[#spawned + 1] = fn end,
                        every = function(_, _, fn) tick_fn = fn end,
                    }}
                    local watch = watch_factory()
                    watch.setup(ctx, {{ watch_ms = 2000 }})
                    pcall(spawned[1]) -- fails on watched_calls == 2
                    tick_fn() -- retries seed cleanly
                    files["/tmp/init.lua"] = {{ mtime = 200, body = "v1_after_retry" }}
                    tick_fn()
                    return notifies
                end

                return test_async_race(), test_startup_to_seed_window(), test_seed_error_retry()
                "#
        ))
        .eval()
        .unwrap();
    assert_eq!(race_notifies, 1, "edit during yielded seed() must not be swallowed by racing ctx:every");
    assert_eq!(window_notifies, 1, "edit between watch.setup() and seed() completion must be reported");
    assert_eq!(retry_notifies, 1, "failed seed() must not mark seeded=true and must retry cleanly");
}
