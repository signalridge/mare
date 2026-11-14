use mlua::Lua;
async fn run(source: &str) -> mlua::Result<()> {
    let lua = Lua::new();
    let mare = lua.create_table()?;
    super::local::install(&lua, &mare)?;
    crate::task::install(&lua, &mare)?;
    lua.globals().set("mare", mare)?;
    tokio::task::LocalSet::new().run_until(lua.load(source).exec_async()).await
}
#[tokio::test]
async fn strict_bridge_and_capability_boundary() {
    run(r#"
      local vm = mare.sandbox.new { expose = { echo = function(v) return v end } }
      local r, e = vm:run([[assert(not io and not os and not require and not load and not debug and not mare)
        local v = echo(json.decode('{"a":null,"b":[],"c":9007199254740993}'))
        assert(v.a == json.null and #v.b == 0 and v.c == 9007199254740993)
        assert(json.encode(v.b) == '[]')
        assert(not pcall(echo, {f=function() end}))
        local t = {}; t.self=t; assert(not pcall(echo,t))
        return v]])
      assert(r, e); assert(r.result.c == 9007199254740993)
      assert(not vm:run('return 1'))
    "#)
    .await
    .unwrap();
}
#[tokio::test]
async fn limits_cannot_be_swallowed() {
    tokio::time::timeout(std::time::Duration::from_secs(3), run(r#"
      local r,e = mare.sandbox.new { max_instructions=10000 }:run('while true do pcall(function() while true do end end) end')
      assert(not r and e:find('instruction limit'),e)
      r,e = mare.sandbox.new {max_bytes=128}:run([[while true do pcall(print,string.rep('x',100)) end]])
      assert(not r and e:find('byte limit'),e)
      local c=mare.task.token(); c:cancel()
      r,e=mare.sandbox.new {cancel=c}:run('return 1'); assert(not r and e:find('cancelled'),e)
    "#)).await.unwrap().unwrap();
}
#[tokio::test]
async fn invalid_limits_memory_and_reserved_names() {
    run(r#"
      assert(not pcall(mare.sandbox.new,{timeout_ms=0}))
      assert(not pcall(mare.sandbox.new,{timeout_ms=1.5}))
      assert(not pcall(mare.sandbox.new,{expose={print=function() end}}))
      local r,e=mare.sandbox.new {memory_bytes=200000}:run([[return string.rep('x',1000000)]])
      assert(not r and e:find('memory'),e)
    "#)
    .await
    .unwrap();
}

#[tokio::test]
async fn timer_scopes_and_explicit_no_deadline() {
    run(r#"
      local vm = mare.sandbox.new {
        timeout_ms = false,
        expose = {
          yield_host = function()
            mare.task.yield()
            return true
          end,
        },
      }
      local r, e = vm:run([[
        local count = 0
        setTimeout(function() count = count + 1 end, 0)
        local id = setTimeout(function() count = 99 end, 0)
        clearTimeout(id)
        while count == 0 do
          yield_host()
        end
        return count
      ]])
      assert(r and r.result == 1, e)
      local r2, e2 = mare.sandbox.new{}:run('return nil')
      assert(r2, e2)
    "#)
    .await
    .unwrap();
}
