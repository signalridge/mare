---@meta _
-- The `file_ref` service contract. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, string, boolean, list_of = S.object, S.string, S.boolean, S.list_of
local candidate = object({ path = string, is_directory = boolean }, { "path", "is_directory" })
return {
	["file_ref"] = {
		doc = "Workspace file candidates for `@` references (the index behind `@` completion).",
		methods = {
			search = {
				doc = "Fuzzy-search the session's workspace files and directories (gitignore-aware), best first. Paths are relative to the session cwd, absolute for other workspace directories, and use `/` as the separator on every platform; directories end in `/`. An empty query returns the first indexed paths.",
				expose = "both",
				access = "peer",
				scope = "session",
				params = object({
					query = string,
					limit = { type = "integer", minimum = 1, maximum = 100 },
				}, { "query" }),
				order = { "query", "..." },
				result = list_of(candidate, { truncated = boolean }),
			},
		},
	},
}
