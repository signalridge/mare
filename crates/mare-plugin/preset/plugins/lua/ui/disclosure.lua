-- ui.disclosure: what activating a transcript block does; part of the `ui` plugin. The core
-- hit-tests a click and keeps each block's state; a plugin can listen to `ui/block-activate` too,
-- for its own block kinds or for more rows than the header.
return function(D)
	local ctx, U = D.ctx, D.U

	ctx:on("ui/block-activate", function(ev)
		-- the header row opens and closes; a click further down is reading or selecting
		if ev.expandable and (ev.row == 0 or ev.source == "key") then
			U.set_expanded(ev.block_id, not ev.expanded)
		end
	end)
end
