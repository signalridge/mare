-- images: where pictures are shown in the transcript (SPEC §6.5.1). The core primitive
-- `mare.ui.image` picks the terminal's protocol (Kitty / iTerm2 / sixel) or a text placeholder;
-- this plugin decides *where*: images the user pasted, images the read tool returned and images
-- in other tools' results. On a terminal without an image protocol nothing extra is added (the
-- transcript already says "[image]").

return {
	name = "images",
	provide = { "images" },
	desc = "show pasted images and images from read / tool results inline (SPEC §6.5.1)",
	config = {
		-- which images to show
		user = true, -- pasted / attached to a prompt
		read = true, -- returned by the read tool
		tools = true, -- in other tools' results
		-- the largest an image may be drawn, in cells
		max_rows = 12,
		max_cols = 60,
	},
	apply = function(ctx, cfg)
		local function enabled()
			if mare.mode ~= "tui" or not mare.ui.connected() then
				return false
			end
			local caps = mare.ui.caps and mare.ui.caps() or {}
			return caps.images ~= nil and caps.images ~= "none"
		end

		local render
		local function show(content, indent)
			if not enabled() then
				return
			end
			render = render or require("images.render")(cfg)
			render(content, indent)
		end

		ctx:on("agent/message", function(ev)
			local m = ev and ev.message
			if cfg.user and m and m.role == "user" and not m.notification and not m.shell then
				show(m.content)
			end
		end)

		ctx:on("agent/tool-end", function(ev)
			local call, res = ev and ev.call, ev and ev.result
			if not (call and res) then
				return
			end
			if (call.name == "read" and cfg.read) or (call.name ~= "read" and cfg.tools) then
				show(res.content, "     ")
			end
		end)

		ctx:provide("images", {
			--- show(content): render the image blocks of a message/result content list
			show = function(_, _, content)
				show(content)
			end,
		})
	end,
}
