-- usage: token + cost accounting per session; `/usage` shows a breakdown.
return {
	name = "usage",
	inject = { "llm" },
	optional = { "commands" },
	provide = { "usage" },
	apply = function(ctx)
		local U = {
			input = 0,
			output = 0,
			cache_read = 0,
			cache_write = 0,
			cost = 0,
			requests = 0,
			last_context = 0,
			last_cache_read = 0, -- prompt-cache prefix of the last request (compaction prunes after it)
		}

		local function cost_of(model, u)
			local c = model and model.cost
			if not c then
				return 0
			end
			return (
				(u.input or 0) * (c.input or 0)
				+ (u.output or 0) * (c.output or 0)
				+ (u.cache_read or 0) * (c.cache_read or (c.input or 0) * 0.1)
				+ (u.cache_write or 0) * (c.cache_write or (c.input or 0) * 1.25)
			) / 1e6
		end

		local usage = {}
		function usage.totals(_, _)
			return U
		end
		--- tokens occupying the context window after the last request
		function usage.context_tokens(_, _)
			return U.last_context
		end
		function usage.reset(_, _)
			for k in pairs(U) do
				U[k] = 0
			end
			ctx:emit("usage/changed", U)
		end
		function usage.set_context(_, _, n)
			U.last_context = n
			ctx:emit("usage/changed", U)
		end
		usage.cost_of = function(_, _, model, u)
			return cost_of(model, u)
		end
		ctx:provide("usage", usage)

		ctx:on("agent/message", function(ev)
			local m = ev.message
			if m.role ~= "assistant" or not m.usage then
				return
			end
			local u = m.usage
			U.input = U.input + (u.input or 0)
			U.output = U.output + (u.output or 0)
			U.cache_read = U.cache_read + (u.cache_read or 0)
			U.cache_write = U.cache_write + (u.cache_write or 0)
			U.requests = U.requests + 1
			local model = ctx.llm:resolve((m.provider or "") .. "/" .. (m.model or "")) or ctx.llm:current()
			if not m.subscription then
				U.cost = U.cost + cost_of(model, u)
			end
			U.last_context = (u.input or 0) + (u.cache_read or 0) + (u.cache_write or 0) + (u.output or 0)
			U.last_cache_read = u.cache_read or 0
			ctx:emit("usage/changed", U)
		end)
		ctx:on("session/loaded", function(ev)
			-- estimate context from the last assistant usage in the restored history
			for i = #(ev.messages or {}), 1, -1 do
				local m = ev.messages[i]
				if m.role == "assistant" and m.usage then
					local u = m.usage
					U.last_context = (u.input or 0) + (u.cache_read or 0) + (u.cache_write or 0) + (u.output or 0)
					break
				end
			end
			ctx:emit("usage/changed", U)
		end)
		ctx:on("session/new", function()
			usage.reset(usage, ctx)
		end)

		if ctx.commands then
			if ctx.commands.alias then
				ctx:on("app/ready", function()
					ctx.commands:alias("cost", "usage") -- Claude Code /cost
				end)
			end
			ctx.commands:register("usage", {
				description = "Token usage and cost for this session",
				run = function()
					local function k(n)
						return n >= 1000 and ("%.1fk"):format(n / 1000) or tostring(n)
					end
					ui.overlay(
						"Usage",
						ui.Lines({
							ui.Line({ ui.Span("requests     "):hl("MareMuted"), tostring(U.requests) }),
							ui.Line({ ui.Span("input        "):hl("MareMuted"), k(U.input) }),
							ui.Line({ ui.Span("output       "):hl("MareMuted"), k(U.output) }),
							ui.Line({ ui.Span("cache read   "):hl("MareMuted"), k(U.cache_read) }),
							ui.Line({ ui.Span("cache write  "):hl("MareMuted"), k(U.cache_write) }),
							ui.Line({ ui.Span("cost         "):hl("MareMuted"), ("$%.4f"):format(U.cost) }),
						})
					)
				end,
			})
		end
	end,
}
