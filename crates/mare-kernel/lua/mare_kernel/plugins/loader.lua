-- The `loader` host plugin (batch-10 §2.8; CK-2 interface §4): the plugin tree is cordis-lua's
-- loader. boot.lua uses it with `{ component, prims }` as config (interface §6):
--   component(name)   the cordis component for a definition (registers its lua/ dir first)
--   prims.refused()   the definitions refused by the static provide check, for dump()
--   prims.profile_record(label, ms)   one startup-profile entry; each apply is recorded
-- boot.lua passes `prims.rows()` (plugins/rows.rs) to apply_rows. Types and doc (SPEC 3.0 typed,
-- documented primitives): types/mare/host/loader.lua, docs/en/extend/host-loader.md.
-- It provides the service `loader` (a cordis Loader) with three methods for the kernel:
--   loader:apply_rows(rows) -> Future   the whole tree follows the rows (create, remove, disable,
--                                        reconfigure); start and `/reload config`
--   loader:replace(name, component) -> Future   `/reload plugin`: registry:replace; if the new
--                                        definition fails to apply, the old one is put back
--   loader:dump() -> rows               state per row for `/plugins`, `mare doctor`, --dump
--   loader:start_deferred() -> Future   start the rows held back at startup (`startup = "deferred"`,
--                                        CK-2 §13); the host calls it once it is ready
--   loader:deferred() -> Future         the barrier: settles once those rows have started
local cordis = require("cordis")
local L = require("cordis.loader")

local proto = cordis.proto
local FiberState = cordis.FiberState

local stateNames = {}
for name, value in pairs(FiberState) do
	stateNames[value] = name
end

local MareLoader = cordis.class("MareLoader", L.Loader)

-- the row `name` was given as, for its origin
local function rowOf(self, name)
	for _, row in ipairs(self.root.data or {}) do
		if row.name == name then
			return row
		end
	end
end

-- Startup profile per plugin, like the old path's `plugin <name> (<origin>)`: the CPU time of the
-- component's `apply` (os.clock; time other tasks ran while it awaited counts too). The component
-- is the fresh table `component(name)` returns, so its `apply` is wrapped in place (its identity,
-- which registry:replace keys on, stays).
local function timed(self, c, name, record)
	if type(c) ~= "table" or cordis.class.is(c) or type(rawget(c, "apply")) ~= "function" then
		return
	end
	local apply = c.apply
	c.apply = function(...)
		local t = os.clock()
		local function done(...)
			local row = rowOf(self, name)
			record(string.format("plugin %s (%s)", name, row and row.origin or "builtin"), (os.clock() - t) * 1000)
			return ...
		end
		return done(apply(...))
	end
end

function MareLoader:constructor(ctx, config)
	L.Loader.constructor(self, ctx)
	local component = assert(config and config.component, "loader: config.component is required")
	-- the definitions refused before the tree (static provide check), for dump (review A5)
	self._refused = config.prims and config.prims.refused
	-- the current rows, for replace() (R2: a reload by name runs with the committed config)
	self._rowsNow = config.prims and config.prims.rows
	-- the only way the tree gets a component (cordis-lua LD-3); an unknown name raises
	-- "module '<name>' not found:", which the loader reports for that row only
	local record = config.prims and config.prims.profile_record
	local loader = self
	self.internal = {
		import = function(_, name)
			local c = component(name)
			if record then
				timed(loader, c, name, record)
			end
			return c
		end,
	}
	-- CK-2 §13: until start_deferred(), rows with `startup = "deferred"` are held back; the
	-- barrier future settles once they have started (at once when nothing is deferred)
	self._phase = "startup"
	self._deferred, self._settleDeferred = cordis.Future.withResolvers(ctx.host)
end

-- an `async` method in the library's sense: runs on the host, returns a Future
local function async(self, fn)
	return cordis.future.AsyncFunction.spawn(cordis.async(fn), self.ctx.host)
end

