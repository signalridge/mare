-- profile: /profile — startup phases and per-plugin load times (SPEC §3.2.1; lazy.nvim
-- `:Lazy profile` / Neovim `--startuptime` style).
return {
	name = "profile",
	optional = { "commands" },
	apply = function(ctx)
		if not ctx.commands then
			return
		end
		ctx.commands:register("profile", {
			description = "Startup timeline and plugin load times",
			run = function()
				local rows = ctx:profile()
				local lines = {
					ui.Line({ ui.Span(("%9s %8s  %s"):format("clock", "self", "step")):hl("MareDim") }),
				}
				local plugins_total = 0
				for _, r in ipairs(rows) do
					local is_plugin = string.find(r.label, "^plugin ") ~= nil
					if is_plugin then
						plugins_total = plugins_total + r.took
					end
					local slow = (is_plugin and r.took > 5) or (not is_plugin and r.took > 30)
					lines[#lines + 1] = ui.Line({
						ui.Span(("%8.2fms "):format(r.at)):hl("MareMuted"),
						ui.Span(r.took > 0 and ("%7.2fms  "):format(r.took) or ("%9s  "):format(""))
							:hl(slow and "MareWarning" or "MareDim"),
						ui.Span(r.label):hl(is_plugin and "MareText" or "MareAccent"),
					})
				end
				lines[#lines + 1] = ui.Gap()
				lines[#lines + 1] = ui.Line({
					ui.Span(
						("plugins: %.2fms total · budgets: startup ≤ 30ms, plugin ≤ 5ms"):format(plugins_total)
					)
						:hl("MareHint"),
				})
				-- frames over 16ms (jcode TUI_SLOW_FRAME), newest first
				local slow = ui.slow_frames and ui.slow_frames() or {}
				if #slow > 0 then
					lines[#lines + 1] = ui.Gap()
					lines[#lines + 1] =
						ui.Line({ ui.Span(("slow frames (> 16ms): %d"):format(#slow)):hl("MareAccent") })
					for i = #slow, math.max(1, #slow - 19), -1 do
						local f = slow[i]
						lines[#lines + 1] = ui.Line({
							ui.Span(("%9.1fs %6.1fms  "):format(f.at_ms / 1000, f.ms)):hl("MareMuted"),
							ui.Span(f.what):hl("MareText"),
						})
					end
				end
				ui.overlay("Profile", ui.Lines(lines))
			end,
		})
	end,
}
