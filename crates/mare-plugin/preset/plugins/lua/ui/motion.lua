-- ui.motion: effective reduce_motion — the explicit option when set, otherwise what the OS reports.
local M = {}

function M.effective(o, caps)
	if o and o.reduce_motion ~= nil then
		return o.reduce_motion == true
	end
	caps = caps or {}
	return caps.screen_reader == true or caps.prefers_reduced_motion == true
end

-- caps arrive after the first frame (and again when the OS accessibility answer comes in)
function M.attach(ctx, U)
	ctx:on("ui/caps-changed", function(caps)
		U.flag("reduce_motion", M.effective(mare.o or mare.config, caps))
	end)
end

return M
