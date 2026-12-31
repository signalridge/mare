#[test]
fn patch_paths_parse_without_reading_files() {
    let dir = tempfile::tempdir().unwrap();
    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    super::install(&lua, &mare, dir.path().to_path_buf()).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua.load(
        r#"
            local paths, err = mare.text.patch_paths([[*** Begin Patch
*** Add File: missing/add
+new
*** Delete File: missing/delete
*** Update File: missing/source
*** Move to: missing/target
@@
-old
+new
*** End Patch]])
            assert(paths, err)
            assert(#paths == 3)
            assert(paths[1].kind == "add" and paths[1].path == "missing/add")
            assert(paths[2].kind == "delete" and paths[2].path == "missing/delete")
            assert(paths[3].kind == "update" and paths[3].path == "missing/source"
                and paths[3].move_to == "missing/target")
            local bad, why = mare.text.patch_paths("not a patch")
            assert(bad == nil and type(why) == "string")
            local empty = mare.text.patch_paths("*** Begin Patch\n*** End Patch")
            assert(empty == nil)
            "#,
    )
    .exec()
    .unwrap();
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "parsing must not touch files");
}

/// The read / edit tools swapped Lua's `utf8.len` and a full `split_lines` + slice for
/// these two: they must answer exactly the same.
#[test]
fn is_utf8_and_windowed_split_lines_match_the_lua_they_replace() {
    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    super::install(&lua, &mare, std::env::temp_dir()).unwrap();
    lua.globals().set("mare", mare).unwrap();
    let utf8_len_ok: mlua::Function = lua.load("return function(s) return utf8.len(s) ~= nil end").eval().unwrap();
    let is_utf8: mlua::Function = lua.load("return mare.text.is_utf8").eval().unwrap();
    // random byte strings biased towards UTF-8 lead/continuation bytes and edge values
    let pool = [0x00, 0x0a, 0x41, 0x7f, 0x80, 0xbf, 0xc0, 0xc2, 0xdf, 0xe0, 0xed, 0xef, 0xf0, 0xf4, 0xf5, 0xff];
    let mut x = 0x9e37_79b9_7f4a_7c15_u64;
    for n in 0..20_000 {
        let mut s = vec![];
        for _ in 0..n % 9 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            s.push(if x.is_multiple_of(3) { (x >> 8) as u8 } else { pool[(x >> 20) as usize % pool.len()] });
        }
        let s = lua.create_string(&s).unwrap();
        let want: bool = utf8_len_ok.call(&s).unwrap();
        assert_eq!(is_utf8.call::<bool>(&s).unwrap(), want, "{:?}", s.as_bytes());
    }
    let same: mlua::Function = lua
        .load(
            r#"return function(s, from, to)
                    local all = mare.text.split_lines(s)
                    local want = {}
                    for i = from, math.min(#all, to) do want[#want + 1] = all[i] end
                    local got, total = mare.text.split_lines(s, from, to)
                    if total ~= #all or #got ~= #want then return false end
                    for i = 1, #want do if got[i] ~= want[i] then return false end end
                    return true
                end"#,
        )
        .eval()
        .unwrap();
    for s in ["", "\n", "a", "a\n", "a\r\nb", "a\r\nb\r\n", "\r", "a\r", "x\n\ny\n\n", "a\rb\nc"] {
        for (from, to) in [(1.0, 1.0), (1.0, 2000.0), (2.0, 3.0), (3.0, 2.0), (5.0, 9.0), (2.0, 2.5), (1.5, 9.0)] {
            assert!(same.call::<bool>((s, from, to)).unwrap(), "{s:?} {from}..{to}");
        }
    }
}

