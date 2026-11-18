-- llm.routes: per-model routes and the wire registry (SPEC §5.1 opencode Go; after pi's per-model
-- `api`, ai/src/types.ts:853, and opencode's per-model `npm`, provider.ts:1267-1274 — a route is a
-- property of the model, a provider only supplies the gateway, auth and session header). Part of
-- the `llm` plugin (plugins/llm.lua), loaded at the start of its apply.
--
-- A provider with several routes declares `routes = { <route> = true, … }` (the configured ones),
-- `route` (its default) and optionally `model_routes = { ["<glob>"] = route }` and
-- `models_dev_routes = true`. A model's route, first that applies:
--   1. `mare.model{ route = }` (the user, per model);
--   2. the provider's `model_routes` glob, the longest pattern winning;
--   3. the built-in catalogue entry's `route` (measured values only);
--   4. models.dev's protocol for the model (responses / messages → anthropic /
--      chat-completions → chat), only when the provider turns it on and only onto a configured
--      route — the chat route is never picked here unless configured;
--   5. the provider's default route.
-- A provider without `routes` always uses its `route`.
return function(D)
	local providers, llm = D.providers, D.llm

	local R = {}

	-- models.dev protocol keys → route names
	local PROTOCOL = { responses = "responses", messages = "anthropic", ["chat-completions"] = "chat" }
	R.PROTOCOL = PROTOCOL

	local function glob(p)
		return "^" .. p:gsub("[%^%$%(%)%%%.%[%]%+%-]", "%%%0"):gsub("%*", ".*"):gsub("%?", ".") .. "$"
	end

	local wires = {}

	--- Select the gateway route and identify the layer that chose it.
	local function select_route(model)
		local p = model and providers[model.provider]
		if not p then
			return nil
		end
		if type(p.routes) ~= "table" then
			return p.route, "provider"
		end
		local user = (mare.config.models or {})[model.ref]
		if type(user) == "table" and type(user.route) == "string" then
			return user.route, "mare.model"
		end
		local best, best_len
		for pat, r in pairs(type(p.model_routes) == "table" and p.model_routes or {}) do
			local target = pat:find("/", 1, true) and model.ref or model.id
			if type(r) == "string" and tostring(target or ""):match(glob(pat)) then
				-- longest pattern wins; equal lengths: the lower pattern, so the choice is stable
				if not best_len or #pat > best_len or (#pat == best_len and pat < best.pat) then
					best, best_len = { pat = pat, route = r }, #pat
				end
			end
		end
		if best then
			return best.route, ('model_routes "%s"'):format(best.pat)
		end
		if type(model.route) == "string" then
			return model.route, "built-in catalogue"
		end
		local via = p.models_dev_routes and PROTOCOL[model.protocol or ""]
		if via and p.routes[via] then
			return via, ("models.dev (%s)"):format(model.protocol)
		end
		return p.route, "provider default"
	end

	-- A request retains the selected route data and wire even if a plugin changes the registry
	-- while the request is in flight. Configuration may contain nested tables.
	local function snapshot(value, seen)
		if type(value) ~= "table" then
			return value
		end
		seen = seen or {}
		if seen[value] then
			return seen[value]
		end
		local out = {}
		seen[value] = out
		for k, v in pairs(value) do
			out[snapshot(k, seen)] = snapshot(v, seen)
		end
		return out
	end

	--- Resolve the gateway route and the wire's parameter route together. The latter comes from
	--- the registered wire, so a gateway may give its route any name.
	function R.route_of(model)
		local route, source = select_route(model)
		local p = model and providers[model.provider]
		if not p or type(p.routes) ~= "table" then
			return route, source, route
		end
		local rc = route and p.routes[route]
		if type(rc) ~= "table" or type(rc.wire) ~= "string" then
			return route,
				source,
				nil,
				("provider %s has no configured wire for route %s"):format(p.name, tostring(route))
		end
		local wire = wires[rc.wire]
		if not wire or type(wire.describe.route) ~= "string" then
			return route,
				source,
				nil,
				("provider %s route %s has no available wire route for %s"):format(p.name, route, rc.wire)
		end
		local styles = wire.describe.auth
		local auth = rc.auth or (type(styles) == "table" and styles[1]) or "bearer"
		if type(styles) == "table" and #styles > 0 then
			local supported = false
			for _, style in ipairs(styles) do
				if style == auth then
					supported = true
					break
				end
			end
			if not supported then
				return route,
					source,
					nil,
					("provider %s route %s auth %s is unsupported by wire %s"):format(
						p.name,
						route,
						tostring(auth),
						rc.wire
					)
			end
		end
		return route,
			source,
			wire.describe.route,
			nil,
			auth,
			{ config = snapshot(rc), describe = snapshot(wire.describe), stream = wire.stream }
	end

	--- route_of(model?) -> gateway route, source, wire parameter route, error, auth, snapshot
	function llm.route_of(self, caller, model)
		model = model or self:current(caller)
		return R.route_of(model)
	end

	-- wires: name → { spec, stream = fn(endpoint, req, sink), plugin, describe }. A provider plugin that
	-- speaks a wire format registers it; a provider routing a model over that format looks it up
	-- per request, so a disabled or failed wire plugin only affects the models on its route.
	--- register_wire(spec), or temporarily register_wire(name, stream, describe?). The spec's
	--- route, path and auth describe gateway routing; a legacy stream keeps its current behavior.
	function llm.register_wire(_, caller, name, stream, describe)
		local spec
		if type(name) == "table" then
			spec, name = name, name.name
		elseif type(stream) == "table" then
			spec = stream
		else
			-- Temporary adapter for the old three-argument registration; S9 removes it.
			spec = { legacy_stream = stream }
			for k, v in pairs(describe or {}) do
				spec[k] = v
			end
		end
		local validate = require("llm.validate")
		local caller_plugin = validate.plugin_caller(caller, D.ctx, require("mare_lib").caller_name(caller))
		local ok, key, reason = validate.wire(name, spec)
		if not ok then
			if caller_plugin then
				if mare.plugins and mare.plugins.report_problem then
					mare.plugins.report_problem(caller_plugin, key, reason)
				end
				mare.log("warn", reason)
				return nil, reason
			end
			error(reason, 2)
		end
		if caller_plugin and mare.plugins and mare.plugins.clear_problem then
			mare.plugins.clear_problem(caller_plugin, key)
		end
		local wire_stream = spec.legacy_stream
			or function(endpoint, req, sink)
				return D.send(spec, endpoint, req, sink)
			end
		local description = { route = spec.route, path = spec.path, auth = spec.auth }
		local w = {
			spec = spec,
			stream = wire_stream,
			plugin = require("mare_lib").caller_name(caller),
			describe = description,
		}
		wires[name] = w
		-- the wire goes with whoever registered it (the caller's fiber)
		if caller and caller.effect then
			caller:effect(function()
				return function()
					if wires[name] == w then
						wires[name] = nil
					end
				end
			end, "llm wire " .. name)
		end
	end

	--- wire(name) -> stream, plugin | nil
	function llm.wire(_, _, name)
		local w = wires[name]
		return w and w.stream, w and w.plugin
	end

	--- describe_wire(name) -> the registered wire's describe table (a copy) | nil
	function llm.describe_wire(_, _, name)
		local w = wires[name]
		if not w then
			return nil
		end
		local out = {}
		for k, v in pairs(w.describe) do
			out[k] = v
		end
		return out
	end

	--- wire_owner(name) -> the plugin that registered wire `name`, else the first plugin whose
	--- definition declares it (`wires = { name }`, also while that plugin is off or failed) | nil
	function llm.wire_owner(_, _, name)
		local w = wires[name]
		if w then
			return w.plugin
		end
		return (mare.plugins and mare.plugins.declaring("wires", name) or {})[1]
	end

	--- known_routes() -> { route = true }: the routes something provides — a registered wire's
	--- `describe.route` and a single-route provider's `route` (llm/params checks init.lua
	--- rules against these)
	function R.known_routes()
		local out = {}
		for _, w in pairs(wires) do
			if type(w.describe.route) == "string" then
				out[w.describe.route] = true
			end
		end
		for _, p in pairs(providers) do
			if type(p.routes) ~= "table" and type(p.route) == "string" then
				out[p.route] = true
			end
		end
		return out
	end

	return R
end
