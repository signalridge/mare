-- ui.redraw: redraw every widget and the status line, and the events that trigger it;
-- part of the `ui` plugin, installed by ui.service, which also calls the returned function.
return function(D, widgets)
	local ctx, U = D.ctx, D.U

	local function redraw_all()
		for _, d in pairs(widgets) do
			d.draw()
		end
		U.status_redraw()
	end
	ctx:on("ui/resize", redraw_all)
	ctx:on("theme/changed", redraw_all)
	ctx:on("locale/changed", redraw_all)

	return redraw_all
end
