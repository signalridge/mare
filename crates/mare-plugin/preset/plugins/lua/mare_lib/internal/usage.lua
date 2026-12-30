-- mare_lib.internal.usage: internal part of mare_lib, not public API; require("mare_lib") instead.
-- Usage and cost: output limits, context windows, usage cost (incl. OpenRouter), model images,
-- cache retention, stale-usage checks, token estimates and context-gauge usage. Called once per
-- mare_lib load with its table `M`; installs these fields there.
return function(M)
	function M.positive_integer(value)
		return type(value) == "number" and value == value and value ~= math.huge and value > 0 and value % 1 == 0
	end

	function M.output_limit(requested, model_limit)
		local value = requested
		if value == nil then
			value = model_limit
		end
		if value == nil then
			value = 16384
		end
		return M.positive_integer(value) and value or nil
	end

	local MIN_CONTEXT_WINDOW = 2048
	M.MIN_CONTEXT_WINDOW = MIN_CONTEXT_WINDOW
	M.DEFAULT_CONTEXT_WINDOW = 1000000

	function M.valid_window(n)
		n = tonumber(n)
		return (n and n >= MIN_CONTEXT_WINDOW) and n or nil
	end

	function M.window_of_limit(lim)
		if type(lim) ~= "table" then
			return nil
		end
		local lim_ctx = M.valid_window(lim.context)
		local lim_in = M.valid_window(lim.input)
		if lim_in and (not lim_ctx or lim_in <= lim_ctx) then
			return lim_in
		end
		return lim_ctx
	end

	local function valid_cost(v)
		return type(v) == "number" and v == v and v ~= math.huge and v ~= -math.huge and v >= 0
	end

	--- True when a dialect/endpoint targets OpenRouter.
	function M.is_openrouter(dialect, url)
		if dialect == "openrouter" then
			return true
		end
		if type(url) ~= "string" or url == "" then
			return false
		end
		local ok, normalized = pcall(mare.http.build_url, url)
		if not ok or type(normalized) ~= "string" then
			return false
		end
		local authority = normalized:match("^https?://([^/?#]+)")
		if not authority then
			return false
		end
		authority = authority:match("([^@]+)$") or authority
		if authority:sub(1, 1) == "[" then
			return false
		end
		local host = authority:match("^([^:]+):?%d*$")
		if not host or host == "" then
			return false
		end
		host = host:gsub("%.$", "")
		return host == "openrouter.ai" or host:sub(-14) == ".openrouter.ai"
	end

	--- The rates for usage `u` under cost `c`: the tier with the largest `size` that the prompt
	--- (input + cache reads + cache writes) exceeds, field by field over the flat rates, or `c`
	--- when none applies. A tier that prices input but not a cache field leaves that field to the
	--- input-based fallback (1.25x / 2x writes, 0.1x reads) instead of the flat cache price.
	--- Usage summed over several server-side iterations is tiered by its sum, not per iteration.
	local function tier_rates(c, u)
		local prompt = (u.input or 0) + (u.cache_read or 0) + (u.cache_write or 0)
		local best, best_size
		for _, t in ipairs(type(c.tiers) == "table" and c.tiers or {}) do
			local size = type(t) == "table" and tonumber(t.size)
			if size and size > 0 and prompt > size and (best_size == nil or size > best_size) then
				best, best_size = t, size
			end
		end
		if best == nil then
			return c
		end
		local own_input = tonumber(best.input) ~= nil
		local function rate(k, derived)
			local v = tonumber(best[k])
			if v ~= nil or (derived and own_input) then
				return v
			end
			return c[k]
		end
		return {
			input = rate("input"),
			output = rate("output"),
			cache_read = rate("cache_read", true),
			cache_write = rate("cache_write", true),
			cache_write_1h = rate("cache_write_1h", true),
		}
	end

	--- Cost multiplier for `u.service_tier` from `model.service_tiers`, or 1 when absent,
	--- standard, or unmatched.
	local function service_tier_scale(model, tier)
		if type(tier) ~= "string" or tier == "" or tier == "default" or tier == "standard" then
			return 1
		end
		local tiers = type(model) == "table" and model.service_tiers or nil
		if type(tiers) ~= "table" then
			return 1
		end
		for _, entry in ipairs(tiers) do
			if type(entry) == "table" and entry.id == tier then
				return valid_cost(entry.cost_scale) and entry.cost_scale or 1
			end
		end
		return 1
	end

	--- Compute one request's USD cost and source (`"actual"` | `"estimated"` | `"subscription"` | `"unknown"`).
	--- Returns `0, "subscription"` for subscription requests, or `nil, "unknown"` when usage is empty,
	--- inconsistent, or pricing is missing for non-zero tokens.
	function M.usage_cost(model, u, subscription)
		if subscription then
			return 0, "subscription"
		end
		if type(u) ~= "table" or next(u) == nil then
			return nil, "unknown"
		end
		if valid_cost(u.cost) then
			return u.cost, "actual"
		end
		-- the provider could not tell how its tokens split between prices
		if u.cost_unknown == true then
			return nil, "unknown"
		end
		local c = type(model) == "table" and model.cost or nil
		if type(c) ~= "table" then
			return nil, "unknown"
		end
		c = tier_rates(c, u)
		local total_cw = u.cache_write or 0
		local raw_1h = u.cache_write_1h or 0
		if raw_1h < 0 or raw_1h > total_cw then
			return nil, "unknown"
		end
		local long_tokens = raw_1h
		local short_tokens = total_cw - long_tokens
		local short_rate = c.cache_write or (c.input and c.input * 1.25)
		-- Fall back to 5m cache_write rate when input rate is omitted so 1h writes are never priced at $0.
		local long_rate = c.cache_write_1h or (c.input and c.input * 2) or short_rate
		if (u.input or 0) > 0 and c.input == nil then
			return nil, "unknown"
		end
		if (u.output or 0) > 0 and c.output == nil then
			return nil, "unknown"
		end
		if (u.cache_read or 0) > 0 and c.cache_read == nil and c.input == nil then
			return nil, "unknown"
		end
		if short_tokens > 0 and short_rate == nil then
			return nil, "unknown"
		end
		if long_tokens > 0 and long_rate == nil then
			return nil, "unknown"
		end
		return (
			(u.input or 0) * (c.input or 0)
			+ (u.output or 0) * (c.output or 0)
			+ (u.cache_read or 0) * (c.cache_read or (c.input or 0) * 0.1)
			+ short_tokens * (short_rate or 0)
			+ long_tokens * (long_rate or 0)
		)
			/ 1e6
			* service_tier_scale(model, u.service_tier),
			"estimated"
	end

	--- Cost of a totals table (`requests`, `subscription_requests`, `cost`, `cost_unknown`) as
	--- text: "$0.1234", "subscription, not billed", or both when mixed.
	function M.cost_text(t, fmt)
		fmt = fmt or "$%.4f"
		local subscription = t.subscription_requests
		if subscription > 0 and t.requests == subscription then
			return "subscription, not billed"
		end
		local s = (t.cost_unknown and t.cost == 0) and "unknown" or fmt:format(t.cost)
		if t.cost_unknown and t.cost > 0 then
			s = s .. " (incomplete)"
		end
		if subscription > 0 then
			s = s .. (" (+%d subscription request%s, not billed)"):format(subscription, subscription == 1 and "" or "s")
		end
		return s
	end

	--- The `descendants` part of the usage totals on one line, for `/usage` and `/status`:
	--- "3 runs · 41 requests · 120.3k tokens · $0.1830".
	function M.descendants_text(d)
		return ("%d run%s · %d request%s · %s tokens · %s"):format(
			d.runs,
			d.runs == 1 and "" or "s",
			d.requests,
			d.requests == 1 and "" or "s",
			M.format_token_count(d.input + d.output + d.cache_read + d.cache_write),
			M.cost_text(d)
		)
	end

	--- Provider-reported billed cost from OpenRouter `usage` accounting.
	--- Returns nil when accounting is absent or incomplete so callers fall back to catalog pricing.
	function M.openrouter_cost(u)
		if type(u) ~= "table" or not valid_cost(u.cost) then
			return nil
		end
		if u.is_byok == false then
			return u.cost
		end
		if u.is_byok == true then
			local d = u.cost_details
			if type(d) ~= "table" then
				return nil
			end
			local upstream = d.upstream_inference_cost
			if upstream == nil or upstream == mare.json.null then
				if
					not valid_cost(d.upstream_inference_prompt_cost)
					or not valid_cost(d.upstream_inference_completions_cost)
				then
					return nil
				end
				upstream = d.upstream_inference_prompt_cost + d.upstream_inference_completions_cost
			end
			if not valid_cost(upstream) then
				return nil
			end
			return u.cost + upstream
		end
		return nil
	end

	--- Derive a model's image capability (`true`, `false`, or `nil` when unknown) from
	--- `m.input` (a non-empty list yields `true` iff `"image"` is present and `false`
	--- otherwise). Detached read-only descriptors without `input` fall back to boolean
	--- `m.images`. Empty or absent `input` keeps `nil` (unknown).
	function M.model_images(m)
		if type(m) ~= "table" then
			return nil
		end
		local mods = type(m.input) == "table" and m.input or nil
		if type(mods) == "table" and #mods > 0 then
			for _, v in ipairs(mods) do
				if v == "image" then
					return true
				end
			end
			return false
		end
		if type(m.images) == "boolean" then
			return m.images
		end
		return nil
	end

	local CACHE_RETENTION_TIERS = { none = true, short = true, long = true }

	--- Validate a cache_retention value ("none" | "short" | "long").
	function M.validate_cache_retention(val, source)
		if val == nil then
			return nil
		end
		if type(val) == "string" and CACHE_RETENTION_TIERS[val] then
			return val
		end
		local prefix = source and (tostring(source) .. ": ") or ""
		error({
			message = prefix .. "invalid cache_retention: " .. tostring(val) .. " (expected none, short, or long)",
			kind = "invalid",
			retryable = false,
		}, 0)
	end

	--- Resolve a boolean/string capability flag across model -> provider -> route -> plugin -> default.
	--- Explicit `false` is preserved and never skipped.
	function M.resolve_cache_cap(key, default_val, model, prov_cfg, route_cfg, plugin_cfg)
		local layers = { model, prov_cfg, route_cfg, plugin_cfg }
		for i = 1, 4 do
			local t = layers[i]
			if type(t) == "table" and t[key] ~= nil then
				return t[key]
			end
		end
		return default_val
	end

	--- Emit a caller-visible warning when a requested cache_retention tier cannot be guaranteed.
	function M.warn_cache_limitation(ctx, msg)
		mare.log("warn", msg)
		if mare and mare.ui and mare.ui.notify then
			pcall(mare.ui.notify, msg, "warning")
		end
	end

	--- Resolve effective prompt cache retention ("none" | "short" | "long"), read_only flag,
	--- supports_long flag, and resolution source across request, model, provider, route/endpoint,
	--- plugin, and global layers.
	function M.resolve_cache_retention(req, model, prov_cfg, plugin_cfg, route_cfg, global_cfg)
		local read_only = type(req) == "table" and req.cache == "read"
		if type(req) == "table" and req.cache == false then
			return "none", false, false, nil
		end
		local tier, source
		local global_retention
		if type(global_cfg) == "table" then
			global_retention = global_cfg.cache_retention
		else
			global_retention = mare and mare.config and mare.config.cache_retention
		end
		local candidates = {
			{ "request", type(req) == "table" and M.validate_cache_retention(req.cache_retention, "request") or nil },
			{ "model", type(model) == "table" and M.validate_cache_retention(model.cache_retention, "model") or nil },
			{
				"provider",
				type(prov_cfg) == "table" and M.validate_cache_retention(prov_cfg.cache_retention, "provider") or nil,
			},
			{
				"route",
				type(route_cfg) == "table" and M.validate_cache_retention(route_cfg.cache_retention, "route") or nil,
			},
			{
				"plugin",
				type(plugin_cfg) == "table" and M.validate_cache_retention(plugin_cfg.cache_retention, "plugin") or nil,
			},
			{ "config", M.validate_cache_retention(global_retention, "config") },
		}
		for i = 1, #candidates do
			if candidates[i][2] ~= nil then
				source, tier = candidates[i][1], candidates[i][2]
				break
			end
		end
		if tier == nil then
			tier, source = "short", "default"
		end
		local supports_long =
			M.resolve_cache_cap("supports_long_cache_retention", true, model, prov_cfg, route_cfg, plugin_cfg)
		return tier, read_only, supports_long == true, source
	end

	--- Build an Anthropic cache_control marker table (or nil when caching is disabled / read-only).
	function M.anthropic_cache_control(retention, supports_long, read_only)
		if read_only or retention == "none" then
			return nil
		end
		if retention == "long" and supports_long then
			return { type = "ephemeral", ttl = "1h" }
		end
		return { type = "ephemeral" }
	end

	--- True when a provider usage table reports at least one non-zero token count.
	function M.has_usage_counts(u)
		if type(u) ~= "table" then
			return false
		end
		local input = tonumber(u.input) or 0
		local output = tonumber(u.output) or 0
		local cache_read = tonumber(u.cache_read) or 0
		local cache_write = tonumber(u.cache_write) or 0
		return (input + output + cache_read + cache_write) > 0
	end

	--- True when the last assistant message's provider-reported usage on `path`/`entries` is
	--- stale (predates the latest compaction on the branch, a projection/prune of its active
	--- context, or an in-memory compaction during load).
	function M.path_usage_stale(path, entries, compacted)
		if compacted then
			return true
		end
		if type(path) ~= "table" or #path == 0 then
			return false
		end
		local cmp_idx, bs_idx, ast_idx
		for i = #path, 1, -1 do
			local e = path[i]
			if not cmp_idx and e.type == "compaction" then
				cmp_idx = i
			elseif not bs_idx and e.type == "branch_summary" then
				bs_idx = i
			elseif
				not ast_idx
				and e.type == "message"
				and e.message
				and e.message.role == "assistant"
				and M.has_usage_counts(e.message.usage)
			then
				ast_idx = i
			end
			if cmp_idx and ast_idx then
				break
			end
		end
		if cmp_idx and (not ast_idx or ast_idx < cmp_idx) then
			return true
		end
		if bs_idx and (not ast_idx or ast_idx < bs_idx) then
			return true
		end
		if not ast_idx then
			return false
		end
		local start_idx = 1
		if cmp_idx then
			local first_kept = path[cmp_idx].first_kept_entry_id
			start_idx = cmp_idx + 1
			if first_kept then
				for j = 1, cmp_idx do
					if path[j].entry_id == first_kept then
						start_idx = j
						break
					end
				end
			end
		end
		local active_ids = {}
		for j = start_idx, #path do
			if path[j].entry_id then
				active_ids[path[j].entry_id] = true
			end
		end
		local last_ast_id = path[ast_idx].entry_id
		if type(entries) ~= "table" then
			return false
		end
		for i = #entries, 1, -1 do
			local e = entries[i]
			if last_ast_id and e.entry_id == last_ast_id then
				return false
			end
			if e.type == "prune" and type(e.target_entry_ids) == "table" then
				for id in pairs(e.target_entry_ids) do
					if active_ids[id] then
						return true
					end
				end
			end
		end
		return false
	end

	--- Local token estimate of one message (remote/opaque items count as their serialized form).
	function M.message_tokens(m)
		if type(m.remote) == "table" and type(m.remote.items) == "table" then
			return mare.text.tokens(m.remote.items)
		end
		return mare.text.tokens(m.content or {})
	end

	--- Local token estimate of a message list: the fallback context size when provider usage is
	--- unknown or stale (e.g. resumed after a compaction/prune with no compact plugin loaded).
	function M.estimate_messages(msgs)
		local n = 0
		for _, m in ipairs(msgs or {}) do
			n = n + M.message_tokens(m)
		end
		return n
	end

	--- True when the last assistant message's provider-reported usage in a loaded session is
	--- stale (predates the latest compaction on the branch, a projection/prune of its active
	--- context, or an in-memory compaction during load). Prefers precomputed `ev.usage_stale`
	--- when present so partially-loaded sessions are not expanded on `session/loaded`.
	function M.session_usage_stale(session, ev)
		if ev and ev.compacted then
			return true
		end
		if ev and type(ev.usage_stale) == "boolean" then
			return ev.usage_stale
		end
		if not session or not session.path_to or not session.entries then
			return false
		end
		local ok_p, path = pcall(session.path_to, session)
		if not ok_p or type(path) ~= "table" or #path == 0 then
			return false
		end
		local ok_e, entries = pcall(session.entries, session)
		if not ok_e then
			return false
		end
		return M.path_usage_stale(path, entries, false)
	end

	--- Authoritative single-window input token count for `stop` silent context-overflow checks.
	--- Prefers provider-reported per-iteration window occupancy over cumulative billed totals.
	function M.usage_window_input(u)
		if type(u) ~= "table" then
			return 0
		end
		return tonumber(u.max_iteration_input)
			or tonumber(u.window_input)
			or tonumber(u.context_input)
			or ((tonumber(u.input) or 0) + (tonumber(u.cache_read) or 0))
	end

	--- Authoritative single-window (input, output) pair for `length` silent context-overflow checks.
	--- Both values always come from the same window (final iteration when per-iteration measurements
	--- are present, never mixing max-iteration input with final-iteration output and never treating
	--- cumulative multi-iteration output as final-iteration output).
	function M.usage_length_window(u)
		if type(u) ~= "table" then
			return 0, nil
		end
		if type(u.window_input) == "number" or type(u.context_input) == "number" then
			local inp = tonumber(u.window_input) or tonumber(u.context_input) or 0
			local out = tonumber(u.context_output)
			if out == nil and tonumber(u.output) == 0 then
				out = 0
			end
			return inp, out
		end
		return (tonumber(u.input) or 0) + (tonumber(u.cache_read) or 0), tonumber(u.output) or 0
	end

	--- Authoritative final-window context occupancy (`context_tokens`, or `context_input + context_output`,
	--- falling back to total input + cache + output only when no per-iteration breakdown was reported).
	function M.usage_context_tokens(u)
		if type(u) ~= "table" then
			return 0
		end
		if type(u.context_tokens) == "number" then
			return u.context_tokens
		end
		if type(u.context_input) == "number" then
			return u.context_input + (type(u.context_output) == "number" and u.context_output or 0)
		end
		return (tonumber(u.input) or 0)
			+ (tonumber(u.cache_read) or 0)
			+ (tonumber(u.cache_write) or 0)
			+ (tonumber(u.output) or 0)
	end

	--- Resolve `(used_tokens, is_estimated)` for user-visible context gauges from
	--- `compact:measure({ basis = true })` as the single source of truth, falling back to
	--- `usage:context_tokens()` only when `compact` is unavailable.
	function M.context_display_usage(ctx, usage_service, compact_service)
		local compact_svc = compact_service or (ctx and ctx:get("compact"))
		if compact_svc and compact_svc.measure then
			local ok_b, basis = pcall(compact_svc.measure, compact_svc, { basis = true })
			if ok_b and type(basis) == "table" and type(basis.tokens) == "number" then
				return basis.tokens, basis.estimated ~= false, compact_svc
			end
		end
		local used = usage_service and usage_service:context_tokens() or 0
		return used, false, compact_svc
	end
end
