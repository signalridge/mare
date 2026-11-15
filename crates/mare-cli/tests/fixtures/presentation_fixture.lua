local normal_png =
	"iVBORw0KGgoAAAANSUhEUgAAACAAAAAQCAYAAAB3AH1ZAAAAJElEQVR4nGOQ23Lp/0BihlEHjDpg1AGjDhh1wKgDRh0w0A4AALXQRkwBCanJAAAAAElFTkSuQmCC"
local variant_png =
	"iVBORw0KGgoAAAANSUhEUgAAABAAAAAgCAYAAAAbifjMAAAAIklEQVR4nGM4IWf0nxLMMGrAqAGjBowaMGrAqAGjBgw3AwAt1S49BXKV0AAAAABJRU5ErkJggg=="

return {
	name = "presentation-fixture",
	inject = { "ui", "session" },
	apply = function(ctx)
		ctx:on("agent/end", function()
			local p = mare.env("PRESENTATION_SESSION_REPORT")
			if p then
				mare.fs.write(p, mare.json.encode(ctx.session:info()))
			end
		end)
		local slow_done_tx, slow_done_rx = mare.task.channel()
		ctx.ui:markdown_presenter("drawing", {
			render = function(r)
				if r.source:find("rpc-cancel", 1, true) then
					r.cancel:wait()
					slow_done_tx:send(true)
				elseif r.source:find("slow-cancel", 1, true) then
					r.cancel:wait()
				elseif r.source:find("fence", 1, true) then
					slow_done_rx:recv()
				elseif r.source:find("slow", 1, true) then
					mare.task.sleep(200)
				end
				local b64 = r.source:find("cancel", 1, true) and variant_png or normal_png
				return mare.ui.Lines({
					mare.ui.Code("viewport:" .. r.width, "text"),
					mare.ui.image({
						bytes = mare.crypto.base64_decode(b64),
						max_rows = 8,
						max_cols = 40,
					}),
				})
			end,
		})
	end,
}
