-- A plugin definition as a cordis component (CK-3 step 7: the transition layer is gone; every
-- definition is native). `component(def, origin)` gives the component the loader applies: the
-- plugin's own owner record (what it provides, registers and emits is attributed to it, closed with
-- its fiber), its lua/ directory, the kernel's active set, and the apply's outcome for the failure
-- and reload reports:
--   errors[name]   the last apply error (cleared by a successful apply)
--   applies[name]  successful applies (a fiber keeps its uid across reloads: this is how a restarted
--                  dependent shows up in the reload report's `applied`)
-- `inject` is the definition's: every name is required (an optional service is ctx:inject({ name }, fn)).
local calls = require("mare_kernel.calls")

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
				return result
			end,
		}
	end

	return { component = component, errors = errors, applies = applies }
end
