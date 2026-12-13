-- One runtime config write = one transaction, run by the host's config writer one at a time.
-- A job is
-- `{ ops = { { path, kind = "set", patch, dotted } | { path, kind = "clear" } }, at }`.
--
--   0 read each owner's live value (`option/current`)                  may yield
--   1 stage & validate: candidate committed/effective values & schema   no shared write
--   2 owner apply per changed leaf (`option/apply`, checked)            may yield; no rollback
--   3 publish every completely applied op (`C.plugins`, kernel, cfg)    no yield
--   4 announce the changed leaves (`option/changed`) and reload non-live plugins
-- On an apply failure, already-applied ops stay applied and are published/announced; the
-- failing op and any remaining unapplied ops are left unchanged and reported to the caller.
--
-- Rules: snapshots are `{ present, value }`; option values never go through `x and y or z`.
local mare, core = ...
local cfg = core.config

local function S()
	return cfg.state
end
local function I()
	return S().internal
end
local function copy(v)
	return S().deepcopy(v)
end
local function snap(v)
	return { present = v ~= nil, value = copy(v) }
end
local function equal(a, b)
	if type(a) ~= type(b) then
		return false
	end
	if type(a) ~= "table" then
		return a == b
	end
	for k, v in pairs(a) do
		if not equal(v, b[k]) then
			return false
		end
	end
	for k in pairs(b) do
		if a[k] == nil then
			return false
		end
	end
	return true
end

local function split(path)
	return path:match("^plugins%.([^.]+)%.([^.]+)$")
end
local function entry(p, k)
	local schema = (S().plugin_schemas or {})[p]
	if schema == nil then
		return nil
	end
	return schema[k]
end
-- a union or a list is one value: replaced, compared and applied as one leaf
local function whole(p, k)
	local e = entry(p, k)
	return e ~= nil and (e.type == "union" or e.type == "list")
end
local function live(p, k)
	local e = entry(p, k)
	return e ~= nil and (e.apply == "live" or e.apply == "next_op")
end
local function effective(p, k, s)
	return S().plugin_effective(p, k, s.present, s.value)
end

-- `src` merged into `dst` by key (tables that are not lists recurse; anything else replaces)
local function merge(dst, src)
	for k, v in pairs(src) do
		if
			type(v) == "table"
			and not cfg.is_nonempty_list(v)
			and type(dst[k]) == "table"
			and not cfg.is_nonempty_list(dst[k])
		then
			merge(dst[k], v)
		else
			dst[k] = copy(v)
		end
	end
	return dst
end

