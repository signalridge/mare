-- A plugin definition as a cordis component (CK-3 step 7: the transition layer is gone; every
-- definition is native). `component(def, origin)` gives the component the loader applies: the
-- plugin's own owner record (what it provides, registers and emits is attributed to it, closed with
-- its fiber), its lua/ directory, the kernel's active set, and the apply's outcome for the failure
-- and reload reports:
--   errors[name]   the last apply error (cleared by a successful apply)
--   applies[name]  successful applies (a fiber keeps its uid across reloads: this is how a restarted
--                  dependent shows up in the reload report's `applied`)
-- `inject` is the definition's: every name is required (an optional service is ctx:inject({ name }, fn)).
local cordis = require("cordis")
local calls = require("mare_kernel.calls")

local function isIter(v)
	local mt = type(v) == "table" and getmetatable(v)
	local name = type(mt) == "table" and rawget(mt, "__name")
	return name == "cordis.Iter" or name == "cordis.AsyncIter"
end

local function loadingChildren(parentFiber, rootFiber)
	local out = {}
	for _, rt in rootFiber.ctx.registry._internal:pairs() do
		for _, fiber in ipairs(rt.fibers:values()) do
			if fiber ~= parentFiber and fiber.inertia then
				for ancestor in calls.fibers_up(fiber, rootFiber) do
					if ancestor == parentFiber then
						out[#out + 1] = fiber
						break
					end
				end
			end
		end
	end
	return out
end

return function(prims)
	local errors, applies = {}, {}

	local function component(def, origin)
		local apply = def.apply
		return {
			name = def.name,
			inject = def.inject,
			provide = def.provide,
			apply = function(ctx, config)
				-- the plugin's lua/ dir, again on every apply: the previous fiber's unload dropped it
				-- together with its modules, possibly after this component was built
				if prims.module_dir then
					prims.module_dir(def.name)
				end
				local owner = prims.owner.open(def.name, origin or "builtin")
				-- the row's fiber acts for this owner from now on (calls.owners: a remote service
				-- called during the apply already sees its caller)
				calls.owners[ctx.fiber] = owner
				ctx:effect(function()
					return function()
						calls.owners[ctx.fiber] = nil
						prims.owner.close(owner)
						-- its modules go with it (the next apply requires their current files)
						if prims.unload_modules then
							prims.unload_modules(def.name)
						end
					end
				end, "owner")
				local function activate()
					applies[def.name] = (applies[def.name] or 0) + 1
					-- the kernel's active set follows the fiber
					if prims.mark_active then
						prims.mark_active(def.name, owner, config)
						ctx:effect(function()
							return function()
								prims.mark_active(def.name, nil)
							end
						end, "active")
					end
				end
				local result
				if apply then
					errors[def.name] = nil
					local ok, value = pcall(prims.owner.enter, owner, apply, ctx, config)
					if not ok then
						errors[def.name] = tostring(type(value) == "table" and value.message or value)
						error(value, 0)
					end
					result = value
				end
				local rootFiber = ctx[cordis.Context.root].fiber
				local children = loadingChildren(ctx.fiber, rootFiber)
				if (#children == 0 and not cordis.future.isThenable(result)) or isIter(result) then
					activate()
					return result
				end
				-- Await an async apply or in-flight child fibers (`ctx:plugin(S)` inside `apply`)
				-- before marking this plugin active: a failing child rolls back and fails this row.
				return cordis.future.AsyncFunction
					.spawn(
						cordis.async(function()
							local value = result
							if cordis.future.isThenable(value) then
								value = cordis.await(value)
							end
							while true do
								local pending = loadingChildren(ctx.fiber, rootFiber)
								if #pending == 0 then
									break
								end
								for _, child in ipairs(pending) do
									child:await():await()
								end
							end
							activate()
							return value
						end),
						ctx.host
					)
					:_catch(function(err)
						errors[def.name] = tostring(type(err) == "table" and err.message or err)
						error(err, 0)
					end)
			end,
		}
	end

	return { component = component, errors = errors, applies = applies }
end
