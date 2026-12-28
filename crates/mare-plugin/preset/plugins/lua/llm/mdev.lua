-- llm.mdev: models.dev reasoning_options derivation, provider-local normalised
-- metadata lookup, and fetch failure backoff.
--
-- Adapted models.dev reasoning_options derivation, normalization, and fetch failure backoff
-- (MIT License, Copyright (c) 2026 yetone; MIT License).
local M = {}
local window = require("mare_lib")
M.MIN_CONTEXT_WINDOW = window.MIN_CONTEXT_WINDOW
M.valid_window = window.valid_window
M.window_of_limit = window.window_of_limit

local RETRY_FIRST_MS = 2 * 60 * 1000
local RETRY_MAX_MS = 60 * 60 * 1000
M.RETRY_FIRST_MS = RETRY_FIRST_MS
M.RETRY_MAX_MS = RETRY_MAX_MS

function M.next_retry_ms(prev_ms)
	local prev = tonumber(prev_ms) or 0
	if prev <= 0 then
		return RETRY_FIRST_MS
	end
	return math.min(prev * 2, RETRY_MAX_MS)
end

function M.bare_id(id)
	if type(id) ~= "string" then
		return ""
	end
	local s = id:match("^%s*(.-)%s*$") or ""
	local tail = s:match("([^/]+)$")
	return tail or s
end

local function is_snapshot_date(s)
	if type(s) ~= "string" or not s:match("^%d+$") then
		return false
	end
	if #s == 8 and s:sub(1, 2) == "20" then
		return true
	end
	if #s == 6 then
		local yy = tonumber(s:sub(1, 2))
		local mm = tonumber(s:sub(3, 4))
		local dd = tonumber(s:sub(5, 6))
		return yy >= 23 and yy <= 39 and mm >= 1 and mm <= 12 and dd >= 1 and dd <= 31
	end
	return false
end

--- Normalised same-model key for metadata matching only (never model resolution):
--- lowercase, strip prefix up to last '/', collapse spaces/'_'/'-' runs into '-',
--- turn version '.' or 'p' between digits into '-', and strip trailing YYYYMMDD
--- or YYMMDD snapshot date after '-' or '@'.
function M.same_model(id)
	if type(id) ~= "string" then
		return ""
	end
	local k = (id:match("^%s*(.-)%s*$") or ""):lower()
	local tail = k:match("([^/]+)$")
	if tail then
		k = tail
	end
	k = k:gsub("[%s_%-]+", "-")
	k = k:gsub("^%-+", ""):gsub("%-+$", "")
	while true do
		local next_k, n = k:gsub("(%d)[%.p](%d)", "%1-%2")
		k = next_k
		if n == 0 then
			break
		end
	end
	local prefix, sep_tail = k:match("^(.*)[%-@]([^%-@]+)$")
	if prefix and prefix ~= "" and is_snapshot_date(sep_tail) then
		k = prefix
	end
	return k
end

