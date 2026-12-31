-- /status: implementation of the command registered by plugins/commands.lua (the entry
-- layer); loaded on the first /status. Runs in the commands plugin's env.
-- Runtime state at a glance (`/status`): version, model,
-- session, tokens and cost, context use, permission preset, subscription quota, MCP servers and
-- every provider's login.
local T = mare.i18n.bind("commands")
local function svc(ctx, name)
	local ok, s = pcall(ctx.get, ctx, name)
	return ok and s or nil
end

local k = require("mare_lib").format_token_count

return function(ctx)
	local fmt = require("commands.fmt")
	local connected = ui.connected and ui.connected()
	local T = fmt.translator(connected)
	local m = ctx:get("llm") and ctx:get("llm"):current()
	local s = ctx:get("session") and ctx:get("session"):info() or {}
	local p = m and ctx:get("llm"):provider(m.provider)
	local usage, perms = svc(ctx, "usage"), svc(ctx, "permissions")
	local col_w = 12
	local function row(key, v, style)
		local label = key ~= "" and fmt.pad_col(key, col_w, 1) or string.rep(" ", col_w)
		return ui.Line({
			ui.Span(label):hl("MareMuted"),
			ui.Span(tostring(v or "—")):hl(style or "MareText"),
		})
	end
	local function heading(t)
		return ui.Line({ ui.Span(t):hl("MareTitle") })
	end
	local dirs = mare.workspace and table.concat(mare.workspace.dirs(), ", ") or mare.cwd
	---@type mare.Node[]
	local lines = {
		row(T("version"), "mare " .. mare.version),
		row(T("model"), m and m.ref or T("none (/login, /model)")),
		row(
			T("effort"),
			ctx:get("llm") and m and m.reasoning and ctx:get("llm"):effort()
				or (m and T("— (no reasoning effort)"))
				or nil
		),
		row(T("auth"), p and p.auth_mode and p.auth_mode() or (p and T("configured")) or nil),
		row(T("session"), (s.name and (s.name .. "  ") or "") .. (s.session_id or "")),
		row(T("file"), s.path or T("(not saved yet)")),
		row(T("directory"), dirs),
		row(T("plugins"), #ctx.kernel:plugins()),
	}
	-- plugins and config files that failed at startup, until a full /reload
	-- succeeds; the tracebacks are in /plugins and `mare doctor`
	for _, f in ipairs(mare.plugins and mare.plugins.failures() or {}) do
		lines[#lines + 1] = row(
			"",
			T("{summary} — {impact}", {
				summary = f.summary,
				impact = f.blocks and T("requests are blocked; /reload") or T("requests continue without it; /reload"),
			}),
			f.blocks and "MareError" or "MareWarning"
		)
	end
	-- every recorded problem: startup failures, handler errors (the latest per handler)
	local problems = ctx.kernel:problems()
	if #problems > 0 then
		lines[#lines + 1] = row(T("problems"), T("{n} · /plugins for details", { n = #problems }), "MareWarning")
	end
	-- permission preset; without the plugin everything runs with full access
	if perms then
		local preset = perms:preset()
		local d = perms.describe and perms:describe(preset)
		local desc = d and d.desc and (connected and mare.i18n.t("permissions", d.desc) or d.desc) or nil
		lines[#lines + 1] = row(T("permissions"), preset .. (desc and ("  — " .. desc) or ""))
	else
		lines[#lines + 1] = row(T("permissions"), T("off — no sandbox, no approvals"), "MareWarning")
	end
	-- SYSTEM.md (or `system`) replaces the whole prompt: the sandbox and untrusted-content
	-- sections are not sent
	local cx = svc(ctx, "context")
	local replaced = cx and cx.replaced and cx:replaced()
	if replaced then
		lines[#lines + 1] = row(T("prompt"), replaced, "MareWarning")
	end
	-- tokens, cost and the context window
	if usage then
		local t = usage:totals()
		lines[#lines + 1] = ui.Gap()
		lines[#lines + 1] = heading(T("Usage"))
		local reqs = t.requests == 1 and T("{n} request", { n = t.requests }) or T("{n} requests", { n = t.requests })
		lines[#lines + 1] = row(
			T("tokens"),
			T("{input} in · {output} out · {cache_read} cache read · {cache_write} cache write · {reqs}", {
				input = k(t.input),
				output = k(t.output),
				cache_read = k(t.cache_read),
				cache_write = k(t.cache_write),
				reqs = reqs,
			})
		)
		local cost_s = connected
				and fmt.cost_text(T, {
					requests = t.requests + (t.descendants and t.descendants.requests or 0),
					subscription_requests = t.subscription_requests
						+ (t.descendants and t.descendants.subscription_requests or 0),
					cost = t.cost,
					cost_unknown = t.cost_unknown,
				})
			or (usage.cost_text and usage:cost_text() or ("$%.4f"):format(t.cost))
		lines[#lines + 1] = row(T("cost"), cost_s)
		if t.descendants then
			lines[#lines + 1] = row(
				T("  subagents"),
				connected and fmt.descendants_text(T, t.descendants)
					or require("mare_lib").descendants_text(t.descendants)
			)
		end
		local used, estimated = require("mare_lib").context_display_usage(ctx, usage, svc(ctx, "compact"))
		local basis_note = estimated and T("est., incl. system/tools") or T("measured")
		local est = estimated and "~" or ""
		local window = m and m.context_window
		if window and window > 0 then
			local frac = used / window
			lines[#lines + 1] = row(
				T("context"),
				T("{gauge} {est}{used} / {window} ({pct}%, {basis}) · /context for the breakdown", {
					gauge = ui.Gauge(math.min(1, frac), 10),
					est = est,
					used = k(used),
					window = k(window),
					pct = math.floor(frac * 100 + 0.5),
					basis = basis_note,
				}),
				frac >= 0.85 and "MareWarning" or nil
			)
		else
			lines[#lines + 1] =
				row(T("context"), T("{est}{used} tokens ({basis})", { est = est, used = k(used), basis = basis_note }))
		end
		-- subscription quota windows (rate-limit headers), when a provider reported them
		local q = (connected and usage.rate_limits and fmt.quota_lines(T, usage:rate_limits()))
			or (usage.quota_lines and usage:quota_lines() or {})
		for i, l in ipairs(q) do
			lines[#lines + 1] = row(i == 1 and T("rate limits") or "", l.text, l.warning and "MareWarning" or nil)
		end
	end
	-- MCP servers: the mcp plugin's list_servers() snapshot (never connects a server, unlike a
	-- full `doctor` round over every plugin)
	local mcp = {}
	local mcp_svc = svc(ctx, "mcp")
	local mok, mst = false, nil
	if mcp_svc and mcp_svc.list_servers then
		mok, mst = pcall(mcp_svc.list_servers, mcp_svc)
	end
	if mok and type(mst) == "table" then
		for _, err in ipairs(mst.errors or {}) do
			mcp[#mcp + 1] = { name = T("config"), ok = false, detail = err }
		end
		for _, sv in ipairs(mst.data or {}) do
			local tools_s = sv.tools == 1 and T("{n} tool", { n = sv.tools }) or T("{n} tools", { n = sv.tools })
			mcp[#mcp + 1] = {
				name = sv.name,
				ok = sv.error == nil,
				detail = sv.error
					or T("{tier}, {state}, {tools}", { tier = sv.tier, state = sv.state, tools = tools_s }),
			}
		end
	end
	if #mcp > 0 then
		lines[#lines + 1] = ui.Gap()
		lines[#lines + 1] = heading("MCP")
		for _, c in ipairs(mcp) do
			lines[#lines + 1] = row(c.name, tostring(c.detail or ""), c.ok and nil or "MareWarning")
		end
	end
	-- every provider's login: method, account (masked), OAuth expiry, and sources that
	-- are set but overridden
	if ctx:get("llm") and ctx:get("llm").status_lines then
		lines[#lines + 1] = ui.Gap()
		lines[#lines + 1] = heading(T("Logins"))
		for _, l in ipairs(ctx:get("llm"):status_lines()) do
			local text = connected and fmt.translate_login_line(T, l.text) or l.text
			lines[#lines + 1] = ui.Line({
				ui.Span(text):hl(l.warning and "MareWarning" or (l.logged_in and "MareText" or "MareMuted")),
			})
		end
	end
	local node = ui.Lines(lines)
	local headless_client = (mare.mode == "rpc" or mare.mode == "acp") and not connected
	if not headless_client then
		ui.overlay(T("Status"), node)
	end
	return ui.render_text(node, 100)
end
