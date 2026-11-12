use super::*;

#[test]
fn buffers_are_byte_exact_independent_and_snapshots_are_immutable() {
    let lua = mlua::Lua::new();
    let mare = lua.create_table().unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua.load(
        r#"
        local a, b = mare._stream_buffer(), mare._stream_buffer()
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