#[tokio::test]
async fn apply_patch_literal_tilde_dir_and_lock_cleanup_on_rejected_patches() {
    let dir = tempfile::tempdir().unwrap();
    let tilde_dir = dir.path().join("~");
    std::fs::create_dir_all(&tilde_dir).unwrap();
    std::fs::write(tilde_dir.join("src.txt"), "before\n").unwrap();

    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    super::install(&lua, &mare, dir.path().to_path_buf()).unwrap();
    crate::fs::install(&lua, &mare, dir.path().to_path_buf()).unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    crate::task::install(&lua, &mare).unwrap();
    crate::codec::install(&lua, &mare).unwrap();
    crate::filelock::install(&lua, &mare).unwrap();
    mare.set("cwd", dir.path().to_string_lossy().into_owned()).unwrap();
    lua.globals().set("mare", mare).unwrap();

    let guard_src = include_str!("../../../mare-plugin/preset/plugins/lua/tools/file_guard.lua");
    let guard_loader: mlua::Function = lua.load(guard_src).set_name("@preset/tools/file_guard.lua").eval().unwrap();
    lua.globals().set("LOAD_GUARD", guard_loader).unwrap();

    let patch_src = include_str!("../../../mare-plugin/preset/plugins/tools-apply-patch.lua");
    let patch_def: mlua::Table = lua.load(patch_src).set_name("@preset/tools-apply-patch.lua").eval().unwrap();
    lua.globals().set("PATCH_DEF", patch_def).unwrap();
    let case_move_src = include_str!("../../../mare-plugin/preset/plugins/lua/tools-apply-patch/case_move.lua");
    let case_move: mlua::Table =
        lua.load(case_move_src).set_name("@preset/tools-apply-patch/case_move.lua").eval().unwrap();
    let loaded: mlua::Table = lua.globals().get::<mlua::Table>("package").unwrap().get("loaded").unwrap();
    loaded.set("tools-apply-patch.case_move", case_move).unwrap();

    lua.globals().set("EXPECTED_TILDE_SRC", tilde_dir.join("src.txt").to_string_lossy().into_owned()).unwrap();
    lua.globals().set("EXPECTED_TILDE_DST", tilde_dir.join("dst.txt").to_string_lossy().into_owned()).unwrap();

    tokio::task::LocalSet::new()
        .run_until(
            lua.load(
                r#"
                    package.loaded.mare_lib = {
                        rel = function(p) return p end,
                        clean_error = tostring,
                    }
                    local registered = {}
                    local tools = {
                        register = function(_, name, def) registered[name] = def end,
                        edit_mode = function() return "apply_patch" end,
                    }
                    local fg = LOAD_GUARD({
                        ctx = { on = function() end, bus = { emit = function() end } },
                        cfg = { read_before_edit = true, edit_max_bytes = 1048576 },
                        registry = { tools = tools },
                        policy = { decide = function() return { decision = "allow" } end },
                    })
                    local raw_observe = tools.observe
                    local raw_guard = tools.fs_guard
                    local raw_commit = tools.fs_commit
                    local raw_lock = tools.with_file_lock
                    tools.observe = function(self, path, data) return raw_observe(self, nil, path, data) end
                    tools.fs_guard = function(self, path, verb, tool) return raw_guard(self, nil, path, verb, tool) end
                    tools.fs_commit = function(self, path, content, cur, tool, opts) return raw_commit(self, nil, path, content, cur, tool, opts) end
                    local locked_paths = nil
                    tools.with_file_lock = function(self, paths, fn)
                        locked_paths = paths
                        return raw_lock(self, nil, paths, fn)
                    end
                    PATCH_DEF.apply({
                        tools = tools,
                        bus = { emit = function() end },
                        inject = function() end,
                    })
                    local apply = registered.apply_patch

                    -- 1. patch_paths({ resolve = true }) resolves ~/ literally against cwd (matching apply_patch::resolve).
                    local patch = table.concat({
                        "*** Begin Patch",
                        "*** Update File: ~/src.txt",
                        "*** Move to: ~/dst.txt",
                        "@@",
                        "-before",
                        "+after",
                        "*** End Patch",
                    }, "\n")
                    local resolved = assert(mare.text.patch_paths(patch, { resolve = true }))
                    assert(resolved[1].path == EXPECTED_TILDE_SRC, "got " .. tostring(resolved[1].path))
                    assert(resolved[1].move_to == EXPECTED_TILDE_DST, "got " .. tostring(resolved[1].move_to))

                    -- Read ~/src.txt first (required by fs_guard) and record seen content.
                    local content = assert(mare.fs.read(EXPECTED_TILDE_SRC))
                    assert(content == "before\n")
                    local ver = fg.version_of(EXPECTED_TILDE_SRC, content)
                    fg.record(EXPECTED_TILDE_SRC, ver)

                    -- Verify literal ~/ paths are locked (not expanded $HOME).
                    local out = apply.execute({ input = patch })
                    assert(not out.is_error, tostring(out.content))
                    assert(locked_paths[1] == EXPECTED_TILDE_SRC and locked_paths[2] == EXPECTED_TILDE_DST)
                    assert(fg.lock_count() == 0, "lock table must be empty after patch succeeds")

                    -- 2. Repeated rejected patches on distinct nonexistent paths must not leak file_locks entries.
                    for i = 1, 25 do
                        local bad_patch = "*** Begin Patch\n*** Update File: missing_" .. i .. ".txt\n@@\n-a\n+b\n*** End Patch"
                        local rej = apply.execute({ input = bad_patch })
                        assert(rej.is_error)
                    end
                    assert(fg.lock_count() == 0, "expected 0 leaked locks, got " .. fg.lock_count())
                    "#,
            )
            .exec_async(),
        )
        .await
        .unwrap();

    assert!(!tilde_dir.join("src.txt").exists());
    assert_eq!(std::fs::read_to_string(tilde_dir.join("dst.txt")).unwrap(), "after\n");
}

