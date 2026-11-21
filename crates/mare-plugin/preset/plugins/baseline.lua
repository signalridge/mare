-- baseline: built-in remote service for paged session baseline recovery (SPEC §5.8.3).
-- Holds no state of its own; delegates paging and lifecycle enforcement to the host's kernel
-- baseline registry via host_internal (so every connection only sees its own baselines).
return {
	name = "baseline",
	tags = { "minimal" },
	inject = { "host_internal" },
	provide = { "baseline" },
	apply = function(ctx)
		local baseline = {}

		function baseline.read(_, _, baseline_id, part, cursor)
			return ctx.host_internal:baseline_read(baseline_id, part, cursor, function(page)
				mare.contracts.validate("baseline", "read", page)
			end)
		end

		require("mare_lib").service(ctx, "baseline", baseline)
	end,
}
