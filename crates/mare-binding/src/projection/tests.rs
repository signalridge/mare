use super::*;

#[tokio::test]
async fn revision_events_coalesce_and_close_or_cancel_wakes_receivers() {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    let wire = mare_shared::wire_projection::hook(&lua).unwrap();
    assert_eq!(wire.revision(), 0);
    let token = tokio_util::sync::CancellationToken::new();
    token.cancel();
    lua.globals().set("cancelled", crate::task::Token(token)).unwrap();
    lua.load(
        r#"
            local p=mare.projection local events=p.subscribe()
            local a=p.register('FAKE_watch_value_one') local b=p.register('FAKE_watch_value_two')
            assert(events:recv()==p.revision())
            a:close() assert(events:recv()==p.revision())
            assert(events:recv(cancelled)==nil)
            events:close() assert(events:recv()==nil)
        "#,
    )
    .exec_async()
    .await
    .unwrap();
    assert_eq!(wire.revision(), lua.load("return mare.projection.revision()").eval::<u64>().unwrap());
}

#[test]
fn a_separate_vm_cannot_restore_parent_references() {
    let parent = Lua::new();
    let mare = parent.create_table().unwrap();
    install(&parent, &mare).unwrap();
    parent.globals().set("mare", mare).unwrap();
    let reference: String =
        parent.load("keep=mare.projection.register('FAKE_parent_secret'); return keep.reference").eval().unwrap();
    let child = Lua::new();
    let mare = child.create_table().unwrap();
    install(&child, &mare).unwrap();
    assert!(restore_json(&child, serde_json::json!({"value":reference}), 0).is_err());
}

#[test]
fn projection_preserves_schema_ordering_metadata() {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    install(&lua, &mare).unwrap();
    let source: Value = lua
        .load(
            r#"return {type='object', ['x-mare-order']={'z','a'}, properties={a={type='string'}, z={type='string'}}}"#,
        )
        .eval()
        .unwrap();
    mare_shared::lua::mark_tool_schema(&lua, &source).unwrap();
    let projected = project(&lua, source).unwrap();
    let json = mare_shared::lua::lua_to_json(&lua, projected).unwrap();
    let keys: Vec<_> = json["properties"].as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, vec!["z", "a"]);
    assert!(json.get("x-mare-order").is_none());
}

#[tokio::test]
async fn exposed_codemode_callback_cannot_restore_a_reference_outside_approved_arguments() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let lua = Lua::new();
            let mare = lua.create_table().unwrap();
            install(&lua, &mare).unwrap();
            crate::sandbox::local::install(&lua, &mare).unwrap();
            lua.globals().set("mare", mare).unwrap();
            let revision: u64 = lua
                .load(
                    r#"
            lease = mare.projection.register('FAKE_unapproved_other_secret')
            reference = lease.reference
            return mare.projection.revision()
        "#,
                )
                .eval()
                .unwrap();
            let context = lua.create_table().unwrap();
            context.set("approval_snapshot", "ordinary-tool-without-hidden-input").unwrap();
            context.set("projection_version", revision).unwrap();
            let callback = lua
                .load(
                    r#"return function()
            -- Build marker fragments in model code; there is no marker in the tool argument.
            local code = "assert(mare == nil); return restore_hidden('[[mare-' .. 'value:' .. " ..
                string.format('%q', reference:sub(14, -3)) .. " .. ']]', revision())"
            assert(not mare.projection.contains(code))
            local sandbox = mare.sandbox.new({expose={
                restore_hidden=mare.projection.restore, revision=mare.projection.revision
            }})
            local result, err = sandbox:run(code)
            assert(result == nil and tostring(err):find('PROJECTION_AUTHORIZATION', 1, true),
                'unapproved codemode callback recovered another registered value')
        end"#,
                )
                .eval::<mlua::Function>()
                .unwrap();
            mare_shared::exec_ctx::run_in(&lua, context, callback, mlua::MultiValue::new()).await.unwrap();
        })
        .await;
}