-- every fiber the tree runs now: { entry, fiber } for the outer and inner fiber of each entry
local function fibers(self)
	local out = {}
	for _, entry in ipairs(self:entries()) do
		-- not ipairs: outerFiber is nil for an entry without inject
		for _, key in ipairs({ "outerFiber", "innerFiber" }) do
			local f = entry[key]
			if f then
				out[#out + 1] = { entry = entry, fiber = f }
			end
		end
	end
	return out
end

-- whether the tree let go of `fiber` (its entry was removed or disabled, or now runs another)
local function released(self, entry, fiber)
	return self.store[entry.options.id] ~= entry
		or entry.options.disabled
		or (entry.innerFiber ~= fiber and entry.outerFiber ~= fiber)
end

-- until `fiber` is disposed: its disposal may start in a task of its own, so `inertia` can still be
-- nil right after the tree let go of it; `inertia` never rejects
local function disposed(host, fiber)
	while fiber.state ~= FiberState.DISPOSED do
		if fiber.inertia then
			cordis.await(fiber.inertia)
		else
			cordis.tick(host)
		end
	end
end

-- Review A6 (dsh V25): the tree's own `await` only sees entries still in the store, so the
-- cleanup of a removed entry may still run when it returns; a FAILED fiber is not retried by an
-- update whose config did not change (upstream: a failed fiber recovers only through update(),
-- not restart()). apply_rows waits for the cleanups and updates failed fibers with their config.
local function applyRows(self, rows)
	do
		local before = fibers(self)
		-- failures from an earlier start or reload; one that fails now is not retried at once
		local failedBefore = {}
		for _, item in ipairs(before) do
			if item.fiber.state == FiberState.FAILED then
				failedBefore[item.fiber] = true
			end
		end
		self.root:update(rows):await()
		self:await():await()
		for _, item in ipairs(before) do
			if released(self, item.entry, item.fiber) then
				disposed(self.ctx.host, item.fiber)
			end
		end
		local retried = false
		for _, entry in ipairs(self:entries()) do
			local f = entry.innerFiber
			if f and failedBefore[f] and f.uid and f.state == FiberState.FAILED and not entry.options.disabled then
				retried = true
				pcall(function()
					cordis.await(f:update(entry.options.config, true))
				end)
			end
		end
		if retried then
			self:await():await()
		end
	end
end

-- The whole tree follows `rows` (see applyRows). During startup the rows marked deferred are
-- held: only the others are applied, and start_deferred() applies the full list later.
function MareLoader:apply_rows(rows)
	if self._phase == "startup" then
		local eager, held = {}, {}
		for _, row in ipairs(rows) do
			if row.startup == "deferred" and not row.disabled then
				held[#held + 1] = row
			else
				eager[#eager + 1] = row
			end
		end
		-- the phase ends only with start_deferred(): startup may apply rows in several calls
		-- (built-ins first, then the user's), and a later call can hold rows an earlier one did not
		self._all = rows
		rows = eager
	end
	return async(self, function()
		applyRows(self, rows)
	end)
end

-- Start the rows held back at startup (the host calls it once it is ready: after the TUI's
-- ui/ready, after app/ready in -p, at once under RPC/ACP). The rows already running are left
-- alone (same config, same fingerprint). Later calls do nothing.
function MareLoader:start_deferred()
	return async(self, function()
		if self._phase ~= "startup" then
			return
		end
		local rows = self._all
		self._phase = "running"
		self._all = nil
		local ok, err = pcall(function()
			if rows then
				applyRows(self, rows)
			end
		end)
		self._settleDeferred()
		if not ok then
			error(err, 0)
		end
	end)
end

-- The barrier: settles once start_deferred() has run (the Rust side does not wait on it when no
-- row is deferred, Kernel::deferred_pending).
function MareLoader:deferred()
	return self._deferred
end

-- the fiber the row `name` runs as (the entry's inner fiber), if any
local function fiberOf(self, name)
	local entry = self.store[name]
	return entry and entry.innerFiber
end

function MareLoader:replace(name, component)
	return async(self, function()
		local fiber = fiberOf(self, name)
		if not fiber or not fiber.runtime then
			error(cordis.Error.new("loader: plugin " .. tostring(name) .. " is not running"), 0)
		end
		local old = fiber.runtime.callback
		-- R2: the restart runs with the plugin's current config (a runtime option write that
		-- reloads the plugin, a config change), not the one the fiber started with; one restart
		if self._rowsNow then
			for _, row in ipairs(self._rowsNow()) do
				if row.id == name and row.config ~= nil then
					local entry = self.store[name]
					if entry then
						entry.options.config = row.config
					end
					fiber.config = row.config
					break
				end
			end
		end
		local registry = self.ctx.registry
		local fibers = registry:replace(old, component)
		local failure
		for _, f in ipairs(fibers) do
			local ok, err = pcall(function()
				cordis.await(f:await())
			end)
			if not ok then
				failure = failure or err
			end
		end
		if failure ~= nil then
			-- the new definition did not apply: the old one runs again
			for _, f in ipairs(registry:replace(component, old)) do
				pcall(function()
					cordis.await(f:await())
				end)
			end
			error(failure, 0)
		end
	end)
end

-- the names of `fiber.inject` without an admitted impl: a read of `_store`, which cordis-lua's
-- api-core.md lists under "Diagnostics" (CK-1 review S2: allowed for diagnostics only)
local function missing(fiber)
	local out = {}
	for _, name in ipairs(proto.ownKeys(fiber.inject or proto.create(nil))) do
		if fiber._store == nil or fiber._store[name] == nil then
			out[#out + 1] = name
		end
	end
	return out
end

local function startupLabel(row)
	if row.startup == "deferred" then
		return "deferred"
	elseif row.needed_by then
		return "eager (needed by " .. row.needed_by .. ")"
	elseif row.startup_forced then
		return "eager (" .. row.startup_forced .. ")"
	end
	return "eager"
end

function MareLoader:dump()
	local out = {}
	local held = {}
	if self._phase == "startup" and self._all then
		for _, row in ipairs(self._all) do
			if row.startup == "deferred" and not row.disabled then
				held[row.id] = true
			end
		end
	end
	for _, row in ipairs(self._all or self.root.data) do
		local item = {
			id = row.id,
			origin = row.origin,
			path = row.path,
			overrides = row.overrides,
			refused = row.refused,
			disabled = row.disabled == true,
			startup = startupLabel(row),
		}
		local fiber = fiberOf(self, row.id)
		if row.config_error then
			item.state = "FAILED"
			item.error = row.config_error
		elseif held[row.id] then
			item.state = "DEFERRED"
		elseif fiber then
			item.state = stateNames[fiber.state]
			if fiber.state == FiberState.PENDING then
				item.missing = missing(fiber)
			end
			local provides = {}
			for _, impl in ipairs(fiber.provisions:values()) do
				provides[#provides + 1] = impl.name
			end
			item.provides = provides
			item.effects = #fiber:getEffects()
		elseif not item.disabled then
			-- not started: waiting for its definition (import) or failed to import
			item.state = "NONE"
		end
		out[#out + 1] = item
	end
	-- refused definitions are not rows (review A5): listed after them, never run
	for _, r in ipairs(self._refused and self._refused() or {}) do
		out[#out + 1] = { id = r.id, origin = r.origin, path = r.path, refused = r.refused, disabled = true }
	end
	return out
end

return {
	name = "loader",
	apply = function(ctx, config)
		ctx:use(MareLoader, config)
	end,
	-- exposed for the host plugin's own spec
	MareLoader = MareLoader,
}