-- the leaves where `old` and `new` differ, as { path, keys, old = snap, new = snap }, sorted by path
local function diff(old, new, path, one, out, keys)
	-- an object on either side is compared leaf by leaf (a side that is absent counts as empty),
	-- so a new or removed entry is announced by its leaves
	local function object(v)
		return type(v) == "table" and not cfg.is_nonempty_list(v) and next(v) ~= nil
	end
	local function object_or_absent(v)
		return v == nil or (type(v) == "table" and not cfg.is_nonempty_list(v))
	end
	local tables = (object(old) or object(new)) and object_or_absent(old) and object_or_absent(new)
	if tables then
		old = old or {}
		new = new or {}
	end
	if one or not tables then
		if not equal(old, new) then
			out[#out + 1] = { path = path, keys = keys or {}, old = snap(old), new = snap(new) }
		end
		return out
	end
	local subkeys, seen = {}, {}
	for k in pairs(old) do
		seen[k] = true
		subkeys[#subkeys + 1] = k
	end
	for k in pairs(new) do
		if not seen[k] then
			subkeys[#subkeys + 1] = k
		end
	end
	table.sort(subkeys, function(a, b)
		return tostring(a) < tostring(b)
	end)
	for _, k in ipairs(subkeys) do
		local next_keys = {}
		for i, p in ipairs(keys or {}) do
			next_keys[i] = p
		end
		next_keys[#next_keys + 1] = k
		diff(old[k], new[k], path .. "." .. tostring(k), false, out, next_keys)
	end
	return out
end

local function get_in(tbl, keys)
	local cur = tbl
	for _, k in ipairs(keys) do
		if type(cur) ~= "table" then
			return nil
		end
		cur = cur[k]
	end
	return cur
end

local function set_in(tbl, keys, val, target_root, idx)
	idx = idx or 1
	local k = keys[idx]
	if idx == #keys then
		tbl[k] = val
		return
	end
	if tbl[k] == nil then
		if val == nil then
			return
		end
		tbl[k] = {}
	elseif type(tbl[k]) ~= "table" then
		return
	end
	local next_target = type(target_root) == "table" and target_root[k] or nil
	set_in(tbl[k], keys, val, next_target, idx + 1)
	if val == nil and next(tbl[k]) == nil and next_target == nil then
		tbl[k] = nil
	end
end

local function restore_sources_below(dst, src, prefix)
	for sk, sv in pairs(src or {}) do
		if sk == prefix or sk:sub(1, #prefix + 1) == prefix .. "." then
			dst[sk] = sv
		end
	end
end

-- what the first runtime write of an option replaced: `mare.config_clear` puts it back
local state = S()
state.runtime_base = state.runtime_base or {}
function state.remember_base(path, existed, value, sources)
	local s = S()
	s.runtime_base = s.runtime_base or {}
	if s.runtime_base[path] == nil then
		s.runtime_base[path] = { existed = existed, value = copy(value), sources = sources }
	end
end

local function fail(msg, info, notices)
	return { ok = false, msg = tostring(msg), info = info, notices = notices }
end

--- One transaction (called by the config writer, in its transaction scope).
function state.config_run(job)
	local s = S()
	local C = I().C
	local ops = {}
	-- 0: the owners' live values
	for i, op in ipairs(job.ops or {}) do
		local p, k = split(op.path)
		if not p then
			return fail(("not a plugin option: %s"):format(tostring(op.path)))
		end
		ops[i] = { op = op, p = p, k = k, path = op.path, live_pre = s.option_current(op.path) }
	end
	-- 1: stage (nothing shared is written)
	local candidate = {}
	for _, o in ipairs(ops) do
		if not candidate[o.p] then
			candidate[o.p] = copy((C.plugins or {})[o.p] or {})
		end
		local own = (C.plugins or {})[o.p] or {}
		o.old_c = snap(own[o.k])
		o.old_eff = snap(effective(o.p, o.k, o.old_c))
		o.one = whole(o.p, o.k)
		if o.op.kind == "clear" then
			o.base = s.runtime_base[o.path]
			if o.base == nil then
				o.new_c = o.old_c -- nothing was written at runtime
			elseif o.base.existed then
				o.new_c = { present = true, value = copy(o.base.value) }
			else
				o.new_c = { present = false }
			end
			if o.new_c.present then
				candidate[o.p][o.k] = copy(o.new_c.value)
			else
				candidate[o.p][o.k] = nil
			end
		else
			local patch = o.op.patch
			local value
			if o.one then
				if o.op.dotted then
					-- a path below a union or a list changes the owner's real value, then replaces
					local under = o.live_pre
					if under == nil then
						under = o.old_eff.value
					end
					if type(under) == "table" then
						value = merge(copy(under), patch)
					else
						value = copy(patch)
					end
				else
					value = copy(patch)
				end
			elseif type(patch) == "table" and not cfg.is_nonempty_list(patch) and type(o.old_c.value) == "table" then
				-- an object or a map: by key into the committed value (a dotted write is a sparse
				-- patch, so untouched siblings are never copied into the runtime layer)
				value = merge(copy(o.old_c.value), patch)
			else
				value = copy(patch)
			end
			o.new_c = { present = true, value = value }
			candidate[o.p] = candidate[o.p] or {}
			candidate[o.p][o.k] = copy(value)
		end
		o.new_eff = snap(effective(o.p, o.k, o.new_c))
		o.committed_changes = diff(o.old_eff.value, o.new_eff.value, o.path, o.one, {})
		-- what the owner saw before: its live value when it reports one
		local base = o.live_pre
		if base == nil then
			base = o.old_eff.value
		end
		o.changes = diff(base, o.new_eff.value, o.path, o.one, {})
		-- the conversion the publish point does for the kernel copy, done here so it cannot fail there
		local ok, err = s.config_convertible(o.new_c.value)
		if not ok then
			return fail(("%s: %s"):format(o.path, tostring(err)))
		end
	end
	if next(candidate) ~= nil then
		local problems = s.validate_options({ plugins = candidate })
		if #problems > 0 then
			return fail(table.concat(problems, "; "))
		end
	end
	-- 2: owners apply; stop on first failure without rolling back previously applied ops
	local applied_ops, not_applied, seen_not_applied, failure = {}, {}, {}, nil
	local function add_not_applied(path)
		if path and not seen_not_applied[path] then
			seen_not_applied[path] = true
			not_applied[#not_applied + 1] = path
		end
	end
	for idx, o in ipairs(ops) do
		local applied_leaves = {}
		for leaf_i, leaf in ipairs(o.changes) do
			local ok, err = pcall(s.option_apply, leaf.path, copy(leaf.new.value))
			if not ok then
				failure = err
				for k = leaf_i, #o.changes do
					add_not_applied(o.changes[k].path)
				end
				for j = idx + 1, #ops do
					add_not_applied(ops[j].path)
				end
				break
			end
			applied_leaves[#applied_leaves + 1] = leaf
		end
		if failure then
			if #applied_leaves > 0 then
				-- Align committed state, announcements, and reload flags with the applied leaf
				-- prefix without rolling back already-applied leaves.
				local partial_val = type(o.old_c.value) == "table" and copy(o.old_c.value) or {}
				for _, al in ipairs(applied_leaves) do
					if #al.keys > 0 then
						local v = get_in(o.new_c.value, al.keys)
						set_in(partial_val, al.keys, copy(v), o.new_c.value)
					end
				end
				local partial_c
				if not o.new_c.present and next(partial_val) == nil then
					partial_c = { present = false }
				else
					partial_c = { present = true, value = partial_val }
				end
				local partial_eff = snap(effective(o.p, o.k, partial_c))
				local committed_changes = diff(o.old_eff.value, partial_eff.value, o.path, o.one, {})
				o.partial = true
				o.new_c = partial_c
				o.new_eff = partial_eff
				o.changes = applied_leaves
				o.committed_changes = committed_changes
				applied_ops[#applied_ops + 1] = o
			end
			break
		end
		applied_ops[#applied_ops + 1] = o
	end
	-- 3: publish every op (or partial leaf prefix) whose apply succeeded
	C.plugins = C.plugins or {}
	for _, o in ipairs(applied_ops) do
		C.plugins[o.p] = C.plugins[o.p] or {}
		local own = C.plugins[o.p]
		local old_sources = I().sources_at(o.path)
		if o.new_c.present then
			own[o.k] = copy(o.new_c.value)
		else
			own[o.k] = nil
		end
		I().clear_sources(o.path)
		if o.op.kind == "clear" then
			if o.partial then
				for sk, src in pairs(old_sources) do
					s.sources[sk] = src
				end
				local base_sources = o.base and o.base.sources or old_sources
				for _, al in ipairs(o.changes) do
					I().clear_sources(al.path)
					restore_sources_below(s.sources, base_sources, al.path)
				end
			else
				if o.base then
					for sk, src in pairs(o.base.sources or {}) do
						s.sources[sk] = src
					end
				else
					for sk, src in pairs(old_sources) do
						s.sources[sk] = src
					end
				end
				s.runtime_base[o.path] = nil
			end
		else
			for sk, src in pairs(old_sources) do
				s.sources[sk] = src
			end
			s.remember_base(o.path, o.old_c.present, o.old_c.value, old_sources)
			s.sources[o.path] = { layer = s.layer_runtime, where = job.at }
			local seen_src = {}
			local function mark_runtime_leaves(list)
				for _, al in ipairs(list) do
					if not seen_src[al.path] then
						seen_src[al.path] = true
						I().clear_sources(al.path)
						local v = get_in(o.new_c.value, al.keys)
						if v ~= nil then
							I().record_leaves(al.path, v, s.layer_runtime, job.at)
						end
					end
				end
			end
			mark_runtime_leaves(o.committed_changes)
			mark_runtime_leaves(o.changes)
		end
		if o.new_c.present then
			s.plugin_kernel_sync(o.p, o.k, o.new_c.value)
		else
			s.plugin_kernel_sync(o.p, o.k, nil)
		end
		-- fetched now: a reload may have replaced the plugin instance since staging
		local running = s.plugin_running(o.p)
		if running then
			running[o.k] = copy(o.new_eff.value)
		end
	end
	-- 4: announce the changed leaves; reload a plugin with a changed option that is not applied live
	local notices, reload, reconcile, touched, seen_reload, seen_reconcile, seen_touched = {}, {}, {}, {}, {}, {}, {}
	for _, o in ipairs(applied_ops) do
		if not seen_touched[o.p] then
			seen_touched[o.p] = true
			touched[#touched + 1] = o.p
		end
		local notice_leaves = live(o.p, o.k) and o.changes or o.committed_changes
		for _, leaf in ipairs(notice_leaves) do
			-- announced redacted (the one redactor); the kernel copy and running cfg keep real values
			local safe, redacted = mare.config_redact(leaf.path, copy(leaf.new.value))
			notices[#notices + 1] = { name = leaf.path, value = safe, redacted = redacted or nil }
		end
		if not live(o.p, o.k) then
			if #o.committed_changes > 0 then
				if not seen_reload[o.p] then
					seen_reload[o.p] = true
					reload[#reload + 1] = o.p
				end
			elseif #o.changes > 0 and not seen_reconcile[o.p] then
				seen_reconcile[o.p] = true
				reconcile[#reconcile + 1] = o.p
			end
		end
	end
	if failure then
		local msg = tostring(failure):gsub("\nstack traceback:.*", "")
		if #not_applied > 0 then
			msg = msg .. "; did not apply: " .. table.concat(not_applied, ", ")
		end
		local applied = {}
		for _, o in ipairs(applied_ops) do
			applied[#applied + 1] = o.path
		end
		return {
			ok = false,
			msg = msg,
			info = { committed = #applied_ops > 0 or nil, applied = applied, not_applied = not_applied },
			notices = notices,
			reload = reload,
			reconcile = reconcile,
			touched = touched,
		}
	end
	return { ok = true, notices = notices, reload = reload, reconcile = reconcile, touched = touched }
end

-- the caller's error for a failed answer
local function raise(msg, info)
	local text = tostring(msg):gsub("\nstack traceback:.*", "")
	if type(info) == "table" and info.kind == "reload_failed" then
		local data = {
			kind = "reload_failed",
			committed = info.committed ~= nil and info.committed or true,
			plugins = info.plugins or {},
		}
		local err = {
			code = "options.reload_failed",
			message = text,
			data = data,
		}
		setmetatable(err, {
			__tostring = function(self)
				return self.code .. ": " .. self.message
			end,
		})
		error(err, 0)
	end
	error(text, 0)
end

--- A runtime write of `batch = { [plugin] = { [key] = value } }`; `dotted[plugin][key]` marks a
--- key written below its top (RPC `plugins.p.k.leaf`: the value is then the sparse patch).
--- Returns `(ok, msg, info)` so host callers can inspect partial-commit metadata without raising.
function state.config_write_detailed(batch, dotted, at)
	local plugins = {}
	for p in pairs(batch) do
		plugins[#plugins + 1] = p
	end
	table.sort(plugins)
	local ops = {}
	for _, p in ipairs(plugins) do
		local keys = {}
		for k in pairs(batch[p]) do
			keys[#keys + 1] = k
		end
		table.sort(keys)
		for _, k in ipairs(keys) do
			ops[#ops + 1] = {
				path = "plugins." .. p .. "." .. k,
				kind = "set",
				patch = copy(batch[p][k]),
				dotted = dotted ~= nil and dotted[p] ~= nil and dotted[p][k] == true,
			}
		end
	end
	return S().config_submit({ ops = ops, at = at })
end

function state.config_write(batch, dotted, at)
	local ok, msg, info = state.config_write_detailed(batch, dotted, at)
	if not ok then
		raise(msg, info)
	end
end

--- `mare.config_clear(path)` at runtime for a plugin option; false when `path` is not one.
function state.config_clear_runtime(path)
	if not split(path) then
		return false
	end
	local ok, msg, info = S().config_submit({ ops = { { path = path, kind = "clear" } } })
	if not ok then
		raise(msg, info)
	end
	return true
end
