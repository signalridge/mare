use super::*;

#[test]
fn buffers_are_byte_exact_independent_and_snapshots_are_immutable() {
    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua.load(
        r#"
        local a, b = mare.stream.buffer(), mare.stream.buffer()
        assert(a:len() == 0 and a:snapshot() == "")
        a:append("a\0")
        local first = a:snapshot()
        a:append("\195")
        a:append("\169")
        b:append("other")
        assert(a:len() == 4 and a:snapshot() == "a\0\195\169")
        assert(first == "a\0" and b:snapshot() == "other")
        a:clear()
        assert(a:len() == 0 and a:snapshot() == "")
        assert(first == "a\0" and b:snapshot() == "other")
        a:append("again")
        assert(a:snapshot() == "again")
        "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn coalescer_preserves_event_order_and_samples_the_supplied_clock() {
    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua.load(
        r#"
        local c = mare.stream.coalescer()
        assert(not c:has_pending() and c:flush(17) == nil)
        assert(c:append("text_delta", nil, "a"))
        assert(not c:due(49) and c:due(50))
        local a = c:flush(50)
        assert(a.type == "text_delta" and a.tool_call_id == nil and a.delta == "a")
        assert(c:append("tool_call_delta", "id\0x", "{"))
        assert(c:append("tool_call_delta", "id\0x", "}"))
        assert(not c:append("tool_call_delta", "other", "ignored"))
        assert(not c:append("thinking_delta", "id\0x", "ignored"))
        assert(not c:due(99) and c:due(100))
        local b = c:flush(100)
        assert(b.type == "tool_call_delta" and b.tool_call_id == "id\0x" and b.delta == "{}")
        assert(not c:has_pending())
        assert(c:append("text_delta", nil, "pending"))
        local pending = c:take_pending()
        assert(pending.type == "text_delta" and pending.delta == "pending")
        assert(c:append("thinking_delta", "x", "nested"))
        c:append_after_flush("text_delta", nil, "+outer")
        assert(not c:due(149) and c:due(150))
        local nested = c:flush(150)
        assert(nested.type == "thinking_delta" and nested.tool_call_id == "x" and nested.delta == "nested+outer")
        "#,
    )
    .exec()
    .unwrap();
}
