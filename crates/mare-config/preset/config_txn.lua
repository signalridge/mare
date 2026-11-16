-- The runtime config write transaction (SPEC 5.8.2 第 6 条): `mare.plugin(name, t)` and
-- `mare.config_clear(path)` outside config execution, and one RPC `options.set` batch of
-- `plugins.*` keys. States and owners (b35a CFG):
--   committed value + sources  config layer   snapshot, restored exactly (absent → removed)
--   kernel config copy         kernel         re-synced from the committed value
--   running `cfg[key]`         plugin         snapshot, restored exactly (replace, never merge)
--   owner's live state         owning plugin  read via `option/current`, restored by a
--                                             compensating `option/apply` (also when absent)
-- Order: lock → base → validate → snapshot → commit → apply per leaf → compensate | notify → unlock.
-- Loaded with the runtime surface; the config layer's internals come from `mare._cfg_internal`.
local mare = ...

local function I()
	return mare._cfg_internal
end
local function copy(v)
	return mare._deepcopy(v)
end

-- One writer at a time (a fair host-wide lock). Reentrant for the coroutine that holds it, so a
-- write issued by an owner while applying runs inline instead of waiting on itself.
local holder, depth = nil, 0
local function locked(fn)
	local co = coroutine.running()
	if holder == co then
		depth = depth + 1
		local ok, err = pcall(fn)
		depth = depth - 1
		if not ok then
			error(err, 0)
		end
		return
	end
	local id = mare._config_lock()
	holder, depth = co, 1
	local ok, err = pcall(fn)
	holder, depth = nil, 0
	mare._config_unlock(id)
	if not ok then
		error(err, 0)
	end
end

local function entry(p, k)
	local schema = (mare._plugin_schemas or {})[p]
	return schema and schema[k] or nil
end
-- a union or a list is one value: replaced, announced and applied as one leaf
local function whole(p, k)
	local e = entry(p, k)
	return e ~= nil and (e.type == "union" or e.type == "list")
end
local function live(p, k)
	local e = entry(p, k)
	return e ~= nil and (e.apply == "live" or e.apply == "next_op")
end
local function default(p, k)
	return copy(((mare._plugin_defaults or {})[p] or {})[k])
