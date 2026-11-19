---@meta _
-- The `context` service contract. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, string = S.object, S.string
return {
	["context"] = {
		doc = "System prompt assembly: sections, suppressions and variables plugins register, plus the "
			.. "context files, skills and prompt templates it reads.",
		methods = {
			section = {
				doc = "Register a prompt section (`name`, `order`, `text`, `when`, `scope`, ...); released with the caller or returned disposer.",
				lua = { def = "mare.PromptSection" },
				order = { "def" },
				registration = true,
			},
			suppress_runtime = {
				doc = "Hide non-required runtime sections (`runtime = true`, not `required = true`) in the matching layer until released.",
				params = object({
					scope = { type = "string", enum = { "global", "user", "agent" } },
					agent = string,
				}),
				order = { "..." },
				registration = true,
			},
			remove = {
				doc = "Hide a section by name in every scope until released; sections registered under that name later stay hidden too.",
				params = object({ name = string }, { "name" }),
				order = { "name" },
				registration = true,
			},
			variable = {
				doc = "Register a `{{name}}` for interpolated sections (name: ^[a-z][a-z0-9_]*$) until released.",
				params = object({ name = string }, { "name" }),
				lua = { fn = "fun(info: {agent?: string, model?: table, scope: string}): any" },
				order = { "name", "fn" },
				registration = true,
			},
			system_prompt = {
				doc = "The assembled prompt (cached per model and agent); raises when it can't be built.",
				access = "peer",
			},
			preview = {
				doc = "Preview the assembled prompt with candidate sections and section diagnostics without modifying the registry.",
				access = "peer",
			},
			replaced = {
				doc = "Whether SYSTEM.md or the `system` option replaces the whole default prompt, else nil.",
				access = "peer",
			},
			files = { doc = "The context files read into the prompt: {path, content}.", access = "peer" },
			skills = { doc = "The skills offered to the model: {name, description, path}.", access = "peer" },
			skill_problems = {
				doc = "What the last skill scan warned about or skipped: {path, message, skipped?}.",
				access = "peer",
			},
			report = { doc = "Per-source /context report table.", access = "peer" },
			templates = {
				doc = "Prompt templates, each registered as /name unless a command with that name exists.",
				access = "peer",
			},
			expand_template = {
				doc = "Fill a template body with shell-style split arguments ($1, $@, ${1:-default}...).",
				access = "peer",
			},
			invalidate = { doc = "Drop the cached prompt; the next request assembles it again.", access = "peer" },
		},
	},
}
