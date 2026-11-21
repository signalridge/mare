---@meta _
-- Service contract for `baseline` (SPEC §5.8.3 / M4-3).
local S = ...
local object, string = S.object, S.string
return {
	["baseline"] = {
		doc = "Paged baseline reads for session state recovery.",
		errors = {
			unknown_part = { doc = "the baseline has no part with that name" },
			item_too_large = {
				doc = "one baseline item exceeds the page limit; request a new baseline after reducing its size",
			},
		},
		methods = {
			read = {
				doc = 'Read one page of a baseline part (`entries`, `active_items`, ...), or `{ status = "stale" }` when expired, superseded, or from another session epoch.',
				expose = "remote",
				access = "peer",
				scope = "host",
				errors = { "unknown_part", "item_too_large" },
				params = object({
					baseline_id = string,
					part = string,
					cursor = string,
				}, { "baseline_id", "part" }),
				order = { "baseline_id", "part", "cursor" },
				result = {
					type = "object",
					oneOf = {
						object({
							data = { type = "array" },
							next_cursor = string,
						}, { "data" }),
						object({
							status = { type = "string", enum = { "stale" } },
						}, { "status" }),
					},
				},
			},
		},
	},
}