#[test]
fn projected_validation_uses_the_immutable_original_schema_and_rejects_foreign_markers() {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    crate::codec::install(&lua, &mare).unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua.load(
        r#"
            local p = mare.projection
            local raw = 'FAKE_hidden_"value\\with_escape'
            local lease = p.register(raw)
            local source = {type='object', required={'payload'}, properties={payload={type='string', enum={raw}}}}
            local schema = mare.schema.compile(source)
            local fingerprint = schema:fingerprint()
            source.properties.payload.enum[1] = 'tampered'
            local projected = p.project({payload=raw})
            assert(projected.payload == lease.reference)
            assert(schema:fingerprint() == fingerprint)
            assert(pcall(schema.validate_projected, schema, projected, p.revision()))
            assert(not pcall(schema.validate, schema, projected))
            assert(not pcall(schema.validate_projected, schema, {payload='tampered'}, p.revision()))
            assert(not pcall(schema.validate_projected, schema, {payload='[[mare-value:unknown]]'}, p.revision()))
            assert(not pcall(schema.validate_projected, schema, {payload='[[mare-value:unfinished'}, p.revision()))
            local previous = p.revision()
            lease:close()
            local ok, err = pcall(schema.validate_projected, schema, projected, previous)
            assert(not ok and tostring(err):find('PROJECTION_CHANGED', 1, true))
            assert(not pcall(schema.validate_projected, schema, projected, p.revision()))
        "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn native_authorization_is_exact_single_use_and_preserves_original_arguments() {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    let revision: u64 = lua
        .load(
            r#"
            lease = mare.projection.register('FAKE_approved_payload')
            safe = mare.projection.project({payload='FAKE_approved_payload'})
            other_lease = mare.projection.register('FAKE_other_unapproved_payload')
            other = mare.projection.project({payload='FAKE_other_unapproved_payload'})
            assert(not pcall(mare.projection.restore, safe, mare.projection.revision()))
            return mare.projection.revision()
        "#,
        )
        .eval()
        .unwrap();
    let context = lua.create_table().unwrap();
    context.set("approval_snapshot", "frozen-call-snapshot").unwrap();
    context.set("projection_version", revision).unwrap();
    let arguments = mare_shared::lua::strict_lua_to_json(&lua, lua.globals().get("safe").unwrap()).unwrap();
    context
        .set("projection_authorization", authorize(&lua, arguments, revision, "frozen-call-snapshot").unwrap())
        .unwrap();
    let callback = lua
        .load(
            r#"return function()
            local p = mare.projection
            local ok, err = pcall(p.restore, other, p.revision())
            assert(not ok and tostring(err):find('PROJECTION_AUTHORIZATION', 1, true))
            ok, err = pcall(p.restore, {payload=safe.payload, rewritten='extra'}, p.revision())
            assert(not ok and tostring(err):find('PROJECTION_AUTHORIZATION', 1, true))
            local restored = p.restore(safe, p.revision())
            assert(restored.payload == 'FAKE_approved_payload')
            assert(safe.payload == lease.reference)
            ok, err = pcall(p.restore, safe, p.revision())
            assert(not ok and tostring(err):find('already consumed', 1, true))
            assert(not pcall(p.restore, '[[mare-value:unknown]]', p.revision()))
            lease:close()
            local ok, err = pcall(p.restore, safe, p.revision())
            assert(not ok and tostring(err):find('PROJECTION_AUTHORIZATION', 1, true))
        end"#,
        )
        .eval::<mlua::Function>()
        .unwrap();
    let thread = lua.create_thread(callback).unwrap();
    mare_shared::exec_ctx::bind(&lua, &thread, Some(context)).unwrap();
    thread.resume::<()>(()).unwrap();
}

#[test]
fn lease_projection_scope_and_revision() {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua.load(
        r#"
            local p = mare.projection
            local a = p.register('FAKE_secret_one')
            local b = p.register('FAKE_secret_one_long')
            local rev = p.revision()
            local original = {text='FAKE_secret_one_long FAKE_secret_one', n=12}
            local mt={} setmetatable(original,mt)
            local safe = p.project(original)
            assert(getmetatable(safe)==mt)
            assert(safe.text == b.reference .. ' ' .. a.reference)
            assert(original.text == 'FAKE_secret_one_long FAKE_secret_one')
            assert(p.project(safe).text == safe.text)
            assert(not pcall(p.restore,safe,rev)) -- no plaintext getter outside approved execution
            assert(not tostring(a):find('FAKE'))
            assert(not pcall(p.project, {FAKE_secret_one='key collision'}))
            local cycle={} cycle.self=cycle assert(not pcall(p.project,cycle))
            assert(not pcall(p.register,''))
            local short=p.register('ZZZ'); assert(p.project('ZZZ')==short.reference); short:close()
            assert(not pcall(p.register,'mare-value'))
            assert(not pcall(p.register,a.reference:sub(15,25)))
            assert(not p.project('[[mare-value:FAKE_secret_one]]'):find('FAKE_secret_one',1,true))
            assert(not pcall(p.register,'FAKE_secret_one'))
            assert(not pcall(p.restore, '[[mare-value:unknown]]', rev))
            a:close() a:close()
            assert(not pcall(p.restore,safe,rev))
            assert(not pcall(p.restore,a.reference,p.revision()))
            local d=p.register('FAKE_gc_secret') local old=d.reference d=nil collectgarbage('collect')
            assert(not pcall(p.restore,old,p.revision()))
            local deep={} local tail=deep for i=1,66 do tail.child={} tail=tail.child end
            assert(not pcall(p.project,deep))
            assert(not pcall(p.contains,deep))
            assert(p.project('FAKE_secret_one') == a.reference)
            local c=p.register('FAKE_secret_one')
            assert(c.reference ~= a.reference)
            assert(p.project('FAKE_secret_one') == c.reference)
            assert(not pcall(p.restore,a.reference,p.revision()))
        "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn project_lossy_bounded_stops_copying_at_node_budget_and_replaces_non_utf8_values() {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();

    let big = lua.create_table().unwrap();
    for i in 1..=200_000 {
        big.raw_set(i, i).unwrap();
    }
    lua.gc_collect().unwrap();
    lua.gc_stop();
    let before = lua.used_memory();
    let err = project_lossy_bounded(&lua, Value::Table(big), 1_000).unwrap_err().to_string();
    let grown = lua.used_memory().saturating_sub(before);
    assert!(err.contains("exceeds resource limit"), "{err}");
    assert!(grown < 64 * 1024, "projection copied {grown} bytes before enforcing node budget");
    lua.gc_restart();

    let (projected_ok, lossy_ok): (Table, bool) = lua
        .load(
            r#"
                local lease = mare.projection.register("SECRET_VAL")
                local tbl = { msg = "prefix SECRET_VAL \xff suffix" }
                local out, lossy = mare.projection.project(tbl, { lossy = true })
                assert(out.msg:find(lease.reference, 1, true), "secret must still be projected: " .. out.msg)
                assert(not out.msg:find("SECRET_VAL", 1, true), "secret leaked: " .. out.msg)
                assert(out.msg:find("\u{FFFD}", 1, true), "expected U+FFFD replacement: " .. out.msg)
                return out, lossy
                "#,
        )
        .eval()
        .unwrap();
    assert!(lossy_ok);
    assert!(projected_ok.get::<String>("msg").unwrap().contains('\u{FFFD}'));

    let bad_key = lua.create_table().unwrap();
    bad_key.set(lua.create_string(b"bad\xffkey").unwrap(), "v").unwrap();
    let key_err = project_lossy_bounded(&lua, Value::Table(bad_key), 100).unwrap_err().to_string();
    assert!(key_err.contains("expected UTF-8 key"), "{key_err}");
}

// A registered value is still hidden when it sits inside a non-UTF-8 string whose bytes are
// kept (session memory), and an unchanged table still comes back as a fresh copy.
#[test]
fn preserve_invalid_keeps_bytes_but_projects_registered_values_and_always_copies() {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua.load(
        r#"
            local plain = { nested = { v = "x\xff" } }
            local copy = mare.projection.project(plain, { preserve_invalid = true })
            assert(copy ~= plain and copy.nested ~= plain.nested, "must be a detached copy")
            assert(copy.nested.v == "x\xff", "bytes kept without registrations")
            local lease = mare.projection.register("SECRET_VAL")
            local out = mare.projection.project({ msg = "a\xffSECRET_VAL\xe4\xb8" }, { preserve_invalid = true })
            assert(out.msg == "a\xff" .. lease.reference .. "\xe4\xb8", "got " .. out.msg)
            assert(not pcall(mare.projection.project, {}, { lossy = true, preserve_invalid = true }))
            "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn byte_stream_handles_every_split_including_utf8_and_invalid_bytes() {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua.load(
        r#"
            KEEP_A = mare.projection.register("FAKE_秘密_secret")
            KEEP_B = mare.projection.register("FAKE_秘密_secret_long")
            "#,
    )
    .exec()
    .unwrap();
    let proj = mare_shared::wire_projection::hook(&lua).unwrap();
    let input: Vec<u8> =
        b"prefix FAKE_\xe7\xa7\x98\xe5\xaf\x86_secret_long \xff mid FAKE_\xe7\xa7\x98\xe5\xaf\x86_secret tail".to_vec();
    let expected = proj.project_bytes(&input);
    assert!(!String::from_utf8_lossy(&expected).contains("FAKE_"));
    assert!(expected.contains(&0xff));

    for split in 0..=input.len() {
        let mut stream = proj.byte_stream();
        let mut out = stream.push(&input[..split]);
        out.extend_from_slice(&stream.push(&input[split..]));
        out.extend_from_slice(&stream.finish());
        assert_eq!(out, expected, "split={split}");
        assert!(stream.finish().is_empty());
    }

    // Byte-by-byte streaming across every UTF-8 byte boundary also matches whole-buffer output.
    let mut per_byte = proj.byte_stream();
    let mut out = Vec::new();
    for b in &input {
        out.extend_from_slice(&per_byte.push(std::slice::from_ref(b)));
    }
    out.extend_from_slice(&per_byte.finish());
    assert_eq!(out, expected);
}

#[test]
fn wire_projector_checks_sensitive_keys_and_preserves_envelope_keys_in_json_fallback() {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    let reference: String =
        lua.load(r#"K_LEASE = mare.projection.register("turn_id"); return K_LEASE.reference"#).eval().unwrap();
    let proj = mare_shared::wire_projection::active_projector(&lua).unwrap();
    assert!(proj.check_json_keys(&serde_json::json!({ "safe": "turn_id" })).is_ok());
    assert!(proj.check_json_keys(&serde_json::json!({ "k-turn_id": "v" })).is_err());

    let mut obj = serde_json::json!({ "turn_id": "val-turn_id" });
    proj.project_json(&mut obj);
    assert_eq!(obj["turn_id"], format!("val-{reference}"));
}

#[test]
fn json_projector_and_byte_stream_cover_edge_branches() {
    use mare_shared::wire_projection::ByteStreamProjector as _;

    let bare = Lua::new();
    let empty_proj = JsonProjector::from_lua(&bare).unwrap();
    let mut noop = serde_json::json!({ "a": [1, "x"] });
    empty_proj.project_json_checked(&mut noop).unwrap();
    assert_eq!(noop["a"][1], "x");
    assert!(restore_json(&bare, noop.clone(), 0).is_err());

    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    assert!(JsonProjector::from_lua(&lua).unwrap().check_json_keys(&noop).is_ok());

    let mut raw_stream = stream::ByteStream::new(Arc::clone(&state(&lua).0));
    assert_eq!(raw_stream.push(b"plain"), b"plain");
    assert!(raw_stream.finish().is_empty());

    let reference: String = lua
        .load("KEEP_LEASE = mare.projection.register('SECRET_EDGE_VALUE_123'); return KEEP_LEASE.reference")
        .eval()
        .unwrap();
    let active_proj = JsonProjector::from_lua(&lua).unwrap();
    let mut nested = serde_json::json!({ "arr": [{ "s": "hi SECRET_EDGE_VALUE_123" }, 42] });
    active_proj.project_json_checked(&mut nested).unwrap();
    assert_eq!(nested["arr"][0]["s"], format!("hi {reference}"));
    let mut bad = serde_json::json!({ "arr": [{ "bad-SECRET_EDGE_VALUE_123": "v" }] });
    assert!(active_proj.project_json_checked(&mut bad).is_err());

    let restored = restore_json(&lua, nested, 1).unwrap();
    assert_eq!(restored["arr"][0]["s"], "hi SECRET_EDGE_VALUE_123");
    assert!(restore_json(&lua, serde_json::json!({ "k-SECRET_EDGE_VALUE_123": 1 }), 1).is_err());
    let mut deep = serde_json::json!(1);
    for _ in 0..66 {
        deep = serde_json::json!([deep]);
    }
    assert!(restore_json(&lua, deep, 1).is_err());

    let mut bs = stream::ByteStream::new(Arc::clone(&state(&lua).0));
    // Split 3-byte UTF-8 character across chunks so `truncated_utf8` holds the prefix until completion,
    // and exercise `local_cut` backing up off a multi-byte character boundary plus trailing `pos >= raw_limit`.
    let mut stream_out = bs.push(b"ok-\xe4\xb8");
    stream_out.extend_from_slice(&bs.push(b"\xad-tail"));
    stream_out.extend_from_slice(&bs.finish());
    assert_eq!(String::from_utf8(stream_out).unwrap(), "ok-中-tail");

    let mut bs_boundary = stream::ByteStream::new(Arc::clone(&state(&lua).0));
    let mut part = bs_boundary.push(b"\xff\xe4\xb8\xad12345678901234567890");
    part.extend_from_slice(&bs_boundary.finish());
    assert_eq!(part, b"\xff\xe4\xb8\xad12345678901234567890");
}

#[test]
fn child_inherits_parent_projections_read_only_and_chains_to_grandchild() {
    let parent = Lua::new();
    let p_mare = parent.create_table().unwrap();
    install(&parent, &p_mare).unwrap();
    parent.globals().set("mare", p_mare).unwrap();
    let reference: String = parent
        .load("KEEP_PARENT = mare.projection.register('FAKE_inherited_secret'); return KEEP_PARENT.reference")
        .eval()
        .unwrap();

    let snap = snapshot_for_child(&parent).unwrap();
    assert!(!snap.is_empty());

    let child = Lua::new();
    let c_mare = child.create_table().unwrap();
    install(&child, &c_mare).unwrap();
    child.globals().set("mare", c_mare).unwrap();
    inherit_into(&child, &snap).unwrap();

    let projected: String = child.load("return mare.projection.project('val=FAKE_inherited_secret')").eval().unwrap();
    assert_eq!(projected, format!("val={reference}"));
    let active: bool = child.load("return mare.projection.active()").eval().unwrap();
    assert!(active);
    assert!(restore_json(&child, serde_json::json!({ "value": reference }), 1).is_err());

    // Nested grandchild still inherits the parent's projection from the child VM.
    let grandchild_snap = snapshot_for_child(&child).unwrap();
    let grandchild = Lua::new();
    let g_mare = grandchild.create_table().unwrap();
    install(&grandchild, &g_mare).unwrap();
    grandchild.globals().set("mare", g_mare).unwrap();
    inherit_into(&grandchild, &grandchild_snap).unwrap();
    let g_projected: String =
        grandchild.load("return mare.projection.project('val=FAKE_inherited_secret')").eval().unwrap();
    assert_eq!(g_projected, format!("val={reference}"));
    assert!(restore_json(&grandchild, serde_json::json!({ "value": reference }), 1).is_err());
}

#[test]
fn schema_message_preserves_mare_error_metatable_and_validates_projected_keys() {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();

    // Even when the registry is empty, fabricated [[mare-value:...]] keys must be rejected.
    lua.load(
        r#"
        local p = mare.projection
        local fabricated = "[[mare-value:00000000-0000-0000-0000-000000000000]]"
        local ok_top, err_top = pcall(p.project, { role = "user", [fabricated] = "v" }, { schema = "message" })
        assert(not ok_top and tostring(err_top):find("PROJECTION_INVALID", 1, true), tostring(err_top))
        local ok_nested, err_nested = pcall(p.project, {
            role = "user",
            content = { { type = "tool_call", id = "1", name = "t", arguments = { nested = { [fabricated] = "v" } } } },
        }, { schema = "message" })
        assert(not ok_nested and tostring(err_nested):find("PROJECTION_INVALID", 1, true), tostring(err_nested))
        local ok_bad_schema, err_bad_schema = pcall(p.project, {}, { schema = "unknown_schema" })
        assert(not ok_bad_schema and tostring(err_bad_schema):find("PROJECTION_INVALID", 1, true), tostring(err_bad_schema))
        local ok_bad_type, err_bad_type = pcall(p.project, {}, { schema = 123 })
        assert(not ok_bad_type and tostring(err_bad_type):find("PROJECTION_INVALID", 1, true), tostring(err_bad_type))
        "#,
    )
    .exec()
    .unwrap();

    // Register secrets matching mare.Error keys ("code", "message") plus payload secrets.
    let (err_val, sec_ref): (Value, String) = lua
        .load(
            r#"
            _G.L_CODE = mare.projection.register("code")
            _G.L_MSG = mare.projection.register("message")
            _G.L_SEC = mare.projection.register("SECRET_ERR_TOKEN")
            _G.L_KEY = mare.projection.register("SECRET_MAP_KEY")
            return _G.L_SEC, _G.L_KEY.reference
            "#,
        )
        .eval()
        .unwrap();
    let _ = err_val;
    let mare_err = mare_shared::lua_error::error_value(
        &lua,
        "denied",
        "cannot access SECRET_ERR_TOKEN",
        Value::Table({
            let data = lua.create_table().unwrap();
            data.set("detail", "SECRET_ERR_TOKEN").unwrap();
            data
        }),
    )
    .unwrap();
    lua.globals().set("mare_err", mare_err).unwrap();

    lua.load(format!(
        r#"
            local p = mare.projection
            local proj_err = p.project(mare_err, {{ schema = "message" }})
            assert(getmetatable(proj_err) == getmetatable(mare_err), "mare.Error metatable must be preserved")
            local rendered = tostring(proj_err)
            assert(not rendered:find("SECRET_ERR_TOKEN", 1, true), "secret leaked in tostring: " .. rendered)
            assert(rendered == ("denied: cannot access " .. _G.L_SEC.reference), "unexpected tostring: " .. rendered)
            assert(proj_err.data.detail == _G.L_SEC.reference)

            local msg_ok = p.project({{
                role = "custom",
                custom_type = "note",
                content = {{
                    {{
                        type = "tool_call",
                        id = "c1",
                        name = "tool",
                        arguments = {{
                            nested = {{
                                [{sec_ref:?}] = "SECRET_MAP_KEY",
                                ["prefix_" .. {sec_ref:?} .. "_suffix"] = "ok",
                            }},
                            arr = {{ {{ [{sec_ref:?}] = "SECRET_ERR_TOKEN" }} }},
                        }},
                    }},
                }},
            }}, {{ schema = "message" }})
            assert(msg_ok.role == "custom")
            assert(msg_ok.content[1].arguments.nested[{sec_ref:?}] == {sec_ref:?})
            assert(msg_ok.content[1].arguments.arr[1][{sec_ref:?}] == _G.L_SEC.reference)

            -- Fabricated reference must be rejected even when other secrets are registered.
            local fabricated = "[[mare-value:00000000-0000-0000-0000-000000000000]]"
            local ok_fab_nested = pcall(p.project, {{
                role = "user",
                content = {{ {{ type = "tool_call", id = "c2", name = "t", arguments = {{ nested = {{ [fabricated] = 1 }} }} }} }},
            }}, {{ schema = "message" }})
            assert(not ok_fab_nested, "fabricated ref inside arguments.nested must be rejected")

            local ok_fab_top = pcall(p.project, {{ role = "user", [fabricated] = 1 }}, {{ schema = "message" }})
            assert(not ok_fab_top, "fabricated ref at top-level message must be rejected")

            -- Key combining valid ref with unprojected secret must also be rejected.
            local ok_mixed = pcall(p.project, {{
                role = "user",
                content = {{ {{ type = "tool_call", id = "c3", name = "t", arguments = {{ nested = {{ ["SECRET_MAP_KEY_" .. {sec_ref:?}] = 1 }} }} }} }},
            }}, {{ schema = "message" }})
            assert(not ok_mixed, "unprojected secret segment in projected key must be rejected")

            -- Retired tombstone references stay valid for projected keys while fabricated ones remain rejected.
            _G.L_KEY:close()
            local after_close = p.project({{
                role = "user",
                content = {{ {{ type = "tool_call", id = "c4", name = "t", arguments = {{ nested = {{ [{sec_ref:?}] = "ok" }} }} }} }},
            }}, {{ schema = "message" }})
            assert(after_close.content[1].arguments.nested[{sec_ref:?}] == "ok")
            local ok_fab_after = pcall(p.project, {{
                role = "user",
                content = {{ {{ type = "tool_call", id = "c5", name = "t", arguments = {{ nested = {{ [fabricated] = 1 }} }} }} }},
            }}, {{ schema = "message" }})
            assert(not ok_fab_after)
            "#
        ),
    )
    .exec()
    .unwrap();
}

#[test]
fn schema_journal_entry_and_json_projector_preserve_protocol_fields_and_reject_fabricated_keys() {
    let bare = Lua::new();
    let empty_proj = JsonProjector::from_lua(&bare).unwrap();
    let mut fabricated_empty = serde_json::json!({
        "type": "custom",
        "kind": "test/k",
        "data": { "[[mare-value:00000000-0000-0000-0000-000000000000]]": 1 }
    });
    assert!(
        empty_proj.project_journal_entry_checked(&mut fabricated_empty).is_err(),
        "empty JsonProjector must still reject fabricated [[mare-value:...]] keys"
    );

    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();

    let (ref_role, ref_custom, ref_type, ref_message, ref_payload): (String, String, String, String, String) = lua
        .load(
            r#"
            _G.J_ROLE = mare.projection.register("role")
            _G.J_CUSTOM = mare.projection.register("custom")
            _G.J_TYPE = mare.projection.register("type")
            _G.J_MSG = mare.projection.register("message")
            _G.J_TEXT = mare.projection.register("text")
            _G.J_STATE = mare.projection.register("state")
            _G.J_RUNNING = mare.projection.register("running")
            _G.J_PAYLOAD = mare.projection.register("SECRET_JOURNAL_VAL")
            return _G.J_ROLE.reference, _G.J_CUSTOM.reference, _G.J_TYPE.reference, _G.J_MSG.reference, _G.J_PAYLOAD.reference
            "#,
        )
        .eval()
        .unwrap();

    lua.load(format!(
        r#"
            local p = mare.projection
            local state_entry = p.project({{
                type = "state",
                state = "running",
                created_at_ms = 100,
            }}, {{ schema = "journal_entry" }})
            assert(state_entry.type == "state" and state_entry.state == "running")

            local msg_entry = p.project({{
                type = "message",
                entry_id = "e1",
                created_at_ms = 200,
                message = {{
                    role = "custom",
                    custom_type = "custom",
                    content = {{
                        {{ type = "text", text = "role custom type message SECRET_JOURNAL_VAL" }},
                        {{ type = "tool_call", id = "tc1", name = "tool", arguments = {{ [{ref_role:?}] = "custom" }} }},
                    }},
                }},
            }}, {{ schema = "journal_entry" }})
            assert(msg_entry.type == "message")
            assert(msg_entry.message.role == "custom")
            assert(msg_entry.message.custom_type == {ref_custom:?})
            assert(msg_entry.message.content[1].type == "text")
            assert(
                msg_entry.message.content[1].text
                    == ({ref_role:?} .. " " .. {ref_custom:?} .. " " .. {ref_type:?} .. " " .. {ref_message:?} .. " " .. {ref_payload:?})
            )
            assert(msg_entry.message.content[2].arguments[{ref_role:?}] == {ref_custom:?})

            -- Raw registered non-schema keys in entry.data or message.details must fail closed.
            assert(not pcall(p.project, {{
                type = "custom",
                kind = "k",
                data = {{ role = "admin" }},
            }}, {{ schema = "journal_entry" }}))
            assert(not pcall(p.project, {{
                type = "custom",
                kind = "k",
                data = {{ ["[[mare-value:00000000-0000-0000-0000-000000000000]]"] = "v" }},
            }}, {{ schema = "journal_entry" }}))
            "#
        ),
    )
    .exec()
    .unwrap();

    let proj = JsonProjector::from_lua(&lua).unwrap();
    let mut json_entry = serde_json::json!({
        "type": "message",
        "entry_id": "e2",
        "created_at_ms": 300,
        "message": {
            "role": "custom",
            "custom_type": "custom",
            "content": [
                { "type": "text", "text": "hello role custom SECRET_JOURNAL_VAL" },
                { "type": "tool_call", "id": "tc2", "name": "t", "arguments": { ref_role.clone(): "role" } }
            ]
        }
    });
    proj.project_journal_entry_checked(&mut json_entry).unwrap();
    assert_eq!(json_entry["type"], "message");
    assert_eq!(json_entry["message"]["role"], "custom");
    assert_eq!(json_entry["message"]["custom_type"], ref_custom);
    assert_eq!(json_entry["message"]["content"][0]["type"], "text");
    assert_eq!(json_entry["message"]["content"][0]["text"], format!("hello {ref_role} {ref_custom} {ref_payload}"));
    assert_eq!(json_entry["message"]["content"][1]["arguments"][&ref_role], ref_role);

    let mut json_user = serde_json::json!({
        "type": "message",
        "entry_id": "e3",
        "created_at_ms": 301,
        "message": {
            "role": "user",
            "content": [{ "type": "text", "text": "user role custom" }]
        }
    });
    proj.project_journal_entry_checked(&mut json_user).unwrap();
    assert_eq!(json_user["message"]["role"], "user");
    assert_eq!(json_user["message"]["content"][0]["text"], format!("user {ref_role} {ref_custom}"));

    let mut bad_raw_key = serde_json::json!({
        "type": "custom",
        "kind": "k",
        "data": { "role": "admin" }
    });
    assert!(proj.project_journal_entry_checked(&mut bad_raw_key).is_err());

    let mut bad_fab_key = serde_json::json!({
        "type": "message",
        "message": {
            "role": "user",
            "content": [{ "type": "tool_call", "id": "1", "name": "t", "arguments": { "[[mare-value:00000000-0000-0000-0000-000000000000]]": 1 } }]
        }
    });
    assert!(proj.project_journal_entry_checked(&mut bad_fab_key).is_err());
}

#[test]
fn stop_reason_enum_and_record_type_scoped_journal_classifier() {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    crate::codec::install(&lua, &mare).unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();

    let (ref_filtered, ref_closed, ref_started): (String, String, String) = lua
        .load(
            r#"
            _G.L_FILTERED = mare.projection.register("filtered")
            _G.L_CLOSED = mare.projection.register("closed")
            _G.L_STARTED = mare.projection.register("started")
            _G.L_OTHER = mare.projection.register("other")
            _G.L_STOP = mare.projection.register("stop")
            return _G.L_FILTERED.reference, _G.L_CLOSED.reference, _G.L_STARTED.reference
            "#,
        )
        .eval()
        .unwrap();

    lua.load(format!(
        r#"
        local p = mare.projection
        for _, reason in ipairs({{ "stop", "tool_use", "length", "error", "aborted", "paused", "filtered", "other" }}) do
            local m = p.project({{
                role = "assistant",
                stop_reason = reason,
                raw_stop_reason = reason,
                content = {{}},
            }}, {{ schema = "message" }})
            assert(m.stop_reason == reason, "expected stop_reason preserved: " .. tostring(m.stop_reason))
        end
        local custom_sr = p.project({{
            role = "assistant",
            stop_reason = "filtered-custom",
            content = {{}},
        }}, {{ schema = "message" }})
        assert(custom_sr.stop_reason == ({ref_filtered:?} .. "-custom"))

        local msg_entry = p.project({{
            type = "message",
            entry_id = "e-stop",
            message = {{ role = "assistant", stop_reason = "filtered", content = {{}} }},
        }}, {{ schema = "journal_entry" }})
        assert(msg_entry.message.stop_reason == "filtered")

        -- Scoped state preservation: state/tool_state preserve their enums; opaque/custom project them.
        local state_rec = p.project({{ type = "state", state = "closed", created_at_ms = 1 }}, {{ schema = "journal_entry" }})
        assert(state_rec.state == "closed")

        local tool_state_rec = p.project({{
            type = "tool_state",
            entry_id = "ts1",
            tool_call_id = "tc1",
            name = "read_file",
            state = "started",
            side_effect = "read",
            idempotent = true,
            created_at_ms = 2,
        }}, {{ schema = "journal_entry" }})
        assert(tool_state_rec.state == "started")

        local opaque_rec = p.project({{
            type = "plugin/example",
            entry_id = "op1",
            state = "closed",
        }}, {{ schema = "journal_entry" }})
        assert(opaque_rec.type == "plugin/example")
        assert(opaque_rec.state == {ref_closed:?}, "opaque plugin record must project state: " .. tostring(opaque_rec.state))

        local custom_rec = p.project({{
            type = "custom",
            kind = "x",
            state = "closed",
        }}, {{ schema = "journal_entry" }})
        assert(custom_rec.type == "custom")
        assert(custom_rec.state == {ref_closed:?}, "custom record must project non-schema state: " .. tostring(custom_rec.state))
        "#
    ))
    .exec()
    .unwrap();

    // Register "role" and "state" as keys: opaque plugin record must NOT get Message/State exemptions.
    lua.load(
        r#"
        _G.L_ROLE_KEY = mare.projection.register("role")
        _G.L_STATE_KEY = mare.projection.register("state")
        assert(not pcall(mare.projection.project, {
            type = "plugin/example",
            state = "closed",
        }, { schema = "journal_entry" }))
        assert(not pcall(mare.projection.project, {
            type = "plugin/example",
            message = { role = "user" },
        }, { schema = "journal_entry" }))
        assert(not pcall(mare.projection.project, {
            type = "custom",
            kind = "x",
            state = "closed",
        }, { schema = "journal_entry" }))
        assert(mare.projection.project({
            type = "state",
            state = "closed",
            created_at_ms = 10,
        }, { schema = "journal_entry" }).state == "closed")
        "#,
    )
    .exec()
    .unwrap();

    let proj = JsonProjector::from_lua(&lua).unwrap();
    let mut opaque_json = serde_json::json!({
        "type": "plugin/example",
        "entry_id": "op2",
        "payload": "closed and started"
    });
    proj.project_journal_entry_checked(&mut opaque_json).unwrap();
    assert_eq!(opaque_json["payload"], format!("{ref_closed} and {ref_started}"));
    let mut bad_opaque = serde_json::json!({
        "type": "plugin/example",
        "state": "closed"
    });
    assert!(proj.project_journal_entry_checked(&mut bad_opaque).is_err());
}

#[test]
fn custom_class_error_strips_metatable_and_empty_content_keeps_array_shape() {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    crate::codec::install(&lua, &mare).unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();

    let sec_ref: String = lua
        .load(
            r#"
            _G.L_MT_SEC = mare.projection.register("SECRET_CLASS_DIAG")
            return _G.L_MT_SEC.reference
            "#,
        )
        .eval()
        .unwrap();

    let mare_err =
        mare_shared::lua_error::error_value(&lua, "llm.server", "bad SECRET_CLASS_DIAG", Value::Nil).unwrap();
    lua.globals().set("real_mare_err", mare_err).unwrap();

    lua.load(format!(
        r#"
        local p = mare.projection
        local ErrClass = {{
            __index = {{ message = "SECRET_CLASS_DIAG" }},
            __tostring = function() return "class: SECRET_CLASS_DIAG" end,
        }}
        local thrown = setmetatable({{ code = "err" }}, ErrClass)
        local projected = p.project(thrown, {{ schema = "message" }})
        assert(getmetatable(projected) == nil, "arbitrary metatable must be stripped under schema=message")
        assert(projected.message == nil, "stripped table must not inherit __index.message")
        assert(not tostring(projected):find("SECRET_CLASS_DIAG", 1, true))

        -- Exact llm/projection.lua M.call pattern: normalizes custom class errors while preserving mare.Error.
        local function projection_call(fn, ...)
            local result = table.pack(pcall(fn, ...))
            if not result[1] then
                if type(result[2]) == "table" then
                    local proj = p.project(result[2], {{ schema = "message" }})
                    if getmetatable(result[2]) ~= nil and getmetatable(proj) == nil then
                        local ok_s, s = pcall(tostring, result[2])
                        error((p.project(ok_s and type(s) == "string" and s or "provider error")), 0)
                    end
                    error(proj, 0)
                end
                error((p.project(tostring(result[2]))), 0)
            end
            return table.unpack(result, 2, result.n)
        end

        local ok_cls, err_cls = pcall(projection_call, function()
            error(thrown, 0)
        end)
        assert(not ok_cls)
        assert(type(err_cls) == "string", "custom class error must normalize to projected string")
        assert(err_cls == ("class: " .. {sec_ref:?}), "got: " .. tostring(err_cls))

        local ok_me, err_me = pcall(projection_call, function()
            error(real_mare_err, 0)
        end)
        assert(not ok_me)
        assert(type(err_me) == "table" and getmetatable(err_me) == getmetatable(real_mare_err))
        assert(tostring(err_me) == ("llm.server: bad " .. {sec_ref:?}))

        -- Empty content/items/summary/citations keep JSON array shape while empty arguments stays an object.
        local empty_msg = p.project({{
            role = "assistant",
            stop_reason = "filtered",
            content = {{}},
        }}, {{ schema = "message" }})
        assert(mare.json.encode(empty_msg.content) == "[]", mare.json.encode(empty_msg))

        local empty_args_msg = p.project({{
            role = "assistant",
            content = {{
                {{ type = "tool_call", id = "c1", name = "noop", arguments = {{}} }},
                {{ type = "text", text = "ok", citations = {{}} }},
            }},
            items = {{}},
            summary = {{}},
        }}, {{ schema = "message" }})
        local encoded = mare.json.encode(empty_args_msg)
        assert(encoded:find('"arguments":{{}}', 1, true), "arguments={{}} must stay JSON object: " .. encoded)
        assert(encoded:find('"citations":[]', 1, true), "citations={{}} must encode as []: " .. encoded)
        assert(encoded:find('"items":[]', 1, true), "items={{}} must encode as []: " .. encoded)
        assert(encoded:find('"summary":[]', 1, true), "summary={{}} must encode as []: " .. encoded)
        "#
    ))
    .exec()
    .unwrap();
}

#[test]
fn persisted_keys_allow_cross_vm_replay_and_inheritance_without_allowing_restore_or_fabrication() {
    let vm1 = Lua::new();
    let m1 = vm1.create_table().unwrap();
    install(&vm1, &m1).unwrap();
    vm1.globals().set("mare", m1).unwrap();
    let ref_key: String =
        vm1.load("_K = mare.projection.register('VM1_ARG_KEY_SECRET'); return _K.reference").eval().unwrap();

    let vm2 = Lua::new();
    let m2 = vm2.create_table().unwrap();
    install(&vm2, &m2).unwrap();
    vm2.globals().set("mare", m2).unwrap();
    let fabricated = "[[mare-value:00000000-0000-0000-0000-000000000000]]";

    // Before loading persisted keys, vm2 rejects ref_key as fabricated.
    let before_ok: bool = vm2
        .load(format!(
            r#"return pcall(mare.projection.project, {{
                role = "assistant",
                content = {{ {{ type = "tool_call", id = "1", name = "t", arguments = {{ [{ref_key:?}] = "v" }} }} }},
            }}, {{ schema = "message" }})"#
        ))
        .eval()
        .unwrap();
    assert!(!before_ok);

    // String values and malformed tokens must NOT be recorded; only valid UUID object keys are recorded.
    let persisted = vec![serde_json::json!({
        "type": "message",
        "entry_id": "m1",
        "message": {
            "role": "assistant",
            "content": [
                { "type": "text", "text": "[[mare-value:11111111-1111-4111-8111-111111111111]]" },
                {
                    "type": "tool_call",
                    "id": "tc1",
                    "name": "t",
                    "arguments": {
                        format!("pre_{ref_key}_post"): "ok",
                        "[[mare-value:not-a-uuid]]": "ignored"
                    }
                }
            ]
        }
    })];
    record_persisted_keys(&vm2, &persisted);

    // Replaying ref_key succeeds in vm2 (both Lua walker and JsonProjector), while fabricated/text-only/malformed fail.
    vm2.load(format!(
        r#"
        local p = mare.projection
        assert(not p.active(), "historical_refs alone must not mark projection active")
        local ok_replay = p.project({{
            role = "assistant",
            content = {{ {{ type = "tool_call", id = "tc1", name = "t", arguments = {{ [{ref_key:?}] = "v", ["x_" .. {ref_key:?} .. "_y"] = 2 }} }} }},
        }}, {{ schema = "message" }})
        assert(ok_replay.content[1].arguments[{ref_key:?}] == "v")
        assert(not pcall(p.project, {{
            role = "assistant",
            content = {{ {{ type = "tool_call", id = "tc2", name = "t", arguments = {{ [{fabricated:?}] = "v" }} }} }},
        }}, {{ schema = "message" }}))
        assert(not pcall(p.project, {{
            role = "assistant",
            content = {{ {{ type = "tool_call", id = "tc3", name = "t", arguments = {{ ["[[mare-value:11111111-1111-4111-8111-111111111111]]"] = "v" }} }} }},
        }}, {{ schema = "message" }}))
        assert(not pcall(p.project, {{
            role = "assistant",
            content = {{ {{ type = "tool_call", id = "tc4", name = "t", arguments = {{ ["[[mare-value:not-a-uuid]]"] = "v" }} }} }},
        }}, {{ schema = "message" }}))
        assert(not pcall(p.restore, {ref_key:?}, p.revision()))
        "#
    ))
    .exec()
    .unwrap();

    assert!(restore_json(&vm2, serde_json::json!({ "v": ref_key }), 0).is_err());

    let proj2 = JsonProjector::from_lua(&vm2).unwrap();
    let mut replay_entry = serde_json::json!({
        "type": "message",
        "entry_id": "m2",
        "message": {
            "role": "assistant",
            "content": [{ "type": "tool_call", "id": "tc1", "name": "t", "arguments": { ref_key.clone(): "v" } }]
        }
    });
    proj2.project_journal_entry_checked(&mut replay_entry).unwrap();

    // Child VM inherits historical_refs without enabling restore or active secret masking.
    let child_snap = snapshot_for_child(&vm2).unwrap();
    assert!(!child_snap.is_empty());
    let child = Lua::new();
    let mc = child.create_table().unwrap();
    install(&child, &mc).unwrap();
    child.globals().set("mare", mc).unwrap();
    inherit_into(&child, &child_snap).unwrap();
    child
        .load(format!(
            r#"
            assert(not mare.projection.active())
            local out = mare.projection.project({{
                role = "assistant",
                content = {{ {{ type = "tool_call", id = "tc1", name = "t", arguments = {{ [{ref_key:?}] = "v" }} }} }},
            }}, {{ schema = "message" }})
            assert(out.content[1].arguments[{ref_key:?}] == "v")
            assert(not pcall(mare.projection.restore, {ref_key:?}, mare.projection.revision()))
            "#
        ))
        .exec()
        .unwrap();
}

