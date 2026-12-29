-- Interface translations: `mare.i18n`. The English source text is the key; the Rust store
-- (mare-shared/src/i18n.rs) holds the loaded dictionaries and does the lookup, and this chunk owns
-- registration: ids, lazy loaders and removal with the registering plugin.
-- Installed by the core before init.lua. Which locale is active is the locale plugin's decision.

local mare, core = ...
local host = core.i18n

mare.i18n = {}

local next_id = 0
-- id -> { ns, code, load, owner }: dictionaries whose locale has not been active yet
local pending = {}
local active = {}

local function check_string(fn_name, name, value)
	if type(value) ~= "string" or value == "" then
		error(("mare.i18n.%s: %s must be a non-empty string"):format(fn_name, name), 3)
	end
end

function mare.i18n.register(ns, code, dict)
	check_string("register", "ns", ns)
	check_string("register", "code", code)
	if code == "en" then
		error("mare.i18n.register: English is the source text; it has no dictionary", 2)
	end
	if type(dict) ~= "table" and type(dict) ~= "function" then
		error("mare.i18n.register: dict must be a table or a function returning one", 2)
	end
	next_id = next_id + 1
	local id = next_id
	if type(dict) == "function" and not active[code] then
		pending[id] = { ns = ns, code = code, load = dict, owner = host.current_owner() }
	else
		host.put(id, ns, code, type(dict) == "function" and dict() or dict)
	end
	local function drop()
		pending[id] = nil
		host.remove(id)
	end
	local detach = host.attach_disposer(drop)
	return {
		remove = function()
			drop()
			if detach then
				detach()
				detach = nil
			end
		end,
	}
end

function mare.i18n.use(chain)
	if type(chain) ~= "table" then
		error("mare.i18n.use: chain must be a list of locale codes", 2)
	end
	host.set_chain(chain)
	active = {}
	for _, code in ipairs(chain) do
		active[code] = true
	end
	local due = {}
	for id, entry in pairs(pending) do
		if active[entry.code] then
			due[#due + 1] = id
		end
	end
	-- in registration order: the newest dictionary wins
	table.sort(due)
	for _, id in ipairs(due) do
		local entry = pending[id]
		pending[id] = nil
		local ok, err = pcall(function()
			host.put(id, entry.ns, entry.code, entry.load())
		end)
		if not ok then
			mare.log(
				"warn",
				("mare.i18n: loading the %s dictionary of `%s` (plugin %s) failed: %s"):format(
					entry.code,
					entry.ns,
					entry.owner or "none",
					tostring(err)
				)
			)
		end
	end
end

function mare.i18n.locale()
	return host.locale() or "en"
end

function mare.i18n.t(ns, text, vars)
	return host.lookup(ns, text, vars)
end

function mare.i18n.bind(ns)
	check_string("bind", "ns", ns)
	return function(text, vars)
		return host.lookup(ns, text, vars)
	end
end
