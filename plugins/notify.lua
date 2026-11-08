-- notify: terminal notification (OSC 9 / bell) when a turn finishes or mare waits for you.
-- By default only while the terminal is unfocused.

return {
	name = "notify",
	config = { on_done = true, on_input = true, only_unfocused = true },
	apply = function(ctx, cfg)
		if mare.mode ~= "tui" or not mare.ui.notify_os then
			return
		end
		local function send(text)
			pcall(mare.ui.notify_os, text, { only_unfocused = cfg.only_unfocused ~= false })
		end

		if cfg.on_done then
			ctx:on("agent/end", function(res)
				if res and res.error == "aborted" then
					return
				end
				send(res and res.error and ("mare: error — " .. tostring(res.error)) or "mare: done")
			end)
		end

		if cfg.on_input then
			-- wrap the replaceable UI functions: whoever asks the user something triggers a notice
			local wrapped = {}
			for _, name in ipairs({ "select", "input" }) do
				local orig = mare.ui[name]
				local function w(t, ...)
					send("mare: " .. ((type(t) == "table" and t.title) or "waiting for input"))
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
