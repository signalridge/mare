-- usage: token + cost accounting per session; `/usage` shows a breakdown with the subscription
-- quota windows.
--
-- The totals belong to the session: a new session starts at 0; resuming one (in-process
-- /resume, `-c`, `-r`, a fork) recounts them from every assistant message in its file, so
-- nothing carries over from the session before. Requests outside the conversation (compaction
-- summaries, /btw) and conversation attempts no kept assistant message carries (retried, empty,
-- or replaced by a fallback; `detached`) are added when the llm service reports them with
-- `llm/usage` and are recorded as custom entries in the originating session, so a resume
-- recounts them too.
--
-- Subagents: every request is counted once in the session file of the agent that made it. A
-- parent also keeps a roll-up: when a child run ends, the host reads the child's `spent()` and
-- `subagent/completed` carries it here. It is added to `descendants` and to `cost`, and saved
-- as one `usage/descendant-v1` record, which a resume or a fork recounts.
return {
	name = "usage",
	inject = { "llm", "bus" },
	provide = { "usage" },
	apply = function(ctx)
		local T = mare.i18n.bind("usage")
		-- the optional session service, read on each call
		local session = require("mare_lib").follow(ctx, "session")
		local U = {
			input = 0,
			output = 0,
			cache_read = 0,
			cache_write = 0,
			cache_write_1h = 0,
			cost = 0,
			cost_unknown = false,
			requests = 0,
			-- requests billed to a subscription (ChatGPT plan): no per-token cost
			subscription_requests = 0,
			-- requests outside the conversation (compaction summaries …), included above
			side_requests = 0,
			last_context = 0,
			last_cache_read = 0, -- prompt-cache prefix of the last request (compaction prunes after it)
			-- descendants: the finished subagent runs' spend (nil until there is one). `cost` and
			-- `cost_unknown` include it; every other field is this session's own
		}
		local limits = {} -- provider -> latest rate-limit snapshot {primary, secondary, …, at}
		local unassigned = {} -- late usage is kept in memory, never attributed to a different session
		local mare_lib = require("mare_lib")
		local usage_cost = mare_lib.usage_cost

		local function warn_unsaved(detail)
			local text = "Usage was not saved and will be lost" .. (detail and (": " .. tostring(detail)) or "")
			mare.log("warn", text)
			if mare.ui.connected() then
				ui.notify(
					detail and T("Usage was not saved and will be lost: {detail}", { detail = tostring(detail) })
						or T("Usage was not saved and will be lost"),
					"warning"
				)
			end
		end

		local function new_spend()
			return {
				requests = 0,
				subscription_requests = 0,
				input = 0,
				output = 0,
				cache_read = 0,
				cache_write = 0,
				cache_write_1h = 0,
				cost = 0,
				cost_unknown = false,
			}
		end
		-- what this host added since it opened the session: requests made here and finished
		-- subagent runs, without what was recounted from the file (`spent()`)
		local opened = new_spend()

		local function zero()
			for k in pairs(U) do
				if k == "cost_unknown" then
					U[k] = false
				elseif k == "reasoning" or k == "descendants" then
					U[k] = nil
				else
					U[k] = 0
				end
			end
		end

		local TOKEN_FIELDS = { "input", "output", "cache_read", "cache_write", "cache_write_1h" }
		--- add the tokens of `u` (one request's usage, or a run's spend) to the bucket `t`
		local function add_tokens(t, u)
			for _, field in ipairs(TOKEN_FIELDS) do
				t[field] = t[field] + (u[field] or 0)
			end
			if type(u.reasoning) == "number" then
				t.reasoning = (t.reasoning or 0) + u.reasoning
			end
		end
		local function add_cost(t, cost, unknown)
			t.cost = t.cost + cost
			t.cost_unknown = t.cost_unknown or unknown
		end

		--- add one request's usage
		local function add(u, model, subscription, side)
			local cost, unknown = 0, false
			if not subscription then
				cost = usage_cost(model, u, false)
				cost, unknown = cost or 0, cost == nil
			end
			for _, t in ipairs({ U, opened }) do
				add_tokens(t, u)
				add_cost(t, cost, unknown)
				t.requests = t.requests + 1
				if subscription then
					t.subscription_requests = t.subscription_requests + 1
				end
			end
			if side then
				U.side_requests = U.side_requests + 1
			end
		end

		--- add one finished subagent run's spend, priced when its requests were made
		local function add_descendant(spend)
			local d = U.descendants or new_spend()
			U.descendants = d
			for _, t in ipairs({ d, opened }) do
				add_tokens(t, spend)
				add_cost(t, spend.cost, spend.cost_unknown)
				t.requests = t.requests + spend.requests
				t.subscription_requests = t.subscription_requests + spend.subscription_requests
			end
			d.runs = (d.runs or 0) + 1
			add_cost(U, spend.cost, spend.cost_unknown)
		end

		--- a detached copy of the totals
		local function snapshot_totals()
			local totals = table.copy(U)
			totals.descendants = U.descendants and table.copy(U.descendants) or nil
			return totals
		end

		--- append a usage record to the session, retried once
		local function save_record(kind, data)
			local function write()
				local sess = session()
				if not (sess and sess.add_record) then
					return nil, "session recorder is unavailable"
				end
				local ok, saved = pcall(sess.add_record, sess, kind, data, { persist = true })
				if not ok then
					return nil, saved
				end
				return saved ~= nil, nil
			end
			local saved, err = write()
			if not saved then
				saved, err = write()
			end
			if not saved then
				warn_unsaved(err)
			end
		end

		local function model_of(m)
			return ctx.llm:resolve((m.provider_id or "") .. "/" .. (m.model_id or "")) or ctx.llm:current()
		end

		local function context_of(u)
			return require("mare_lib").usage_context_tokens(u)
		end

		local function snapshot_limits()
			if next(limits) == nil then
				return nil
			end
			local rate = {}
			for provider, snapshot in pairs(limits) do
				rate[provider] = table.copy(snapshot)
			end
			return rate
		end

		local function emit_changed()
			local payload = snapshot_totals()
			local rate = snapshot_limits()
			if rate ~= nil then
				payload.rate_limits = rate
			end
			ctx.bus:emit("usage/changed", payload)
		end

		-- provider-only helpers stay local: the contract is the service's whole surface
		local function reset()
			zero()
			opened = new_spend()
			emit_changed()
		end

		local usage = {}
		function usage.totals(_, _)
			return U
		end
		--- usage added since this host opened the session: requests made here plus finished
		--- subagent runs. A child host lives for one run, so there it is the run's whole spend.
		function usage.spent(_, _)
			return table.copy(opened)
		end
		--- tokens occupying the context window after the last request
		function usage.context_tokens(_, _)
			return U.last_context
		end
		function usage.set_context(_, _, n, opts)
			U.last_context = n
			if not (opts and opts.notify == false) then
				emit_changed()
			end
		end
		--- rate_limits() -> { [provider] = {primary?, secondary?, credits?, limit_name?, reached?, received_at_ms} }
		function usage.rate_limits(_, _)
			return limits
		end
		--- get() -> {totals, context_tokens, rate_limits}: one detached snapshot
		function usage.get(_, _)
			return { totals = snapshot_totals(), context_tokens = U.last_context, rate_limits = snapshot_limits() or {} }
		end
		--- cost_text() -> "$0.1234", "subscription, not billed", or both when mixed; subagent runs
		--- included
		function usage.cost_text(_, _, fmt)
			local d = U.descendants
			return mare_lib.cost_text({
				requests = U.requests + (d and d.requests or 0),
				subscription_requests = U.subscription_requests + (d and d.subscription_requests or 0),
				cost = U.cost,
				cost_unknown = U.cost_unknown,
			}, fmt)
		end
		ctx:on("item/completed", function(ev)
			if ev and ev.status == "failed" and not (ev.item and ev.item.entry_id) then
				return
			end
			local m = ev and ev.item and ev.item.message
			if not m or m.role ~= "assistant" or not m.usage then
				return
			end
			local u = m.usage
			add(u, model_of(m), m.subscription)
			if mare_lib.has_usage_counts(u) then
				U.last_context = context_of(u)
				U.last_cache_read = u.context_cache_read or u.cache_read or 0
			end
			emit_changed()
		end)
		-- requests outside the conversation (llm reports them; compaction summaries, /btw) and
		-- detached conversation attempts
		ctx:on("llm/usage", function(ev)
			if type(ev) ~= "table" or type(ev.usage) ~= "table" or (ev.purpose == "agent" and not ev.detached) then
				return
			end
			local side = ev.purpose ~= "agent"
			local info = session() and session().info and session():info() or nil
			if ev.session_id and (not info or ev.session_id ~= info.session_id) then
				unassigned[#unassigned + 1] = table.copy(ev)
				warn_unsaved("the originating session is no longer active")
				return
			end
			local model = ev.model_ref and ctx.llm:resolve(ev.model_ref) or ctx.llm:current()
			add(ev.usage, model, ev.subscription, side)
			if not info or not ev.session_id then
				warn_unsaved("the originating session is unknown")
			elseif not info.ephemeral and not info.readonly then
				local model_id = type(ev.model_ref) == "string" and (ev.model_ref:match("^[^/]+/(.+)$") or ev.model_ref)
					or ""
				local data = {
					id = mare.crypto.uuid(),
					leaf_entry_id = ev.leaf_entry_id or mare.json.null,
					purpose = ev.purpose or "other",
					provider_id = ev.provider_id or "",
					model_id = model_id,
					subscription = ev.subscription == true,
					usage = ev.usage,
				}
				save_record("usage/side-v1", data)
			end
			emit_changed()
		end)
		-- a finished subagent run: the host read its whole spend (its own subagents included) from
		-- the child's `spent()`. A run whose host never started has none.
		ctx:on("subagent/completed", function(ev)
			if type(ev) ~= "table" or type(ev.spend) ~= "table" then
				return
			end
			local info = session() and session().info and session():info() or nil
			if not info or ev.parent_session_id ~= info.session_id then
				unassigned[#unassigned + 1] = table.copy(ev)
				warn_unsaved("the originating session is no longer active")
				return
			end
			add_descendant(ev.spend)
			-- a child agent reports its subagents' spend to its own parent through `spent()`
			if mare.mode ~= "child" and not info.ephemeral and not info.readonly then
				save_record("usage/descendant-v1", {
					id = mare.crypto.uuid(),
					subagent_id = ev.subagent_id,
					type = ev.type,
					run_id = ev.run_id,
					status = ev.status,
					-- where the user is when the spend lands: a fork keeps the record from here on
					leaf_entry_id = info.leaf_entry_id or mare.json.null,
					spend = ev.spend,
				})
			end
			emit_changed()
		end)
		ctx:on("llm/rate-limits", function(ev)
			if type(ev) == "table" and type(ev.limits) == "table" then
				local lib = require("mare_lib")
				local snap = table.copy(ev.limits)
				snap.received_at_ms = lib.to_epoch_ms(snap.received_at_ms) or lib.to_epoch_ms(mare.task.now())
				limits[ev.provider or "?"] = snap
				emit_changed()
			end
		end)

		--- the session's messages: every assistant message in its file (all branches: tokens
		--- spent on an abandoned branch were still spent), else the restored context
		local function session_messages(ev)
			local ok, entries = false, nil
			if session() and session().entries then
				ok, entries = pcall(session().entries, session())
			end
			if ok and type(entries) == "table" and #entries > 0 then
				local out = {}
				for _, e in ipairs(entries) do
					if e.type == "message" and e.message then
						out[#out + 1] = e.message
					end
				end
				return out
			end
			return ev.messages or {}
		end

		ctx:on("session/loaded", function(ev)
			ev = ev or {}
			-- /tree navigation stays in the same session: the totals stand, the window changes
			if not ev.navigated then
				zero()
				for _, m in ipairs(session_messages(ev)) do
					if m.role == "assistant" and type(m.usage) == "table" then
						add(m.usage, model_of(m), m.subscription)
					end
				end
				if session() and session().list_records then
					for _, side in ipairs(require("mare_lib").all_records(session(), "usage/side-v1") or {}) do
						if type(side) == "table" and type(side.usage) == "table" then
							add(side.usage, model_of(side), side.subscription, side.purpose ~= "agent")
						end
					end
					for _, run in ipairs(mare_lib.all_records(session(), "usage/descendant-v1") or {}) do
						if type(run) == "table" and type(run.spend) == "table" then
							add_descendant(run.spend)
						end
					end
				end
				opened = new_spend()
			end
			-- the context from the last assistant usage in the restored history; when that usage
			-- predates the latest compaction or projection in the session log, a local estimate of
			-- the restored messages (a context-size owner such as compact refines it afterwards)
			U.last_context, U.last_cache_read = 0, 0
			if mare_lib.session_usage_stale(session(), ev) then
				U.last_context = mare_lib.estimate_messages(ev.messages)
			else
				for i = #(ev.messages or {}), 1, -1 do
					local m = ev.messages[i]
					if m.role == "assistant" and mare_lib.has_usage_counts(m.usage) then
						U.last_context = context_of(m.usage)
						U.last_cache_read = m.usage.context_cache_read or m.usage.cache_read or 0
						break
					end
				end
			end
			emit_changed()
		end)
		ctx:on("session/new", function()
			reset()
		end)

		local function k(n)
			return n >= 1000 and ("%.1fk"):format(n / 1000) or tostring(n)
		end

		--- "5h" / "weekly" / "2d" for a window length in minutes
		local function window_name(mins)
			if not mins then
				return "window"
			end
			if mins >= 7 * 24 * 60 - 60 then
				return "weekly"
			end
			if mins >= 24 * 60 then
				return ("%dd"):format(math.floor(mins / 1440 + 0.5))
			end
			return ("%dh"):format(math.max(1, math.floor(mins / 60 + 0.5)))
		end

		local function reset_text(reset_at_ms)
			if not reset_at_ms then
				return ""
			end
			local left = (reset_at_ms - mare.task.now()) / 1000
			if left <= 0 then
				return " · resets now"
			end
			if left < 3600 then
				return (" · resets in %dm"):format(math.ceil(left / 60))
			end
			if left < 48 * 3600 then
				return (" · resets in %dh %dm"):format(math.floor(left / 3600), math.floor(left % 3600 / 60))
			end
			return (" · resets in %dd"):format(math.floor(left / 86400 + 0.5))
		end

		--- quota lines per provider (shared with /status): { {text, warning} }
		function usage.quota_lines(_, _)
			-- a JSON array even when empty (the contract's result is an array)
			local out = mare.json.array()
			local names = {}
			for p in pairs(limits) do
				names[#names + 1] = p
			end
			table.sort(names)
			for _, p in ipairs(names) do
				local l = limits[p]
				for _, key in ipairs({ "primary", "secondary" }) do
					local w = l[key]
					if w and w.used_percent then
						local used = math.floor(w.used_percent + 0.5)
						out[#out + 1] = {
							text = ("%s %s: %d%% used, %d%% left%s"):format(
								p,
								window_name(w.window_minutes),
								used,
								math.max(0, 100 - used),
								reset_text(w.reset_at_ms)
							),
							warning = w.used_percent >= 90,
							gauge = w.used_percent / 100,
						}
					end
				end
				if l.reached then
					out[#out + 1] = { text = ("%s: limit reached (%s)"):format(p, tostring(l.reached)), warning = true }
				end
				if l.credits then
					out[#out + 1] = { text = ("%s credits: %s"):format(p, tostring(l.credits)) }
				end
			end
			return out
		end
		-- provided once every method of its contract is defined
		-- a mare.Service
		require("mare_lib").service(ctx, "usage", usage)

		-- registered while the optional `commands` service is up (a child fiber on the cordis tree)
		ctx:inject({ "commands" }, function(ctx)
			local function alias(n, target)
				ctx.commands:register(n, { alias_of = target })
			end
			ctx:on("app/ready", function()
				alias("cost", "usage") -- /cost alias
			end)
			ctx.commands:register("usage", {
				acp_args = false,
				description = "Token usage, cost and subscription quota for this session",
				run = function()
					if not ui.connected() then
						return U
					end
					local function pad_col(s, col_w)
						local text = tostring(s or "")
						return text .. string.rep(" ", math.max(1, col_w - mare.text.width(text)))
					end
					local function cost_ui(t)
						local subscription = t.subscription_requests or 0
						if subscription > 0 and t.requests == subscription then
							return T("subscription, not billed")
						end
						local s = (t.cost_unknown and t.cost == 0) and T("unknown") or ("$%.4f"):format(t.cost or 0)
						if t.cost_unknown and (t.cost or 0) > 0 then
							s = s .. T(" (incomplete)")
						end
						if subscription > 0 then
							s = s
								.. (
									subscription == 1
										and T(" (+{n} subscription request, not billed)", { n = subscription })
									or T(" (+{n} subscription requests, not billed)", { n = subscription })
								)
						end
						return s
					end
					local function descendants_ui(d)
						local runs = d.runs == 1 and T("{n} run", { n = d.runs }) or T("{n} runs", { n = d.runs })
						local reqs = d.requests == 1 and T("{n} request", { n = d.requests })
							or T("{n} requests", { n = d.requests })
						local toks = T("{n} tokens", {
							n = k((d.input or 0) + (d.output or 0) + (d.cache_read or 0) + (d.cache_write or 0)),
						})
						return T("{runs} · {reqs} · {toks} · {cost}", {
							runs = runs,
							reqs = reqs,
							toks = toks,
							cost = cost_ui(d),
						})
					end
					local function window_ui(mins)
						if not mins then
							return T("window")
						end
						if mins >= 7 * 24 * 60 - 60 then
							return T("weekly")
						end
						if mins >= 24 * 60 then
							return T("{n}d", { n = math.floor(mins / 1440 + 0.5) })
						end
						return T("{n}h", { n = math.max(1, math.floor(mins / 60 + 0.5)) })
					end
					local function reset_ui(reset_at_ms)
						if not reset_at_ms then
							return ""
						end
						local left = (reset_at_ms - mare.task.now()) / 1000
						if left <= 0 then
							return T(" · resets now")
						end
						if left < 3600 then
							return T(" · resets in {m}m", { m = math.ceil(left / 60) })
						end
						if left < 48 * 3600 then
							return T(" · resets in {h}h {m}m", {
								h = math.floor(left / 3600),
								m = math.floor(left % 3600 / 60),
							})
						end
						return T(" · resets in {d}d", { d = math.floor(left / 86400 + 0.5) })
					end
					local rows = {
						{
							T("requests"),
							tostring(U.requests) .. (U.side_requests > 0 and T(
								"  ({n} outside the conversation)",
								{ n = U.side_requests }
							) or ""),
						},
						{ T("input"), k(U.input) },
						{
							T("output"),
							k(U.output) .. (U.reasoning ~= nil and T(" ({n} reasoning)", { n = k(U.reasoning) }) or ""),
						},
						{ T("cache read"), k(U.cache_read) },
						{
							T("cache write"),
							k(U.cache_write)
								.. (U.cache_write_1h > 0 and T(" ({n} 1h)", { n = k(U.cache_write_1h) }) or ""),
						},
						{
							T("cost"),
							cost_ui({
								requests = U.requests + (U.descendants and U.descendants.requests or 0),
								subscription_requests = U.subscription_requests
									+ (U.descendants and U.descendants.subscription_requests or 0),
								cost = U.cost,
								cost_unknown = U.cost_unknown,
							}),
						},
					}
					if U.descendants then
						rows[#rows + 1] = { T("  subagents"), descendants_ui(U.descendants) }
					end
					local col_w = 13
					for _, r in ipairs(rows) do
						col_w = math.max(col_w, mare.text.width(r[1]) + 1)
					end
					---@type mare.Node[]
					local lines = {}
					for _, r in ipairs(rows) do
						lines[#lines + 1] = ui.Line({
							ui.Span(pad_col(r[1], col_w)):hl("MareMuted"),
							ui.Span(tostring(r[2])),
						})
					end
					local q = {}
					local names = {}
					for p in pairs(limits) do
						names[#names + 1] = p
					end
					table.sort(names)
					for _, p in ipairs(names) do
						local l = limits[p]
						for _, key in ipairs({ "primary", "secondary" }) do
							local w = l[key]
							if w and w.used_percent then
								local used = math.floor(w.used_percent + 0.5)
								q[#q + 1] = {
									text = T("{provider} {window}: {used}% used, {left}% left{reset}", {
										provider = p,
										window = window_ui(w.window_minutes),
										used = used,
										left = math.max(0, 100 - used),
										reset = reset_ui(w.reset_at_ms),
									}),
									warning = w.used_percent >= 90,
									gauge = w.used_percent / 100,
								}
							end
						end
						if l.reached then
							q[#q + 1] = {
								text = T("{provider}: limit reached ({reason})", {
									provider = p,
									reason = tostring(l.reached),
								}),
								warning = true,
							}
						end
						if l.credits then
							q[#q + 1] = {
								text = T("{provider} credits: {credits}", {
									provider = p,
									credits = tostring(l.credits),
								}),
							}
						end
					end
					lines[#lines + 1] = ui.Gap()
					lines[#lines + 1] = ui.Line({ ui.Span(T("Quota")):hl("MareHeading") })
					if #q == 0 then
						lines[#lines + 1] = ui.Line({
							ui.Span(T("no quota reported yet (subscriptions report it with each response)"))
								:hl("MareDim"),
						})
					end
					for _, l in ipairs(q) do
						local spans = {}
						if l.gauge then
							spans[#spans + 1] = ui.Span(ui.Gauge(l.gauge, 10) .. " ")
								:hl(l.warning and "MareWarning" or "MareDim")
						end
						spans[#spans + 1] = ui.Span(l.text):hl(l.warning and "MareWarning" or "MareText")
						lines[#lines + 1] = ui.Line(spans)
					end
					ui.overlay(T("Usage"), ui.Lines(lines))
					return U
				end,
			})
		end)
	end,
}
