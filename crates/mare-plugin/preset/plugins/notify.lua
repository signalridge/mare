-- notify: terminal notification (OSC 9 / OSC 777 / kitty OSC 99, tmux & screen passthrough) when
-- mare needs you: a turn that took a while has finished, or a picker / prompt is waiting (Claude
-- Code, Kimi Code, Cursor). Quick turns don't notify; only while the terminal is unfocused;
-- repeats within `dedupe_ms` are dropped. Turn it off with mare.plugin("notify", {enabled=false}).

return {
	name = "notify",
	optional = { "status" },
	config = {
		on_done = true,
		on_input = true,
		only_unfocused = true,
		min_turn_ms = 5000,
		-- "auto" | "osc9" | "osc777" | "osc99" | "native" (desktop notification; "auto" picks it on
		-- Windows outside Windows Terminal, where OSC notifications don't show)
		protocol = "auto",
		dedupe_ms = 10000,
	},
	apply = function(ctx, cfg)
		if mare.mode ~= "tui" or not mare.ui.notify_os then
			return
		end
		local last_text, last_at = nil, -math.huge
		local function send(text)
			local now = mare.task.clock()
			if text == last_text and now - last_at < (cfg.dedupe_ms or 0) then
				return
			end
			last_text, last_at = text, now
			pcall(mare.ui.notify_os, text, { only_unfocused = cfg.only_unfocused ~= false, protocol = cfg.protocol })
		end

		if cfg.on_done then
			local started = 0
			ctx:on("agent/start", function()
				started = mare.task.clock()
			end)
			ctx:on("agent/end", function(res)
				if res and res.error == "aborted" then
					return
				end
				if mare.task.clock() - started < (cfg.min_turn_ms or 0) and not (res and res.error) then
					return
				end
				send(res and res.error and ("error — " .. tostring(res.error)) or "done")
			end)
		end

		if cfg.on_input and ctx.status then
			-- the unified state (SPEC §5.10) knows every wait: pickers, prompts, approvals, sudo
			ctx:on("status/changed", function(s)
				if s.state == "blocked" then
					send((s.message ~= "" and s.message) or "waiting for input")
				end
			end)
		elseif cfg.on_input then
			-- wrap the replaceable UI functions: whoever asks the user something triggers a notice
			local wrapped = {}
			for _, name in ipairs({ "select", "input" }) do
				local orig = mare.ui[name]
				local function w(t, ...)
					send((type(t) == "table" and t.title) or "waiting for input")
					return orig(t, ...)
				end
				wrapped[name] = { orig = orig, w = w }
				mare.ui[name] = w
			end
			ctx:on_dispose(function()
				for name, x in pairs(wrapped) do
					if mare.ui[name] == x.w then
						mare.ui[name] = x.orig
					end
				end
			end)
		end
	end,
}
