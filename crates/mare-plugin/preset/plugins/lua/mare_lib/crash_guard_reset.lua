local function notify_reset(reset_path)
	if not reset_path then
		return
	end
	local note = ("crash guard state was corrupt and reset (backup: %s); crash counts were cleared"):format(
		tostring(reset_path)
	)
	mare.log("warn", note)
	if mare.ui and mare.ui.notify then
		mare.ui.notify(note, "warning")
	end
end

return notify_reset
