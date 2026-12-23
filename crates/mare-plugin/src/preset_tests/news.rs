//! `plugins/news.lua`: the version-seen check and per-plugin changelogs.

#[test]
fn news_check_does_not_call_mare_news_when_version_already_seen() {
    let lua = mlua::Lua::new();
    let news_src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins/lua/plugins/news.lua"),
    )
    .unwrap();
    let mare_lib_src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins/lua/mare_lib.lua"),
    )
    .unwrap();
    let (seen_calls, upgrade_calls, upgrade_shown): (usize, usize, usize) = lua
        .load(format!(
            r###"
                local function run_case(seen_version)
                    local calls, shown = 0, 0
                    package.loaded.mare_lib = (function() {mare_lib_src} end)()
                    mare = {{
                        version = "1.0.3",
                        paths = {{ state = "/tmp" }},
                        lock = {{
                            file = function() return {{ release = function() end }} end,
                        }},
                        fs = {{
                            read = function() return seen_version end,
                            write = function() return true end,
                        }},
                        json = {{
                            is_array = function() return false end,
                            decode_lossless = function(raw)
                                return {{ version = 1, seen = {{ mare = raw }} }}
                            end,
                            encode = function() return "{{}}" end,
                        }},
                        plugins = {{
                            news_version = 1,
                            mare_news = function()
                                calls = calls + 1
                                return "## 1.0.3\n\n- News item\n"
                            end,
                            catalog = function() return {{}} end,
                        }},
                        ui = {{
                            print = function() shown = shown + 1 end,
                        }},
                        log = function() end,
                    }}
                    ui = {{
                        Span = function(s) return {{ text = s, hl = function(self) return self end }} end,
                        Line = function(xs) return xs end,
                        Lines = function(xs) return xs end,
                    }}
                    local news = (function() {news_src} end)()
                    news.news()
                    return calls, shown
                end
                local c1 = run_case("1.0.3")
                local c2, s2 = run_case("1.0.2")
                return c1, c2, s2
                "###
        ))
        .eval()
        .unwrap();
    assert_eq!(
        seen_calls, 0,
        "news.news() must not eagerly call mare.plugins.mare_news() when mare.version is already seen"
    );
    assert_eq!(upgrade_calls, 1, "news.news() must still read mare_news() when mare.version upgraded");
    assert_eq!(upgrade_shown, 1, "news.news() must display the changelog section on version upgrade");
}

#[test]
fn news_news_skips_unreadable_plugin_without_aborting_or_marking_seen() {
    let lua = mlua::Lua::new();
    let news_src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins/lua/plugins/news.lua"),
    )
    .unwrap();
    let mare_lib_src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins/lua/mare_lib.lua"),
    )
    .unwrap();
    let (first_shown, broken_v1, working_v1, second_shown, broken_v2): (usize, String, String, usize, String) = lua
            .load(format!(
                r###"
                package.loaded.mare_lib = (function() {mare_lib_src} end)()
                local unreadable = true
                local state_seen = {{
                    version = 1,
                    seen = {{
                        mare = "1.0.3",
                        ["plugin:broken"] = "1.0.0",
                        ["plugin:working"] = "1.0.0",
                    }},
                }}
                local prints = {{}}
                mare = {{
                    version = "1.0.3",
                    paths = {{ state = "/tmp" }},
                    lock = {{
                        file = function() return {{ release = function() end }} end,
                    }},
                    fs = {{
                        read = function(path)
                            if path == "/tmp/news.json" then
                                return "state"
                            elseif path == "/plugins/broken/NEWS.md" then
                                if unreadable then
                                    return nil, "permission denied", "permission"
                                end
                                return "## 1.1.0\n\n- Recovered broken\n"
                            elseif path == "/plugins/working/NEWS.md" then
                                return "## 1.1.0\n\n- Updated working\n"
                            end
                            return nil, "not found", "not_found"
                        end,
                        write = function(_, encoded)
                            state_seen = encoded
                            return true
                        end,
                    }},
                    json = {{
                        is_array = function() return false end,
                        decode_lossless = function()
                            return {{
                                version = state_seen.version,
                                seen = {{
                                    mare = state_seen.seen.mare,
                                    ["plugin:broken"] = state_seen.seen["plugin:broken"],
                                    ["plugin:working"] = state_seen.seen["plugin:working"],
                                }},
                            }}
                        end,
                        encode = function(v)
                            return {{
                                version = v.version,
                                seen = {{
                                    mare = v.seen.mare,
                                    ["plugin:broken"] = v.seen["plugin:broken"],
                                    ["plugin:working"] = v.seen["plugin:working"],
                                }},
                            }}
                        end,
                    }},
                    plugins = {{
                        news_version = 1,
                        mare_news = function() return "" end,
                        catalog = function()
                            return {{
                                {{ name = "broken", enabled = true, news = "/plugins/broken/NEWS.md", version = "1.1.0" }},
                                {{ name = "working", enabled = true, news = "/plugins/working/NEWS.md", version = "1.1.0" }},
                            }}
                        end,
                    }},
                    ui = {{
                        print = function(_, meta) prints[#prints + 1] = meta and meta.label or "" end,
                    }},
                    log = function() end,
                }}
                ui = {{
                    Span = function(s) return {{ text = s, hl = function(self) return self end }} end,
                    Line = function(xs) return xs end,
                    Lines = function(xs) return xs end,
                }}
                local news = (function() {news_src} end)()
                local s1 = news.news()
                local b1 = state_seen.seen["plugin:broken"]
                local w1 = state_seen.seen["plugin:working"]
                unreadable = false
                local s2 = news.news()
                local b2 = state_seen.seen["plugin:broken"]
                return #s1, b1, w1, #s2, b2
                "###
            ))
            .eval()
            .unwrap();
    assert_eq!(first_shown, 1, "working plugin changelog must still be shown when earlier plugin NEWS.md is nil");
    assert_eq!(broken_v1, "1.0.0", "unreadable plugin version must stay at previous seen version for retry");
    assert_eq!(working_v1, "1.1.0", "readable plugin version must still be saved");
    assert_eq!(second_shown, 1, "unreadable plugin must show on retry once readable");
    assert_eq!(broken_v2, "1.1.0", "plugin version must advance after successful read");
}