#[test]
fn stop_reason_scoped_to_top_level_message_and_tool_state_matches_contract() {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    crate::codec::install(&lua, &mare).unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();

    let (ref_filtered, ref_provider, ref_user, ref_finished, ref_cancelled, ref_failed): (
        String,
        String,
        String,
        String,
        String,
        String,
    ) = lua
        .load(
            r#"
            _G.S_FILTERED = mare.projection.register("filtered")
            _G.S_PROVIDER = mare.projection.register("provider")
            _G.S_USER = mare.projection.register("user")
            _G.S_PREPARED = mare.projection.register("prepared")
            _G.S_STARTED = mare.projection.register("started")
            _G.S_COMPLETED = mare.projection.register("completed")
            _G.S_FINISHED = mare.projection.register("finished")
            _G.S_CANCELLED = mare.projection.register("cancelled")
            _G.S_FAILED = mare.projection.register("failed")
            return _G.S_FILTERED.reference, _G.S_PROVIDER.reference, _G.S_USER.reference,
                _G.S_FINISHED.reference, _G.S_CANCELLED.reference, _G.S_FAILED.reference
            "#,
        )
        .eval()
        .unwrap();

    lua.load(format!(
        r#"
        local p = mare.projection

        local msg = p.project({{
            role = "assistant",
            stop_reason = "filtered",
            error_data = {{ stop_reason = "filtered" }},
            remote = {{
                stop_reason = "filtered",
                items = {{ {{ type = "compaction", stop_reason = "filtered" }} }},
            }},
            content = {{
                {{ type = "provider.ext", stop_reason = "filtered", role = "user" }},
                {{
                    type = "text",
                    text = "ok",
                    stop_reason = "filtered",
                    items = {{}},
                    citations = {{ {{ url = "https://example.test", stop_reason = "filtered" }} }},
                }},
            }},
        }}, {{ schema = "message" }})
        assert(msg.stop_reason == "filtered", "top-level stop_reason must be preserved")
        assert(msg.error_data.stop_reason == {ref_filtered:?})
        assert(msg.remote.stop_reason == {ref_filtered:?})
        assert(msg.remote.items[1].type == "compaction")
        assert(msg.remote.items[1].stop_reason == {ref_filtered:?})
        assert(msg.content[1].type == ({ref_provider:?} .. ".ext"))
        assert(msg.content[1].stop_reason == {ref_filtered:?})
        assert(msg.content[1].role == {ref_user:?})
        assert(msg.content[2].type == "text")
        assert(msg.content[2].stop_reason == {ref_filtered:?})
        assert(msg.content[2].citations[1].stop_reason == {ref_filtered:?})
        assert(mare.json.encode(msg.content[2].items) == "[]")

        local journal_msg = p.project({{
            type = "message",
            entry_id = "e-block-stop",
            message = {{
                role = "assistant",
                stop_reason = "filtered",
                content = {{ {{ type = "provider.ext", stop_reason = "filtered" }} }},
            }},
        }}, {{ schema = "journal_entry" }})
        assert(journal_msg.message.stop_reason == "filtered")
        assert(journal_msg.message.content[1].stop_reason == {ref_filtered:?})

        for _, allowed in ipairs({{ "prepared", "started", "completed" }}) do
            local rec = p.project({{
                type = "tool_state",
                entry_id = "ts-" .. allowed,
                tool_call_id = "tc1",
                name = "read_file",
                state = allowed,
                created_at_ms = 1,
            }}, {{ schema = "journal_entry" }})
            assert(rec.state == allowed, "expected tool_state preserved: " .. allowed .. " got " .. tostring(rec.state))
        end

        local expected_projected = {{
            finished = {ref_finished:?},
            cancelled = {ref_cancelled:?},
            failed = {ref_failed:?},
        }}
        for disallowed, expected_ref in pairs(expected_projected) do
            local rec = p.project({{
                type = "tool_state",
                entry_id = "ts-" .. disallowed,
                tool_call_id = "tc1",
                name = "read_file",
                state = disallowed,
                created_at_ms = 2,
            }}, {{ schema = "journal_entry" }})
            assert(rec.state == expected_ref, "expected non-contract tool_state projected: " .. disallowed)
        end
        "#
    ))
    .exec()
    .unwrap();

    let proj = JsonProjector::from_lua(&lua).unwrap();
    let mut json_msg = serde_json::json!({
        "type": "message",
        "entry_id": "je-1",
        "message": {
            "role": "assistant",
            "stop_reason": "filtered",
            "content": [{ "type": "provider.ext", "stop_reason": "filtered" }]
        }
    });
    proj.project_journal_entry_checked(&mut json_msg).unwrap();
    assert_eq!(json_msg["message"]["stop_reason"], "filtered");
    assert_eq!(json_msg["message"]["content"][0]["stop_reason"], ref_filtered);

    for allowed in ["prepared", "started", "completed"] {
        let mut rec = serde_json::json!({
            "type": "tool_state",
            "entry_id": format!("j-{allowed}"),
            "tool_call_id": "tc1",
            "name": "read_file",
            "state": allowed,
            "created_at_ms": 1
        });
        proj.project_journal_entry_checked(&mut rec).unwrap();
        assert_eq!(rec["state"], allowed);
    }
    for (disallowed, expected_ref) in
        [("finished", &ref_finished), ("cancelled", &ref_cancelled), ("failed", &ref_failed)]
    {
        let mut rec = serde_json::json!({
            "type": "tool_state",
            "entry_id": format!("j-{disallowed}"),
            "tool_call_id": "tc1",
            "name": "read_file",
            "state": disallowed,
            "created_at_ms": 2
        });
        proj.project_journal_entry_checked(&mut rec).unwrap();
        assert_eq!(rec["state"], expected_ref.as_str());
    }
}

