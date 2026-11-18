-- Host plugin `policy` (batch-10 §2.4.3; handoff/cke-interface.md "policy as a service"): security
-- decisions are not events. A decision point's voters and rewriters register with the service (an
-- effect of the registrant's fiber: they go with it), and the service that owns the point decides:
--
--   policy:voter(point, fn, opts?)      -> dispose   opts: { timeout_ms?, slot?, prepend? }
--   policy:rewriter(point, fn, opts?)   -> dispose   opts: { timeout_ms?, prepend? }
--   policy:decide(point, args, opts?)  -> decision  args: the decision's arguments (a list);
--                                                   opts: { require_explicit_approval? }
--   policy:rewrite(point, call)         -> { ok = true, arguments } | { ok = false, reason }
--
-- The fold is Rust's (dispatch/policy.rs, `prims.policy`): first deny stops; an error, timeout,
-- cancellation or invalid vote is a deny; votes are parsed strictly; arguments are frozen before
-- voting. Order: the host's voters (Kernel::listen) first, then the plugins' in registration order,
-- `prepend` first among the plugins'; one voter per decision slot (the first
-- registered of a slot decides). A voter runs as its registrant (owner and execution context).
local cordis = require("cordis")

local function method(doc, properties, order, extra)
	local m = {
		doc = doc,
		expose = "lua",
		params = { type = "object", properties = properties or {}, additionalProperties = false },
		order = order or {},
	}
	for k, v in pairs(extra or {}) do
		m[k] = v
	end
	return m
end

local REGISTER_OPTS = {
	timeout_ms = { type = "number" },
	slot = { type = "string" },
	prepend = { type = "boolean" },
}