--- Extract effort levels from a models.dev entry's `reasoning_options`.
--- Maps `"none"` -> `"off"`. Adds `"off"` from a `"toggle"` option only when
--- `allow_toggle_off` is true (verified provider declaration).
--- Returns `efforts_or_nil, is_budgeted`.
function M.efforts_from_entry(e, allow_toggle_off)
	if type(e) ~= "table" or type(e.reasoning_options) ~= "table" then
		return nil, false
	end
	local out
	local seen = {}
	local toggle = false
	local budgeted = false
	for _, opt in ipairs(e.reasoning_options) do
		if type(opt) == "table" then
			local kind = opt.type
			if kind == "toggle" then
				toggle = true
			elseif kind == "budget_tokens" then
				budgeted = true
			elseif kind == "effort" and type(opt.values) == "table" then
				out = {}
				seen = {}
				for _, raw in ipairs(opt.values) do
					if type(raw) == "string" and raw ~= "" and raw ~= "null" then
						local v = raw == "none" and "off" or raw
						if not seen[v] then
							seen[v] = true
							out[#out + 1] = v
						end
					end
				end
			end
		end
	end
	if not out or #out == 0 then
		return nil, budgeted
	end
	if allow_toggle_off and toggle and not seen.off then
		local with_off = { "off" }
		for i = 1, #out do
			with_off[i + 1] = out[i]
		end
		return with_off, budgeted
	end
	return out, budgeted
end

--- Return reasoning effort levels for `e` within provider table `md_prov`:
--- its own `reasoning_options` levels, else (for a thinking non-budgeted model
--- with a `family`) those of the newest same-family thinking model in `md_prov`
--- released on or before `e.release_date`.
function M.levels_for_entry(md_prov, entry_id, e, allow_toggle_off)
	if type(e) ~= "table" then
		return nil
	end
	local own, budgeted = M.efforts_from_entry(e, allow_toggle_off)
	if own then
		return own
	end
	if e.reasoning ~= true or budgeted or type(e.family) ~= "string" or e.family == "" or type(md_prov) ~= "table" then
		return nil
	end
	local rel = type(e.release_date) == "string" and e.release_date or ""
	local kin_id, kin_date, kin_efforts
	for xid, x in pairs(md_prov) do
		if type(x) == "table" and xid ~= entry_id and x.family == e.family and x.reasoning == true then
			local xrel = type(x.release_date) == "string" and x.release_date or ""
			if not (rel ~= "" and xrel > rel) then
				if not kin_efforts or xrel > kin_date or (xrel == kin_date and xid > kin_id) then
					local xe = M.efforts_from_entry(x, allow_toggle_off)
					if xe then
						kin_id, kin_date, kin_efforts = xid, xrel, xe
					end
				end
			end
		end
	end
	return kin_efforts
end

function M.is_hidden_signal(e)
	if type(e) ~= "table" then
		return false
	end
	if e.status == "deprecated" then
		return true
	end
	if type(e.type) == "string" and e.type ~= "" and e.type ~= "chat" then
		return true
	end
	if e.tool_call == false then
		return true
	end
	return false
end

local function rates(c)
	return {
		input = tonumber(c.input),
		output = tonumber(c.output),
		cache_read = tonumber(c.cache_read),
		cache_write = tonumber(c.cache_write),
	}
end

--- A models.dev `cost`: the flat per-million rates plus `tiers`, each `{ size, input?, output?,
--- cache_read?, cache_write? }` priced for requests whose prompt exceeds `size`. Only models.dev
--- tiers of `tier = { type = "context", size > 0 }` are kept.
function M.cost_of(c)
	local out = rates(c)
	for _, t in ipairs(type(c.tiers) == "table" and c.tiers or {}) do
		local tier = type(t) == "table" and type(t.tier) == "table" and t.tier or {}
		local size = tonumber(tier.size)
		if tier.type == "context" and size and size > 0 then
			local r = rates(t)
			r.size = size
			out.tiers = out.tiers or {}
			out.tiers[#out.tiers + 1] = r
		end
	end
	return out
end

local index_cache = setmetatable({}, { __mode = "k" })

local function build_provider_index(pm)
	local bare = {}
	local same = {}
	local ids = {}
	for mid in pairs(pm) do
		if type(mid) == "string" then
			ids[#ids + 1] = mid
		end
	end
	table.sort(ids)
	for _, mid in ipairs(ids) do
		local e = pm[mid]
		if type(e) == "table" then
			local b = M.bare_id(mid)
			if b ~= "" and not bare[b] then
				bare[b] = { id = mid, entry = e }
			end
			local sk = M.same_model(mid)
			if sk ~= "" and not same[sk] then
				same[sk] = { id = mid, entry = e }
			end
		end
	end
	return { exact = pm, bare = bare, same = same }
end

local function get_index(md_table)
	local idx = index_cache[md_table]
	if not idx then
		idx = { providers = {} }
		index_cache[md_table] = idx
	end
	return idx
end

--- Provider-local normalised metadata lookup (for metadata enrichment only, never model
--- resolution). An unknown model gets no metadata from other providers; the caller falls
--- back to the provider's defaults.
--- Order:
---   1. Exact `id` under `md_table.providers[pid]`
---   2. Bare id after `/` under `md_table.providers[pid]`
---   3. Same-model key under `md_table.providers[pid]`
--- Returns `entry, matched_id, provider_models_or_nil, is_provider_entry`; a hit is always a
--- provider-local entry (`is_provider_entry = true`).
function M.lookup(md_table, pid, id)
	if
		pid == false
		or type(md_table) ~= "table"
		or type(md_table.providers) ~= "table"
		or type(id) ~= "string"
		or id == ""
	then
		return nil, nil, nil, false
	end
	local idx = get_index(md_table)
	local pm = pid and md_table.providers[pid] or nil
	local bare = M.bare_id(id)
	local sk = M.same_model(id)
	if type(pm) == "table" then
		local exact = pm[id]
		if type(exact) == "table" then
			return exact, id, pm, true
		end
		local pidx = idx.providers[pid]
		if not pidx then
			pidx = build_provider_index(pm)
			idx.providers[pid] = pidx
		end
		if bare ~= "" and bare ~= id then
			if type(pm[bare]) == "table" then
				return pm[bare], bare, pm, true
			end
			local hit = pidx.bare[bare]
			if hit then
				return hit.entry, hit.id, pm, true
			end
		end
		if sk ~= "" then
			local hit = pidx.same[sk]
			if hit then
				return hit.entry, hit.id, pm, true
			end
		end
	end

	return nil, nil, nil, false
end

return M
