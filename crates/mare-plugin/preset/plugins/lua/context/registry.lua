-- context.registry: the system prompt section registry (SPEC §5.5, after dsh core/system-prompt
-- index.ts:53-76,253-256,288-383,413-421); part of the `context` plugin (plugins/context.lua),
-- loaded at the start of its apply (SPEC §3.2.1). The core only keeps the registry; every section
-- is a script registered by the plugin that owns it, and withdrawn when that plugin is disposed.
--
-- Layers, farthest first: global (plugins), user (`mare.prompt.section`, scope = "user") and
-- agent (scope = "agent", or `agent = "<name>"` for one named agent). A name registered twice in
-- one layer is an error; a nearer layer's section shadows a farther one of the same name.
-- `complete`: that section is the whole prompt; two active complete sections fail the assembly.
-- `interpolate` (default true): `{{var}}` in the text is replaced strictly — an unknown variable,
-- a malformed `{{…}}` or a variable without a value fails the assembly; a `{{` with no `}}` is
-- plain text, and substituted values are not scanned again. File and third-party text (SYSTEM.md,
-- APPEND_SYSTEM.md, AGENTS.md, MCP) is registered with `interpolate = false`: passed verbatim.
return function(D)
	local invalidate = D.invalidate

	-- names the built-in sections had before the registry; `mare.prompt.section` / `remove` with
	-- the old name still reach them (the tag keeps the old name, so the order is unchanged too)
	local LEGACY = { preamble = "persona", addendum = "persona_suffix" }
	local VAR_NAME = "^[a-z][a-z0-9_]*$"

	local slots = {} -- name -> layer key ("global" | "user" | "agent:" .. agent name) -> entry
	local removed = {} -- name -> count of active removals
	local variables = {} -- name -> {fn, owner}

	local function owner_of(caller)
		return require("mare_lib").caller_name(caller) or "init.lua"
	end

	local function layer_of(def)
		if def.scope == "user" then
			return "user", "user"
		elseif def.scope == "agent" or def.agent ~= nil then
			return "agent", "agent:" .. (def.agent or "")
		elseif def.scope == nil or def.scope == "global" then
			return "global", "global"
		end
		error(
			('prompt section "%s": unknown scope "%s" (global, user or agent)'):format(def.name, tostring(def.scope)),
			3
		)
	end

	local R = {}

	--- section(caller, def): register `def` in its layer until `caller` is disposed
	function R.section(caller, def)
		assert(type(def) == "table" and def.name, "section needs a name")
		local name = LEGACY[def.name] or def.name
		local layer, key = layer_of(def)
		local list = slots[name] or {}
		local prev = list[key]
		if prev then
			error(
				('prompt section "%s" is registered twice in the %s layer (by %s and %s)'):format(
					name,
					layer,
					prev.owner,
					owner_of(caller)
				),
				2
			)
		end
		local entry = {
			name = name,
			tag = def.tag or def.name,
			order = def.order or 500,
			text = def.text,
			when = def.when,
			raw = def.raw,
			complete = def.complete,
			interpolate = def.interpolate ~= false,
			layer = layer,
			owner = owner_of(caller),
		}
		list[key] = entry
		slots[name] = list
		invalidate()
		caller:effect(function()
			return function()
				if list[key] == entry then
					list[key] = nil
				end
				invalidate()
			end
		end, "context registration")
	end

	--- remove(caller, name): hide a section in every layer until `caller` is disposed — sections
	--- registered later under that name stay hidden too
	function R.remove(caller, name)
		name = LEGACY[name] or name
		removed[name] = (removed[name] or 0) + 1
		invalidate()
		caller:effect(function()
			return function()
				removed[name] = (removed[name] or 1) - 1
				if removed[name] <= 0 then
					removed[name] = nil
				end
				invalidate()
			end
		end, "context registration")
	end

	--- variable(caller, name, fn(info) -> value?): a `{{name}}` for interpolated sections
	function R.variable(caller, name, fn)
		if type(name) ~= "string" or not name:match(VAR_NAME) then
			error(("prompt variable name %q must match %s"):format(tostring(name), VAR_NAME), 2)
		end
		local prev = variables[name]
		if prev then
			error(
				('prompt variable "%s" is registered twice (by %s and %s)'):format(name, prev.owner, owner_of(caller)),
				2
			)
		end
		local var = { fn = fn, owner = owner_of(caller) }
		variables[name] = var
		invalidate()
		caller:effect(function()
			return function()
				if variables[name] == var then
					variables[name] = nil
				end
				invalidate()
			end
		end, "context registration")
	end

	local function interpolate(text, section, info)
		local out, i = {}, 1
		while true do
			local s = text:find("{{", i, true)
			local e = s and text:find("}}", s + 2, true)
			if not e then
				break -- no (further) `{{ … }}`: the rest is plain text
			end
			local inner = text:sub(s + 2, e - 1)
			if not inner:match(VAR_NAME) then
				error(('malformed prompt variable {{%s}} in section "%s"'):format(inner, section), 0)
			end
			local var = variables[inner]
			if not var then
				error(('unknown prompt variable {{%s}} in section "%s"'):format(inner, section), 0)
			end
			local v = var.fn
			if type(v) == "function" then
				v = v(info)
			end
			if v == nil then
				error(('prompt variable {{%s}} has no value (section "%s")'):format(inner, section), 0)
			end
			out[#out + 1] = text:sub(i, s - 1)
			out[#out + 1] = tostring(v)
			i = e + 2
		end
		out[#out + 1] = text:sub(i)
		return table.concat(out)
	end

	-- the entry that applies to `agent`: the named agent's, then this VM's agent layer, then the
	-- user layer, then the global one
	local function pick(list, agent)
		return (agent ~= nil and list["agent:" .. agent]) or list["agent:"] or list.user or list.global
	end

	local function render(e, model, agent)
		local text = e.text
		local info = { agent = agent, model = model, scope = e.layer }
		if type(text) == "function" then
			text = text(model, info)
		end
		if text == nil or text == "" then
			return nil
		end
		if e.interpolate and type(text) == "string" then
			text = interpolate(text, e.name, info)
		end
		return { name = e.name, tag = e.tag, order = e.order, text = text, raw = e.raw }
	end

	local function wrap(tag, body)
		return ("<%s>\n%s\n</%s>"):format(tag, body, tag)
	end

	--- assemble(model, agent) -> text: the sections in (order, tag) order, separated by blank
	--- lines; raises when a section can't be built
	function R.assemble(model, agent)
		local names = {}
		for name in pairs(slots) do
			names[#names + 1] = name
		end
		table.sort(names)
		local active, completes = {}, {}
		for _, name in ipairs(names) do
			local e = not removed[name] and pick(slots[name], agent)
			if e and (not e.when or e.when(model)) then
				if e.complete then
					completes[#completes + 1] = e
				else
					active[#active + 1] = e
				end
			end
		end
		-- a complete section is the whole prompt (the others aren't built at all)
		local whole
		for _, e in ipairs(completes) do
			local c = render(e, model, agent)
			if c then
				if whole then
					error(('two complete prompt sections are active: "%s" and "%s"'):format(whole.name, c.name), 0)
				end
				whole = c
			end
		end
		if whole then
			return whole.text
		end
		local chosen = {}
		for _, e in ipairs(active) do
			chosen[#chosen + 1] = render(e, model, agent)
		end
		table.sort(chosen, function(x, y)
			if x.order ~= y.order then
				return x.order < y.order
			end
			if x.tag ~= y.tag then
				return x.tag < y.tag
			end
			return x.name < y.name
		end)
		local parts = {}
		for _, c in ipairs(chosen) do
			parts[#parts + 1] = c.raw and c.text or wrap(c.tag, c.text)
		end
		return table.concat(parts, "\n\n")
	end

	return R
end
