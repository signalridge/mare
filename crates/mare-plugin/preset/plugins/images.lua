-- images: where pictures are shown in the transcript (SPEC §6.5.1). The core primitive
-- `mare.ui.image` picks the terminal's protocol (Kitty / iTerm2 / sixel) or a text placeholder;
-- this plugin decides *where*: images the user pasted, images the read tool returned and images
-- in other tools' results. On a terminal without an image protocol nothing extra is added (the
-- transcript already says "[image]").
--
-- Two layers (SPEC §3.2.1): this file holds the config and the hooks; the drawing
-- (lua/images/render.lua) loads on the first image.

return {
	name = "images",
	provide = { "images" },
	-- a native Cordis plugin (CK-3, §14)
	cordis = true,
	desc = "show pasted images and images from read / tool results inline (SPEC §6.5.1)",
	config_schema = {
		user = { type = "boolean", default = true, desc = "Show images pasted / attached to a prompt." },
		read = { type = "boolean", default = true, desc = "Show images returned by the read tool." },
		tools = { type = "boolean", default = true, desc = "Show images in other tools' results." },
		max_rows = { type = "integer", default = 12, desc = "Tallest an image may be drawn, in cells." },
		max_cols = { type = "integer", default = 60, desc = "Widest an image may be drawn, in cells." },
	},
	apply = function(ctx, cfg)
		-- only a TUI with an image protocol draws anything: headless output never loads the
		-- renderer
		local function enabled()
			if mare.mode ~= "tui" or not mare.ui.connected() then
				return false
			end
			local caps = mare.ui.caps and mare.ui.caps() or {}
			return caps.images ~= nil and caps.images ~= "none"
		end

		-- drawing loads lua/images/render.lua, on the first content that carries an image
		local render
		local function show(content, indent)
			if not enabled() then
				return
			end
			for _, b in ipairs(content or {}) do
				if type(b) == "table" and b.type == "image" and b.data then
					render = render or require("images.render")(cfg)
					return render(content, indent)
				end
			end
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

		-- a mare.Service (SPEC 3.2, CK-3)
		require("mare_lib").service(ctx, "images", {
			--- show(content): render the image blocks of a message/result content list
			show = function(_, _, content)
				show(content)
			end,
		})
	end,
}
