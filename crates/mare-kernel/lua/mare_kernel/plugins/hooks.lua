-- Host plugin `hooks` (API6 B16, fable-content.md §7.4): unified `hooks.subscribe` service
-- for Cordis bus events and policy decision/rewrite points, used by both Lua plugins and RPC
-- clients (through `callback.call` and `registrations.release`).
local cordis = require("cordis")
local calls = require("mare_kernel.calls")

local function fail(code, message)
	error(calls.coded(code, message), 0)
end

local function in_list(list, value)
	for _, item in ipairs(list or {}) do
		if item == value then
			return true
		end
	end
	return false
end

local function is_envelope(v)
	return type(v) == "table" and getmetatable(v) == nil
end

local function is_null(rpc, v)
	return v == nil or v == cordis.null or (rpc ~= nil and rpc.null ~= nil and v == rpc.null)
end

local function as_owner(prims, owner_id, fn)
	if not owner_id then
		return fn()
	end
	local results = prims.owner.enter(owner_id, function()
		return table.pack(pcall(fn))
	end)
	if not results[1] then
		error(results[2], 0)
	end
	return table.unpack(results, 2, results.n)
end

return function(prims, Service)
	local FALLBACK_CONTRACT = {
		doc = "Subscribe to Cordis bus events and policy decision points.",
		methods = {
			subscribe = {
				doc = "Subscribe `handle(event, mode, args)` to an event or decision point.",
				expose = "both",
				access = "peer",
				params = {
					type = "object",
					properties = {
						event = { type = "string" },
						priority = { type = "integer" },
						prepend = { type = "boolean" },
						timeout_ms = { type = "integer" },
					},
					required = { "event" },
					additionalProperties = false,
				},
				order = { "event", "..." },
				registration = true,
				callbacks = { handle = "fun(event: string, mode: string, args: any[]): any" },
			},
		},
	}

	local Hooks = cordis.class("HooksService", Service)

	function Hooks:constructor(ctx)
		local owner = prims.owner.open("hooks", "root")
		ctx:effect(function()
			return function()
				prims.owner.close(owner)
			end
		end, "owner")
		self.inflight = {}
		ctx:on("option/changed", function()
			local rpc = prims.rpc
			for slot in pairs(self.inflight) do
				if not slot.revoked then
					slot.revoked = rpc.revoked(slot.conn_id, slot.event)
				end
			end
		end)
		local declared = prims.contracts and prims.contracts.declared and prims.contracts.declared("hooks")
		local options = not declared and { contract = FALLBACK_CONTRACT } or nil
		prims.owner.enter(owner, Hooks.super.constructor, self, ctx, "hooks", options)
	end

	local function resolve_caller(caller_ctx)
		local rpc_svc = caller_ctx:get("rpc")
		local conn_id, owner_id
		for f in calls.fibers_up(caller_ctx and caller_ctx.fiber) do
			if not conn_id and rpc_svc and rpc_svc.ids then
				conn_id = rpc_svc.ids[f]
			end
			if not owner_id then
				owner_id = conn_id or calls.owners[f]
			end
			if conn_id and owner_id then
				break
			end
		end
		return conn_id, owner_id
	end

	local function call_tracked(self, conn_id, event, fn, ...)
		if not conn_id then
			return true, fn(...)
		end
		local slot = { conn_id = conn_id, event = event }
		self.inflight[slot] = true
		local _cleanup <close> = setmetatable({}, {
			__close = function()
				self.inflight[slot] = nil
			end,
		})
		local ok, reply = pcall(fn, ...)
		self.inflight[slot] = nil
		return ok, reply, slot.revoked
	end

	local function invoke_handle(rpc, opts, event, mode, args)
		if opts.timeout_ms ~= nil then
			return rpc.with_timeout(opts.timeout_ms, opts.handle, event, mode, args)
		end
		return opts.handle(event, mode, args)
	end

	function Hooks:subscribe(event, opts)
		opts = opts or {}
		local handle = opts.handle
		if type(handle) ~= "function" then
			fail("invalid_arguments", "`handle` callback is required")
		end
		local this = self
		local caller = self.ctx
		local conn_id, owner_id = resolve_caller(caller)
		local rpc = prims.rpc
		local prepend = opts.prepend == true or (type(opts.priority) == "number" and opts.priority > 0)
		local points = prims.policy and prims.policy.points or {}
		local rewrite_points = prims.policy and prims.policy.rewrite_points or {}
		local is_policy = in_list(points, event)
		local is_rewrite = in_list(rewrite_points, event)

		if is_policy or is_rewrite then
			prims.policy.unconfined(("a %s on `%s`"):format(is_policy and "voter" or "rewriter", event))
			if conn_id then
				local refused = rpc.may_subscribe(conn_id, event)
				if refused then
					fail("invalid_arguments", refused)
				end
			end
			local policy = caller:get("policy")
			if not policy then
				fail("unavailable", "the policy host plugin is not running")
			end
			local function make_policy_fn()
				if is_policy then
					return function(...)
						local args
						if conn_id then
							local why = rpc.revoked(conn_id, event)
							if why then
								return { decision = "deny", reason = "RPC host hook: " .. why }
							end
							args = rpc.project(event, ...)
						else
							args = table.pack(...)
							args.n = nil
						end
						local ok, reply, mid_revoked = call_tracked(this, conn_id, event, handle, event, "policy", args)
						if not ok then
							error(reply, 0)
						end
						if conn_id then
							local why = mid_revoked or rpc.revoked(conn_id, event)
							if why then
								return { decision = "deny", reason = "RPC host hook: " .. why }
							end
						end
						if not is_envelope(reply) then
							fail(
								"invalid_result",
								("remote voter on `%s` answered no { value } envelope"):format(event)
							)
						end
						if is_null(rpc, reply.value) then
							return nil
						end
						return reply.value
					end
				end
				return function(call)
					local args, token
					if conn_id then
						if rpc.revoked(conn_id, event) then
							return nil
						end
						args, token = rpc.project(event, call)
					else
						args = { call }
					end
					local ok, reply, mid_revoked = call_tracked(this, conn_id, event, handle, event, "waterfall", args)
					if not ok then
						error(reply, 0)
					end
					if conn_id then
						local why = mid_revoked or rpc.revoked(conn_id, event)
						if why then
							fail("denied", why)
						end
					end
					if not is_envelope(reply) then
						fail("invalid_result", ("remote hook on `%s` answered neither next nor value"):format(event))
					end
					if reply.next == true and is_null(rpc, reply.value) then
						return nil
					end
					if not is_null(rpc, reply.value) then
						local rewritten = conn_id and rpc.restore(token, reply.value) or reply.value
						if type(rewritten) ~= "table" or type(rewritten.arguments) ~= "table" then
							fail(
								"invalid_result",
								("remote rewrite on `%s` answered no call with arguments"):format(event)
							)
						end
						return rewritten.arguments
					end
					fail("invalid_result", ("remote hook on `%s` answered neither next nor value"):format(event))
				end
			end
			local fn = make_policy_fn()
			local reg_opts = { prepend = prepend, timeout_ms = opts.timeout_ms }
			local function do_register()
				if is_policy then
					return policy:voter(event, fn, reg_opts)
				end
				return policy:rewriter(event, fn, reg_opts)
			end
			local dispose
			if conn_id then
				dispose = rpc.as_host(function()
					return as_owner(prims, owner_id, do_register)
				end)
			else
				dispose = as_owner(prims, owner_id, do_register)
			end
			return function()
				return dispose()
			end
		end

		local mode = rpc.remote_mode(event)
		if conn_id then
			if mode == nil then
				fail("invalid_arguments", ("`%s` does not allow remote participants"):format(event))
			end
			local refused = rpc.may_subscribe(conn_id, event)
			if refused then
				fail("invalid_arguments", refused)
			end
		else
			mode = mode or "emit"
		end

		local listener
		if mode == "emit" then
			listener = function(...)
				local args
				if conn_id then
					if rpc.revoked(conn_id, event) or not rpc.callbacks_active(conn_id) then
						return
					end
					args = rpc.project(event, ...)
				else
					args = table.pack(...)
					args.n = nil
				end
				invoke_handle(rpc, opts, event, "emit", args)
			end
		elseif mode == "parallel" or mode == "serial" then
			listener = function(...)
				local args
				if conn_id then
					if rpc.revoked(conn_id, event) then
						return nil
					end
					args = rpc.project(event, ...)
				else
					args = table.pack(...)
					args.n = nil
				end
				local ok, reply, mid_revoked =
					call_tracked(this, conn_id, event, invoke_handle, rpc, opts, event, mode, args)
				if not ok then
					error(reply, 0)
				end
				if conn_id then
					local why = mid_revoked or rpc.revoked(conn_id, event)
					if why then
						fail("denied", why)
					end
				end
				if not is_envelope(reply) then
					fail("invalid_result", ("remote hook on `%s` answered no { value } envelope"):format(event))
				end
				if is_null(rpc, reply.value) then
					return nil
				end
				return reply.value
			end
		elseif mode == "waterfall" then
			listener = function(...)
				local n = select("#", ...)
				local nextFn = select(n, ...)
				if conn_id and rpc.revoked(conn_id, event) then
					return nextFn()
				end
				local packed = table.pack(...)
				local args, token
				if conn_id then
					args, token = rpc.project(event, table.unpack(packed, 1, n - 1))
				else
					args = table.pack(table.unpack(packed, 1, n - 1))
					args.n = nil
				end
				local ok, reply, mid_revoked =
					call_tracked(this, conn_id, event, invoke_handle, rpc, opts, event, "waterfall", args)
				if not ok then
					error(reply, 0)
				end
				if conn_id then
					local why = mid_revoked or rpc.revoked(conn_id, event)
					if why then
						fail("denied", why)
					end
				end
				if not is_envelope(reply) then
					fail("invalid_result", ("remote hook on `%s` answered neither next nor value"):format(event))
				end
				if not is_null(rpc, reply.value) then
					local restored = conn_id and rpc.restore(token, reply.value) or reply.value
					if reply.next == true then
						return nextFn(restored, table.unpack(packed, 2, n - 1))
					end
					return restored
				end
				if reply.next == true then
					return nextFn()
				end
				fail("invalid_result", ("remote hook on `%s` answered neither next nor value"):format(event))
			end
		else
			fail("invalid_arguments", ("unknown hook mode `%s`"):format(tostring(mode)))
		end

		local dispose = as_owner(prims, owner_id, function()
			return caller:on(event, listener, prepend)
		end)
		return function()
			return dispose()
		end
	end

	return Hooks
end