local function contract(prims)
	-- the points are Rust's (dispatch/policy.rs): one list for the contract and the policy epoch
	local POINT = { type = "string", enum = prims.policy.points }
	local REWRITE_POINT = { type = "string", enum = prims.policy.rewrite_points }
	return {
		doc = "Security decision points: registered voters and rewriters, and the fail-closed decision.",
		methods = {
			voter = method(
				"register a voter for a decision point; returns its dispose",
				(function()
					local p = { point = POINT }
					for k, v in pairs(REGISTER_OPTS) do
						p[k] = v
					end
					return p
				end)(),
				{ "point", "fn", "..." },
				{ lua = { fn = "fun(...): any" }, registration = true }
			),
			rewriter = method(
				"register a rewriter for a rewrite point; returns its dispose",
				{ point = REWRITE_POINT, timeout_ms = { type = "number" }, prepend = { type = "boolean" } },
				{ "point", "fn", "..." },
				{ lua = { fn = "fun(call: table): table?" }, registration = true }
			),
			-- decide / epoch / has_voters are the point owner's own check, made inside the operation it
			-- guards: they run whoever the work is done for (access = "peer", SPEC 5.8.1 part six),
			-- as Codex's session evaluates its exec policy itself with the requester as data. A
			-- verdict grants nothing by itself (the owner enforces it), the options only tighten
			-- (require_explicit_approval), and the methods stay Lua-only (no RPC caller reaches them).
			-- Registering a voter or rewriter stays closed to a peer's work.
			decide = method(
				"run the point's voters over the arguments and fold their votes",
				{ point = POINT },
				{ "point", "args", "options" },
				{ lua = { args = "any[]", options = "{require_explicit_approval?: boolean}?" }, access = "peer" }
			),
			epoch = method(
				"the policy epoch: it moves when what a decision would answer may change",
				nil,
				nil,
				{ access = "peer" }
			),
			has_voters = method("whether any voter (or rewriter) takes part in a point", {
				point = {
					type = "string",
					enum = (function()
						local all = {}
						for _, p in ipairs(prims.policy.points) do
							all[#all + 1] = p
						end
						for _, p in ipairs(prims.policy.rewrite_points) do
							all[#all + 1] = p
						end
						return all
					end)(),
				},
			}, { "point" }, { access = "peer" }),
			rewrite = method(
				"run the point's rewriters over the call",
				{ point = REWRITE_POINT },
				{ "point", "call" },
				{ lua = { call = "table" } }
			),
		},
	}
end

return function(prims, Service, bus)
	local Policy = cordis.class("PolicyService", Service)

	function Policy:constructor(ctx)
		local owner = prims.owner.open("policy", "root")
		ctx:effect(function()
			return function()
				prims.owner.close(owner)
			end
		end, "owner")
		self.voters = {} -- [point] = { entry, ... }
		self.rewriters = {}
		self.seq = 0
		prims.owner.enter(owner, Policy.super.constructor, self, ctx, "policy", { contract = contract(prims) })
		self:_attach(ctx, bus)
	end

	-- an entry in a point's list, as an effect of the caller's fiber (`self.ctx` is the caller,
	-- ck2-interface §11): it goes with the registrant. `by` = { ctx, owner } for a registration
	-- the bus makes for a Rust-side registrant (an effect of this service, disposed by its owner)
	-- Whether a registration is the host's own: its voters form the front segment, ahead of every
	-- plugin's. The one place this is decided (not an option a plugin can pass): the registrant's
	-- fiber is the host's (`<root>`, mare_kernel/host_fiber.lua: Kernel::host_voter). Until the
	-- tests leave it (B8), a Rust-side registration through Kernel::listen counts too (`host`, set in
	-- Rust: bus.rs listen_ordered); step 7 deletes that clause.
	local function from_host(caller, by, opts)
		if by ~= nil then
			return opts.host == true
		end
		return bus ~= nil and bus.is_host_fiber ~= nil and bus.is_host_fiber(caller.fiber)
	end

	local function register(self, lists, point, fn, opts, by)
		-- every voter / rewriter registration passes here (policy:voter / rewriter, the rpc
		-- service's remote voters and rewrite hooks, a legacy registration through the bus): only
		-- unconfined work registers one (prims.policy.unconfined)
		prims.policy.unconfined(("a %s on `%s`"):format(lists == self.voters and "voter" or "rewriter", point))
		opts = opts or {}
		local caller = by and by.ctx or self.ctx
		local owner = prims.owner.current()
		-- A native voter runs in the context it was registered in (cordis-lua X1: registered under a
		-- restricted grant, it stays restricted). A legacy / Rust-side one (`by`, through the bus)
		-- runs in the decider's context inside the decider's future, as on the old engine: it has
		-- the tool call's sandbox, and cancelling the decision closes what it is waiting on.
		local scope = not by and caller.host.capture and caller.host.capture() or nil
		self.seq = self.seq + 1
		local entry = {
			seq = self.seq,
			fn = scope and function(...)
				return scope.run(fn, ...)
			end or fn,
			-- the bus's transitional order for legacy / Rust-side registrants (bus.position)
			priority = by and (opts.prepend and math.huge or opts.priority or 0) or nil,
			host = from_host(caller, by, opts) or nil,
			owner = by and by.owner or caller.fiber and caller.fiber.name or "?",
			owner_id = owner,
			timeout_ms = opts.timeout_ms == false and 0 or opts.timeout_ms,
			slot = opts.slot,
		}
		local dispose = caller:effect(function()
			local list = lists[point]
			if not list then
				list = {}
				lists[point] = list
			end
			-- the host's voters first (in registration order; a host prepend at the very front),
			-- then the plugins': `prepend` puts a plugin's voter first among the plugins'. Until
			-- legacy goes, its numeric bands keep their order among the plugins' and a native
			-- registration counts as 0 (bus.position): a native prepend is first among the voters
			-- without a band
			local function after_host()
				for i, e in ipairs(list) do
					if not e.host then
						return i
					end
				end
				return #list + 1
			end
			if entry.host then
				table.insert(list, opts.prepend and 1 or after_host(), entry)
			elseif opts.prepend and entry.priority then
				table.insert(list, after_host(), entry)
			elseif entry.priority then
				table.insert(list, math.max(after_host(), bus.position(list, entry.priority)), entry)
			elseif opts.prepend then
				local at = #list + 1
				for i = after_host(), #list do
					if (list[i].priority or 0) <= 0 then
						at = i
						break
					end
				end
				table.insert(list, at, entry)
			else
				list[#list + 1] = entry
			end
			-- a voter or rewriter changes what a decision answers: an approval taken before is stale
			prims.policy.changed()
			return function()
				for i, e in ipairs(list) do
					if e == entry then
						table.remove(list, i)
						prims.policy.changed()
						break
					end
				end
			end
		end, ("policy %s"):format(point))
		-- a registration's disposer is a function (the effect's disposer is a callable table)
		return function()
			return dispose()
		end
	end

	function Policy:voter(point, fn, opts)
		return register(self, self.voters, point, fn, opts)
	end

	function Policy:rewriter(point, fn, opts)
		return register(self, self.rewriters, point, fn, opts)
	end

	-- the live list in order; one voter per decision slot: the earliest registered of a slot
	-- (registration order, whatever `prepend` did to the running order)
	local function snapshot(list)
		local first = {}
		for _, e in ipairs(list or {}) do
			if e.slot and (not first[e.slot] or e.seq < first[e.slot]) then
				first[e.slot] = e.seq
			end
		end
		local out = {}
		for _, e in ipairs(list or {}) do
			if not e.slot or first[e.slot] == e.seq then
				out[#out + 1] = e
			end
		end
		return out
	end

	-- Rust's view of the service (one bus): the live lists for Kernel::policy_with / rewrite, and
	-- the bus's way in for a Rust-side registrant (`Kernel::listen` on a decision point)
	function Policy:_attach(ctx, bus)
		local this = self
		prims.policy.attach(function(kind, point)
			return snapshot(this[kind] and this[kind][point])
		end)
		if bus then
			bus.attach_policy(function(kind, point, fn, opts, owner)
				return register(this, this[kind], point, fn, opts, { ctx = ctx, owner = owner })
			end)
		end
		ctx:effect(function()
			return function()
				prims.policy.attach(nil)
				if bus then
					bus.attach_policy(nil)
				end
			end
		end, "policy lists")
	end

	-- what an approval is fingerprinted with (ck2-interface §14.12 ④; was ctx:policy_epoch)
	function Policy:epoch()
		return prims.events.policy_epoch()
	end

	-- a read: whether a point has voters (rewriters) now (§14.12 ④; was ctx:has_listeners on a
	-- decision point)
	function Policy:has_voters(point)
		local list = self.voters[point] or self.rewriters[point]
		return #snapshot(list) > 0
	end

	function Policy:decide(point, args, options)
		args = args or {}
		return prims.policy.decide(point, options, table.unpack(args, 1, args.n or #args))
	end

	-- one result (a contract method settles to one value): a failed rewrite is not an error of the
	-- call, it tells the owner of the point to refuse what it was about to run
	function Policy:rewrite(point, call)
		local ok, value = prims.policy.rewrite(point, call)
		if ok then
			return { ok = true, arguments = value }
		end
		return { ok = false, reason = value }
	end

	return Policy
end