#[test]
fn estimate_bytes_caps_encrypted_content_with_flat_budget() {
    use super::{IMAGE_ESTIMATE_BYTES, TokenEstimateHints, estimate_bytes_with_hints};
    let mut hints = TokenEstimateHints::default();
    hints.capped_fields.insert("encrypted_content".into(), IMAGE_ESTIMATE_BYTES);
    let small = serde_json::json!([{ "type": "compaction", "encrypted_content": "ENC-COMPACTED" }]);
    let huge_blob = "X".repeat(5_000_000);
    let huge = serde_json::json!([{ "type": "compaction", "encrypted_content": huge_blob }]);
    assert!(
        estimate_bytes_with_hints(&small, &hints) < 200,
        "short test blobs remain exact: {}",
        estimate_bytes_with_hints(&small, &hints)
    );
    let est = estimate_bytes_with_hints(&huge, &hints);
    assert!(
        (IMAGE_ESTIMATE_BYTES..=IMAGE_ESTIMATE_BYTES + 200).contains(&est),
        "5MB encrypted_content must use flat conservative budget (~{IMAGE_ESTIMATE_BYTES}B), got {est}"
    );
}

#[test]
fn text_closest_and_patch_paths_resolve_option_are_public() {
    let dir = tempfile::tempdir().unwrap();
    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    super::install(&lua, &mare, dir.path().to_path_buf()).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua.globals()
        .set("EXPECTED_TILDE_SRC", dir.path().join("~").join("src.txt").to_string_lossy().into_owned())
        .unwrap();
    lua.globals()
        .set("EXPECTED_TILDE_DST", dir.path().join("~").join("dst.txt").to_string_lossy().into_owned())
        .unwrap();
    lua.load(
        r#"
            assert(mare.text._patch_paths_resolved == nil, "_patch_paths_resolved must be removed")
            assert(type(mare.text.closest) == "function", "mare.text.closest must be public")

            -- List and set candidates + deterministic tie-breaking + miss.
            assert(mare.text.closest("modle", { "model", "effort", "theme" }) == "model")
            assert(mare.text.closest("modle", { model = true, effort = true, theme = true }) == "model")
            assert(mare.text.closest("ab", { bb = true, aa = true }) == "aa")
            assert(mare.text.closest("zzzzzz", { "model", "effort" }) == nil)
            assert(mare.text.closest("modle", {}) == nil)

            -- patch_paths({ resolve = true }) resolves literally against cwd, matching apply_patch.
            local patch = table.concat({
                "*** Begin Patch",
                "*** Update File: ~/src.txt",
                "*** Move to: ~/dst.txt",
                "@@",
                "-before",
                "+after",
                "*** End Patch",
            }, "\n")
            local unresolved = assert(mare.text.patch_paths(patch))
            assert(unresolved[1].path == "~/src.txt" and unresolved[1].move_to == "~/dst.txt")
            local unresolved_explicit = assert(mare.text.patch_paths(patch, { resolve = false }))
            assert(unresolved_explicit[1].path == "~/src.txt" and unresolved_explicit[1].move_to == "~/dst.txt")
            local resolved = assert(mare.text.patch_paths(patch, { resolve = true }))
            assert(resolved[1].path == EXPECTED_TILDE_SRC, "got " .. tostring(resolved[1].path))
            assert(resolved[1].move_to == EXPECTED_TILDE_DST, "got " .. tostring(resolved[1].move_to))
            "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn token_estimate_requires_wire_hints_for_provider_shapes_and_capped_fields() {
    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    super::install(&lua, &mare, std::env::temp_dir()).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua.load(
        r#"
            assert(type(mare.text.register_estimate_hint) == "function", "register_estimate_hint must exist")
            local payload = string.rep("A", 50000)
            local anthropic = { type = "image", source = { type = "base64", media_type = "image/png", data = payload } }
            local gemini = { inlineData = { mimeType = "image/png", data = payload } }
            local enc = { { type = "compaction", encrypted_content = payload } }

            -- Without wire hints, provider-specific image shapes and opaque ciphertext fields are NOT hardcoded in core.
            assert(mare.text.tokens(anthropic) > 10000, "core must not hardcode Anthropic media_type shape")
            assert(mare.text.tokens(gemini) > 10000, "core must not hardcode Gemini mimeType shape")
            assert(mare.text.tokens(enc) > 10000, "core must not hardcode encrypted_content field")

            -- Wire plugins declare their shapes and capped fields via register_estimate_hint (namespaced).
            local dispose = mare.text.register_estimate_hint("test:wire", {
                image_types = { "input_image" },
                image_mime_keys = { "media_type", "mimeType" },
                capped_fields = { encrypted_content = 4800 },
            })
            assert(type(dispose) == "function", "register_estimate_hint must return a disposer")
            assert(mare.text.tokens(anthropic) < 2500, "Anthropic shape should use flat image budget with hint")
            assert(mare.text.tokens(gemini) < 2500, "Gemini shape should use flat image budget with hint")
            assert(mare.text.tokens(enc) <= 1300, "encrypted_content should use flat cap with hint")

            -- Namespacing and structural validation reject malformed registrations.
            for _, bad_name in ipairs({ "", "bare", ":foo", "foo:", "a::b", "Bad:Caps", "has space:x" }) do
                local ok = pcall(mare.text.register_estimate_hint, bad_name, {})
                assert(not ok, "must reject un-namespaced/invalid hint name: " .. bad_name)
            end
            for _, bad_spec in ipairs({
                { unknown_key = {} },
                { image_types = { "" } },
                { image_types = { 123 } },
                { image_types = { foo = "bar" } },
                { image_mime_keys = "media_type" },
                { capped_fields = { foo = -1 } },
                { capped_fields = { foo = 1.5 } },
                { capped_fields = { [""] = 10 } },
                { capped_fields = { [1] = 10 } },
            }) do
                local ok = pcall(mare.text.register_estimate_hint, "test:invalid", bad_spec)
                assert(not ok, "must reject malformed estimate_hints spec")
            end

            -- Disposing the wire hint restores unhinted estimation.
            dispose()
            assert(mare.text.tokens(anthropic) > 10000, "disposed Anthropic hint must no longer apply")
            assert(mare.text.tokens(gemini) > 10000, "disposed Gemini hint must no longer apply")
            assert(mare.text.tokens(enc) > 10000, "disposed encrypted_content hint must no longer apply")
            "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn non_ascii_mime_does_not_panic_and_single_line_cap_marks_truncated() {
    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    super::install(&lua, &mare, std::env::temp_dir()).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua.load(
        r#"
            -- Non-ASCII mime values whose UTF-8 char spans byte 6 must not panic during token estimation.
            for _, bad_mime in ipairs({ "a中文", "ab中文", "éééé", "图片/png", "image" }) do
                local n = mare.text.tokens({ mime = bad_mime, data = string.rep("x", 100) })
                assert(type(n) == "number" and n > 0)
            end
            -- Case-insensitive ASCII "IMAGE/png" still uses the flat image budget.
            local flat = mare.text.tokens({ mime = "IMAGE/png", data = string.rep("A", 50000) })
            assert(flat < 2500, "expected flat image budget for IMAGE/png, got " .. tostring(flat))
            "#,
    )
    .exec()
    .unwrap();

    // Single line between max_bytes/2 and max_bytes gets capped by cap_line and must report truncated = true.
    let single_line = "a".repeat(30_000);
    let res = super::truncate::truncate(&single_line, 2000, 50 * 1024, super::truncate::Keep::Head, 0);
    assert!(res.text.contains("[line truncated]"), "expected single-line cap marker");
    assert!(res.truncated, "single-line cap must set truncated = true so callers spill full output");

    // Short line within both limits stays untruncated.
    let short = super::truncate::truncate("hello world", 2000, 50 * 1024, super::truncate::Keep::Head, 0);
    assert!(!short.truncated);
}

#[test]
fn estimate_bytes_prices_audio_and_video_from_size_without_double_counting_data() {
    use super::{IMAGE_ESTIMATE_BYTES, TokenEstimateHints, estimate_bytes, estimate_bytes_with_hints};

    // 1. Spill-backed video block (no inline data) is counted from `size`.
    let video_size: usize = 3_000_000; // b64 = 4_000_000 -> b64/500*4 = 32_000 bytes
    let spill_video = serde_json::json!({
        "type": "video",
        "mime": "video/mp4",
        "spill_id": "spill:v1:abc",
        "sha256": "0".repeat(64),
        "size": video_size,
    });
    let est_spill = estimate_bytes(&spill_video);
    assert!(
        (32_000..=32_300).contains(&est_spill),
        "spill-backed video must be estimated from size (~32000B), got {est_spill}"
    );

    // 2. Both `size` and a multi-megabyte `data` present: `data` is subtracted and NOT double-counted.
    let hydrated_video = serde_json::json!({
        "type": "video",
        "mime": "video/mp4",
        "spill_id": "spill:v1:abc",
        "sha256": "0".repeat(64),
        "size": video_size,
        "data": "A".repeat(4_000_000),
    });
    let est_hydrated = estimate_bytes(&hydrated_video);
    assert!(
        est_hydrated.abs_diff(est_spill) <= 32,
        "hydrated video with size+data must match spill-only estimate: spill={est_spill}, hydrated={est_hydrated}"
    );

    // 3. Small video respects the IMAGE_ESTIMATE_BYTES floor.
    let tiny_video = serde_json::json!({ "type": "video", "mime": "video/mp4", "size": 100 });
    assert!(estimate_bytes(&tiny_video) >= IMAGE_ESTIMATE_BYTES);

    // 4. Audio block is estimated from b64/650*4.
    let audio_size: usize = 975_000; // b64 = 1_300_000 -> b64/650*4 = 8_000 bytes
    let spill_audio = serde_json::json!({ "type": "audio", "mime": "audio/wav", "size": audio_size });
    let est_audio = estimate_bytes(&spill_audio);
    assert!((8_000..=8_100).contains(&est_audio), "audio must be estimated from size (~8000B), got {est_audio}");

    // 5. Gemini-shaped inlineData video (with wire mimeType hint) and data:audio/ URL.
    let mut hints = TokenEstimateHints::default();
    hints.image_mime_keys.insert("mimeType".into());
    let gemini_video = serde_json::json!({
        "inlineData": { "mimeType": "video/mp4", "data": "B".repeat(1_000_000) }
    });
    let est_gemini = estimate_bytes_with_hints(&gemini_video, &hints);
    assert!(
        (8_000..=8_200).contains(&est_gemini),
        "Gemini inlineData video must be estimated from b64 length (~8000B), got {est_gemini}"
    );

    let data_audio = serde_json::json!({
        "type": "input_audio",
        "audio_url": format!("data:audio/wav;base64,{}", "C".repeat(1_300_000)),
    });
    let est_url = estimate_bytes(&data_audio);
    assert!((8_000..=8_200).contains(&est_url), "data:audio/ URL must be estimated from b64 (~8000B), got {est_url}");

    // 5b. OpenAI Chat Completions `{ type = "input_audio", input_audio = { data, format } }`.
    let chat_audio = serde_json::json!({
        "type": "input_audio",
        "input_audio": { "data": "D".repeat(1_300_000), "format": "wav" },
    });
    let est_chat = estimate_bytes(&chat_audio);
    assert!(
        (8_000..=8_200).contains(&est_chat),
        "chat input_audio payload must be estimated from b64 (~8000B), got {est_chat}"
    );

    // 6. Without the wire hint, Gemini mimeType is not hardcoded in core.
    assert!(estimate_bytes(&gemini_video) > 900_000);

    // 7. Non-ASCII mime values never panic.
    let bad_mime = serde_json::json!({ "mime": "视频/mp4", "data": "x" });
    assert!(estimate_bytes(&bad_mime) > 0);
}

/// `background` sees through one `bash -c '…'` level (the persistent shell would keep that
/// shell's `&` child too) and stays off for PowerShell and plain `&&` lists.
#[test]
fn shell_parse_reports_a_background_operator_in_the_command_or_its_bash_c_script() {
    let dir = tempfile::tempdir().unwrap();
    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    super::install(&lua, &mare, dir.path().to_path_buf()).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua.load(
        r#"
            local function bg(cmd, shell)
                return mare.text.shell_parse(cmd, { shell = shell or "bash" }).background
            end
            assert(bg("python -m http.server 8000 &") == true)
            assert(bg("bash -c 'sleep 5 &'") == true)
            assert(bg({ "bash", "-c", "sleep 5 & echo started" }) == true)
            assert(bg("make && make test") == false)
            assert(bg("bash -c 'make && make test'") == false)
            assert(bg("Start-Job { sleep 5 } &", "powershell") == false)
            "#,
    )
    .exec()
    .unwrap();
}
