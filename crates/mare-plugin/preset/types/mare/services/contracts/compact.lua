---@meta _
-- The `compact` service contract. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, string, boolean, integer = S.object, S.string, S.boolean, S.integer
local run_result = object({
	status = {
		type = "string",
		enum = { "compacted", "nothing_to_compact", "unchanged", "summarized" },
	},
	tokens_before = integer,
	tokens_after = integer,
	summary = string,
	dropped = integer,
}, { "status", "tokens_before", "tokens_after" })
return {
	["compact"] = {
		doc = "Context compaction: the staged pipeline, its measurement and its stages.",
		errors = {
			not_compacted = {
				doc = "compaction failed (busy, cancelled, invalid history, or a failing stage); `kind` distinguishes `cancelled` or `invalid_history` when known",
				data = object({ kind = string }),
			},
		},
		methods = {
			run = {
				doc = "Compact the session's context now (`reason`: manual by default); "
					.. "`instructions` adds a focus to the summary. Returns `{status, tokens_before, tokens_after}` "
					.. '(or `{status = "summarized", tokens_before = 0, tokens_after = 0, summary, dropped}` with `summarize_only`). '
					.. "A failure raises `compact.not_compacted`.",
				expose = "both",
				access = "peer",
				scope = "session",
				params = object({
					instructions = string,
					reason = { type = "string", enum = { "manual" } },
					summarize_only = boolean,
					messages = { type = "array", items = { type = "object", additionalProperties = true } },
				}),
				order = { "instructions", "..." },
				callbacks = { cancel = "fun(): mare.Token|nil" },
				errors = { "not_compacted" },
				result = run_result,
			},
			run_internal = {
				doc = "Internal compaction entry supporting internal turn/model-switch reasons (Lua-only).",
				expose = "lua",
				access = "primary",
				lua = {
					instructions = "string?",
					opts = '{reason?: "manual"|"auto"|"overflow"|"model_switch", cancel?: mare.Token|(fun(): mare.Token|nil), summarize_only?: boolean, messages?: table<string, any>[]}?',
				},
				order = { "instructions", "opts" },
				errors = { "not_compacted" },
				result = run_result,
			},
			register_stage = {
				doc = "Add a stage or replace a built-in one; order comes from the `stages` option. "
					.. "Withdrawn when the caller is disposed or the returned disposer is called.",
			},
			measure = {
				doc = "Current usage: the larger of the local estimate and provider-reported usage "
					.. "(or a per-source breakdown table when `{ by_source = true }`).",
				access = "peer",
			},
			abort = { doc = "Stop a running compaction.", access = "peer" },
			threshold = {
				doc = "Tokens at which auto compaction triggers for a model (default: current); nil when `auto` is off or budgets are invalid.",
				optional = true,
				access = "peer",
			},
			busy = {
				doc = "Whether compaction or a branch summary is currently running.",
				optional = true,
				access = "peer",
			},
			offload_images = {
				doc = "The offload stage on its own, for a provider's image_limit error (SPEC §5.5.1).",
				optional = true,
			},
		},
	},
}
