-- statusline: model · effort · context usage · git branch · cost
return {
	name = "statusline",
	inject = { "ui", "llm" },
	optional = { "usage" },
	apply = function(ctx)
		local function git_branch()
			local dir = mare.cwd
			while dir and dir ~= "" do
				local head = mare.fs.read(dir .. "/.git/HEAD")
				if head then
					return string.match(head, "ref: refs/heads/(%S+)") or string.sub(head, 1, 7)
				end
				local gitfile = mare.fs.read(dir .. "/.git")
				if gitfile then
					local gd = string.match(gitfile, "gitdir: (%S+)")
					local h = gd and mare.fs.read(mare.fs.resolve(gd) .. "/HEAD")
					if h then
						return string.match(h, "ref: refs/heads/(%S+)") or string.sub(h, 1, 7)
					end
				end
				dir = string.match(dir, "^(.*)/[^/]*$")
			end
			return nil
		end
		local branch = git_branch()

		local function fmt_k(n)
			if n >= 1e6 then
				return ("%.1fM"):format(n / 1e6)
			end
			if n >= 1000 then
				return ("%dk"):format(math.floor(n / 1000))
			end
			return tostring(n)
		end

		ctx.ui:status("model", {
			align = "left",
			order = 0,
			render = function()
				local m = ctx.llm:current()
				if not m then
					return ui.Line({ ui.Span("no model · /login"):hl("MareWarning") })
				end
				local spans = { ui.Span(m.name or m.id):hl("MareMuted") }
				local e = ctx.llm:effort()
				if m.reasoning and e then
					spans[#spans + 1] = ui.Span(" " .. e):hl("MareDim")
				end
				return ui.Line(spans)
			end,
		})

		ctx.ui:status("context", {
			align = "left",
			order = 10,
			render = function()
				local m = ctx.llm:current()
				local used = ctx.usage and ctx.usage:context_tokens() or 0
				if not m or not m.context_window or used == 0 then
					return nil
				end
				local pct = math.floor(used * 100 / m.context_window + 0.5)
				local color = pct >= 85 and "MareError" or (pct >= 65 and "MareWarning" or "MareStatusDim")
				return ui.Line({ ui.Span(("%s/%s (%d%%)"):format(fmt_k(used), fmt_k(m.context_window), pct)):hl(color) })
			end,
		})

		ctx.ui:status("git", {
			align = "right",
			order = 0,
			render = function()
				if not branch then
					return nil
				end
				return ui.Line({ ui.Span(" " .. branch):hl("MareDim") })
			end,
		})

		ctx.ui:status("cost", {
			align = "right",
			order = 10,
			render = function()
				local t = ctx.usage and ctx.usage:totals()
				if not t or t.cost <= 0 then
					return nil
				end
				return ui.Line({ ui.Span(("$%.2f"):format(t.cost)):hl("MareDim") })
			end,
		})

		local function refresh()
			for _, id in ipairs({ "model", "context", "cost" }) do
				ctx.ui:invalidate(id)
			end
		end
		ctx:on("llm/model-changed", refresh)
		ctx:on("llm/providers-changed", refresh)
		ctx:on("usage/changed", refresh)
		ctx:on("agent/end", function()
			local b = git_branch()
			if b ~= branch then
				branch = b
				ctx.ui:invalidate("git")
			end
		end)
	end,
}
