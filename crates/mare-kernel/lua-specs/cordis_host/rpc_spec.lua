-- Host plugin `rpc` (crates/mare-kernel/lua/mare_kernel/plugins/rpc.lua; SPEC 5.8.3 parts four and
-- seven, fidelity A3): a remote hook is a listener on the connection's fiber, attaches only to the
-- events and modes the protocol allows remotely, and goes with the connection. Reference: dsh gateway
-- remote waterfall (pass on / give a result / reject), plus mare's `hooks.next` rewrite.
local describe = mare.test.describe
local it = mare.test.it
local expect = mare.test.expect

local booted = require("mare_kernel.test").boot()
local cordis, host = booted.cordis, booted.host
local Rpc = require("mare_kernel.plugins.rpc")

-- stub prims.rpc: the remote table, and a scripted remote whose answers the test sets per call
local function stub(answer)
	local sent = {}
	local prims = { rpc = {} }
	local modes = {
		["agent/queue"] = "emit",
		["request/prepare"] = "serial",
		["probe/collect"] = "parallel",
		["request/build"] = "waterfall",
	}
	function prims.rpc.remote_mode(event)
		return modes[event]
	end
	-- the hook prims carry the event's arguments as `args` (projected by Rust; as they are here)
	local function with_args(params, ...)
		params.args = table.pack(...)
		params.args.n = nil
		return params
	end
	function prims.rpc.revoked()
		return nil
	end
	function prims.rpc.notify_hook(id, params, ...)
		sent[#sent + 1] = { id = id, method = "hook.notify", params = with_args(params, ...) }
	end
	function prims.rpc.call_hook(id, params, ...)
		sent[#sent + 1] = { id = id, method = "hook.call", params = with_args(params, ...) }
		return answer(params)
	end
	return prims, sent
end

local function setup(answer)
	local prims, sent = stub(answer)
	local root = cordis.Context.new({ host = host })
	cordis.await(root:use(Rpc, { prims = prims }))
	local rpc = root:get("rpc")
	cordis.await(rpc:connect(1))
	return root, rpc, sent
end

describe("rpc host plugin", function()
	it("refuses events and modes the protocol does not allow remotely", function()
		local _, rpc = setup(function() end)
		local ok, err = pcall(rpc.hook, rpc, 1, "h1", "tool/before", "policy")
		expect.eq(ok, false)
		expect.eq(err.code, "invalid_arguments")
		-- a synchronous-only event, or the wrong mode for an allowed one
		ok, err = pcall(rpc.hook, rpc, 1, "h2", "request/build", "emit")
		expect.eq(ok, false)
		expect.eq(err.code, "invalid_arguments")
	end)

	it("notifies on emit, asks on serial and parallel, and the answer is the listener's result", function()
		local root, rpc, sent = setup(function(params)
			return { value = "from-remote:" .. params.event }
		end)
		rpc:hook(1, "n", "agent/queue", "emit")
		rpc:hook(1, "s", "request/prepare", "serial")
		rpc:hook(1, "p", "probe/collect", "parallel")
		root:emit("agent/queue", { size = 2 })
		expect.eq(sent[1].method, "hook.notify")
		expect.eq(sent[1].params.mode, "emit")
		expect.eq(sent[1].params.args[1].size, 2)
		local first = cordis.await(root:serial("request/prepare", "x"))
		expect.eq(first, "from-remote:request/prepare")
		cordis.await(root:parallel("probe/collect"))
		expect.eq(sent[#sent].method, "hook.call")
		expect.eq(sent[#sent].params.mode, "parallel")
	end)

	it("lets a remote waterfall step pass on, short-circuit, or rewrite the inner value", function()
		local mode
		local rpc_ref
		local root, rpc = setup(function(params)
			if mode == "pass" then
				return { next = true }
			elseif mode == "short" then
				return { value = "short" }
			end
			-- rewrite: ask for the inner value first (hooks.next), then answer with a changed one
			local inner = rpc_ref:next(1, params.nextId)
			return { value = inner .. "+remote" }
		end)
		rpc_ref = rpc
		rpc:hook(1, "w", "request/build", "waterfall")
		local function run()
			return cordis.await(root:waterfall("request/build", function()
				return "base"
			end))
		end
		mode = "pass"
		expect.eq(run(), "base")
		mode = "short"
		expect.eq(run(), "short")
		mode = "rewrite"
		expect.eq(run(), "base+remote")
		-- a nextId is good for one step only
		local ok, err = pcall(rpc.next, rpc, 1, "w:1")
		expect.eq(ok, false)
		expect.eq(err.code, "invalid_arguments")
	end)

	it("drops the connection's hooks when it closes", function()
		local root, rpc, sent = setup(function()
			return { value = "late" }
		end)
		rpc:hook(1, "n", "agent/queue", "emit")
		cordis.await(rpc:disconnect(1))
		root:emit("agent/queue", {})
		expect.eq(#sent, 0)
		local ok, err = pcall(rpc.hook, rpc, 1, "n2", "agent/queue", "emit")
		expect.eq(ok, false)
		expect.eq(err.code, "inactive_ctx")
	end)

	it("forgets a connection that closes before its fiber applied", function()
		local _, rpc = setup(function() end)
		-- not awaited: the fiber's apply is a later job, and the connection closes first
		rpc:connect(2)
		expect.eq(rpc:context(2) ~= nil, true)
		cordis.await(rpc:disconnect(2))
		cordis.tick(host)
		expect.eq(rpc:context(2), nil)
		expect.eq(rpc.nexts[2], nil)
	end)
end)