end
local function is_list(t)
	return type(t) == "table" and (#t > 0 or next(t) == nil)
end

-- leaves of `v` under `path` as { path, value } (a list, a union or a non-table is one leaf)
local function leaves(path, v, one, out)
	if one or type(v) ~= "table" or is_list(v) then
		out[#out + 1] = { path = path, value = copy(v) }
		return out
	end
	for k, x in pairs(v) do
		leaves(path .. "." .. tostring(k), x, false, out)
	end
	return out
end

-- the value in effect for the owner: its live state when it reports one, else the running cfg's
-- value, else the committed value or the declared default — never redacted
local function current(p, k)
	local v = mare._option_current("plugins." .. p .. "." .. k)
	if v ~= nil then
		return copy(v)
	end
	local running = mare._plugin_running(p)
	if running and running[k] ~= nil then
		return copy(running[k])
	end
	local own = ((I().C.plugins or {})[p] or {})[k]
	if own ~= nil then
		return copy(own)
	end
	return default(p, k)
end

local function walk(v, rest)
	for part in rest:gmatch("[^.]+") do
		if type(v) ~= "table" then
			return nil
		end
		v = v[part]
	end
	return v
end

-- path -> what the first runtime write of that option replaced (for `mare.config_clear`)
mare._runtime_base = mare._runtime_base or {}
function mare._remember_base(path, existed, value, sources)
	if mare._runtime_base[path] == nil then
		mare._runtime_base[path] = { existed = existed, value = copy(value), sources = sources }
	end
end

--- Run one transaction over `items`: { p, k, exists, value, sources?, leaves } — the committed
--- value after it (`exists = false` removes the key), the sources to record (nil: the runtime
--- layer at `at`, per leaf), and the leaves the owner applies.
local function transact(items, at)
	local C = I().C
	local snaps = {}
	for i, it in ipairs(items) do
		C.plugins = C.plugins or {}
		C.plugins[it.p] = C.plugins[it.p] or {}
		local path = "plugins." .. it.p .. "." .. it.k
		local running = mare._plugin_running(it.p)
		snaps[i] = {
			existed = C.plugins[it.p][it.k] ~= nil,
			old = copy(C.plugins[it.p][it.k]),
			sources = I().sources_at(path),
			running = running,
			run_old = running and copy(running[it.k]) or nil,
			live_old = current(it.p, it.k),
		}
		mare._remember_base(path, snaps[i].existed, snaps[i].old, snaps[i].sources)
	end
	-- commit: config + sources, kernel copy, running cfg (every touched key, live or not: a
	-- session started before a reload sees the new value)
	local function put(i, exists, value, sources)
		local it, s = items[i], snaps[i]
		local own = C.plugins[it.p]
		local path = "plugins." .. it.p .. "." .. it.k
		if exists then
			own[it.k] = copy(value)
		else
			own[it.k] = nil
		end
		I().clear_sources(path)
		if sources then
			for sk, src in pairs(sources) do
				mare._sources[sk] = src
			end
		elseif exists then
			I().record_leaves(path, value, mare._layer_runtime, at)
		end
		mare._plugin_kernel_sync(it.p, { it.k }, { [it.k] = own[it.k] })
		if s.running then
			if own[it.k] ~= nil then
				s.running[it.k] = copy(own[it.k])
			else
				s.running[it.k] = default(it.p, it.k)
			end
		end
	end
	local function restore(i)
		local s = snaps[i]
		put(i, s.existed, s.old, s.sources)
		if s.running then
			s.running[items[i].k] = s.run_old
		end
	end
	for i, it in ipairs(items) do
		put(i, it.exists, it.value, it.sources)
	end
	-- apply leaf by leaf, recording what the owners took
	local applied, failure = {}, nil
	for i, it in ipairs(items) do
		for _, leaf in ipairs(it.leaves) do
			local ok, err = pcall(mare._option_apply, leaf.path, leaf.value)
			if not ok then
				failure = err
				break
			end
			applied[#applied + 1] = { i = i, path = leaf.path }
		end
		if failure then
			break
		end
	end
	if not failure then
		for _, it in ipairs(items) do
			for _, leaf in ipairs(it.leaves) do
				mare._option_notify(leaf.path, leaf.value)
			end
		end
		local reload = {}
		for _, it in ipairs(items) do
			if not live(it.p, it.k) then
				reload[it.p] = true
			end
		end
		for p in pairs(reload) do
			mare._plugin_reload_later(p)
		end
		return
	end
	-- refused: owners that already applied get their previous live value back (also when it was
	-- absent: the default, or nil), in reverse; then the config, sources, kernel copy and running
	-- cfg go back. A compensation that fails keeps that option's new value everywhere and is named
	-- in the error, so config, owner and announcements agree.
	local stuck, notes = {}, {}
	for n = #applied, 1, -1 do
		local a = applied[n]
		local it, s = items[a.i], snaps[a.i]
		local prefix = "plugins." .. it.p .. "." .. it.k
		local prev = a.path == prefix and s.live_old or walk(s.live_old, a.path:sub(#prefix + 2))
		local ok, err = pcall(mare._option_apply, a.path, copy(prev))
		if not ok then
			stuck[a.i] = true
			notes[#notes + 1] = ("could not restore %s: %s"):format(a.path, tostring(err))
		end
	end
	for i = #items, 1, -1 do
		if not stuck[i] then
			restore(i)
		end
	end
	for i, it in ipairs(items) do
		if stuck[i] then
			for _, leaf in ipairs(it.leaves) do
				mare._option_notify(leaf.path, leaf.value)
			end
		end
	end
	if #notes > 0 then
		error(tostring(failure) .. "; " .. table.concat(notes, "; "), 0)
	end
	error(failure, 0)
end

-- merge `src` into `dst` leaf by leaf (tables by key; a list or a non-table replaces)
local function merge_leaves(dst, src)
	for k, v in pairs(src) do
		if type(v) == "table" and not is_list(v) and type(dst[k]) == "table" and not is_list(dst[k]) then
			merge_leaves(dst[k], v)
		else
			dst[k] = copy(v)
		end
	end
	return dst
end

--- A runtime write of `batch = { [plugin] = { [key] = value } }`. `dotted[plugin][key]` marks a
--- key written below its top (RPC `plugins.p.k.leaf`): it merges into the owner's current,
--- unredacted value (b35a #1). Validated as a whole, then one transaction.
function mare._config_write(batch, dotted, at)
	locked(function()
		local items = {}
		local plugins = {}
		for p in pairs(batch) do
			plugins[#plugins + 1] = p
		end
		table.sort(plugins)
		local candidate = {}
		for _, p in ipairs(plugins) do
			candidate[p] = {}
			local keys = {}
			for k in pairs(batch[p]) do
				keys[#keys + 1] = k
			end
			table.sort(keys)
			for _, k in ipairs(keys) do
				local v = copy(batch[p][k])
				if dotted and dotted[p] and dotted[p][k] then
					local base = current(p, k)
					if type(base) == "table" and type(v) == "table" then
						v = merge_leaves(base, v)
					end
				end
				candidate[p][k] = v
				items[#items + 1] = { p = p, k = k, patch = batch[p][k], value = v }
			end
		end
		local problems = mare._validate_options({ plugins = copy(candidate) })
		if #problems > 0 then
			error(table.concat(problems, "; "), 0)
		end
		local C = I().C
		for _, it in ipairs(items) do
			local own = ((C.plugins or {})[it.p] or {})[it.k]
			local path = "plugins." .. it.p .. "." .. it.k
			local one = whole(it.p, it.k)
			-- an object merges into the committed one (a union or a list replaces it); the owner
			-- applies the leaves the write names
			if not one and type(own) == "table" and not is_list(own) and type(it.value) == "table" then
				it.value = merge_leaves(copy(own), it.value)
			end
			it.exists = true
			it.leaves = leaves(path, (dotted and dotted[it.p] and dotted[it.p][it.k]) and it.value or it.patch, one, {})
		end
		transact(items, at)
	end)
end

--- `mare.config_clear(path)` at runtime: the runtime write of a whole option goes, the startup
--- value (or its absence) and sources come back, applied and announced as one transaction.
function mare._config_clear_runtime(path)
	local plugin, key = path:match("^plugins%.([^.]+)%.([^.]+)$")
	if not plugin then
		return false
	end
	locked(function()
		local base = mare._runtime_base[path]
		if base == nil then
			return -- nothing was written at runtime
		end
		local value = base.existed and copy(base.value) or nil
		local effective = value
		if effective == nil then
			effective = default(plugin, key)
		end
		local item = {
			p = plugin,
			k = key,
			exists = base.existed,
			value = value,
			sources = base.sources or {},
			leaves = { { path = path, value = effective } },
		}
		mare._runtime_base[path] = nil
		local ok, err = pcall(transact, { item }, nil)
		if not ok then
			mare._runtime_base[path] = base
			error(err, 0)
		end
		mare._runtime_base[path] = nil -- the transaction's own snapshot re-remembered it
	end)
	return true
end