#[test]
fn compacted_remote_items_preserve_retained_message_roles_while_projecting_opaque_blocks() {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    crate::codec::install(&lua, &mare).unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();

    let (ref_user, ref_assistant, ref_filtered, ref_provider, ref_secret, ref_message): (
        String,
        String,
        String,
        String,
        String,
        String,
    ) = lua
        .load(
            r#"
            _G.K_USER = mare.projection.register("user")
            _G.K_ASST = mare.projection.register("assistant")
            _G.K_DEV = mare.projection.register("developer")
            _G.K_FILT = mare.projection.register("filtered")
            _G.K_PROV = mare.projection.register("provider")
            _G.K_SEC = mare.projection.register("COMPACT_SECRET_VAL")
            _G.K_MSG = mare.projection.register("message")
            return _G.K_USER.reference, _G.K_ASST.reference, _G.K_FILT.reference,
                _G.K_PROV.reference, _G.K_SEC.reference, _G.K_MSG.reference
            "#,
        )
        .eval()
        .unwrap();

    lua.load(format!(
        r#"
        local p = mare.projection
        local msg = p.project({{
            role = "user",
            compaction = true,
            content = {{
                {{ type = "text", text = "summary COMPACT_SECRET_VAL" }},
                {{ type = "provider.ext", role = "user", stop_reason = "filtered" }},
            }},
            remote = {{
                provider_id = "remote-provider",
                model_id = "remote-model",
                items = {{
                    {{
                        type = "message",
                        role = "user",
                        content = {{
                            {{ type = "input_text", text = "user said COMPACT_SECRET_VAL" }},
                            {{ type = "provider.ext", role = "user", stop_reason = "filtered" }},
                        }},
                    }},
                    {{
                        type = "message",
                        role = "assistant",
                        status = "completed",
                        content = {{
                            {{ type = "output_text", text = "assistant replied COMPACT_SECRET_VAL" }},
                        }},
                    }},
                    {{
                        role = "user",
                        content = {{
                            {{ type = "input_text", text = "typeless COMPACT_SECRET_VAL" }},
                        }},
                    }},
                    {{
                        type = "message",
                        role = "developer",
                        content = {{
                            {{ type = "input_text", text = "stale instructions" }},
                        }},
                    }},
                    {{
                        type = "compaction",
                        encrypted_content = "ENC-COMPACT_SECRET_VAL",
                        role = "user",
                        stop_reason = "filtered",
                    }},
                    {{
                        type = "provider.ext",
                        role = "user",
                        stop_reason = "filtered",
                        content = {{ {{ type = "text", text = "opaque" }} }},
                    }},
                    {{
                        role = "user",
                        stop_reason = "filtered",
                    }},
                    {{
                        type = "message",
                        text = "non-role message-typed opaque block",
                    }},
                }},
            }},
        }}, {{ schema = "message", lossy = true }})

        assert(msg.role == "user")
        assert(msg.content[2].role == {ref_user:?}, "content block role must still be projected")
        assert(msg.content[2].stop_reason == {ref_filtered:?})

        local items = msg.remote.items
        assert(items[1].type == "message", "retained message type='message' must be preserved")
        assert(items[1].role == "user", "retained user role must be preserved")
        assert(items[1].content[1].type == "input_text")
        assert(items[1].content[1].text == ({ref_user:?} .. " said " .. {ref_secret:?}))
        assert(items[1].content[2].type == ({ref_provider:?} .. ".ext"))
        assert(items[1].content[2].role == {ref_user:?}, "nested opaque block role inside retained message content must be projected")
        assert(items[1].content[2].stop_reason == {ref_filtered:?})

        assert(items[2].type == "message")
        assert(items[2].role == "assistant", "retained assistant role must be preserved")
        assert(items[2].content[1].type == "output_text")
        assert(items[2].content[1].text == ({ref_assistant:?} .. " replied " .. {ref_secret:?}))

        assert(items[3].role == "user", "typeless retained message with content must preserve role")
        assert(items[3].content[1].text == ("typeless " .. {ref_secret:?}))

        assert(items[4].type == "message")
        assert(items[4].role == "developer", "developer message role inside items must be preserved for filtering")

        assert(items[5].type == "compaction")
        assert(items[5].encrypted_content == ("ENC-" .. {ref_secret:?}))
        assert(items[5].role == {ref_user:?}, "compaction item role must still be projected")
        assert(items[5].stop_reason == {ref_filtered:?}, "compaction item stop_reason must still be projected")

        assert(items[6].type == ({ref_provider:?} .. ".ext"))
        assert(items[6].role == {ref_user:?}, "opaque provider.ext block inside items must still project role")
        assert(items[6].stop_reason == {ref_filtered:?})

        assert(items[7].role == {ref_user:?}, "arbitrary object without content or type='message' must project role")
        assert(items[7].stop_reason == {ref_filtered:?})

        assert(items[8].type == {ref_message:?}, "non-message object without protocol role must project type='message'")
        "#
    ))
    .exec()
    .unwrap();
}
