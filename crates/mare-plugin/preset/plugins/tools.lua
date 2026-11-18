-- tools: registry (validation, execution, timeout, result truncation) + read/write/edit/bash.
-- Edit tool per model (SPEC §5.4): edit_mode = "auto" | "apply_patch" | "replace".
--
-- Tool definition:
--   { description=, parameters=<JSON schema>, execute=function(args, tctx) -> result,
--     (tctx = { cancel, update, cwd, call_id, idempotency_key })
--     summary=function(args) -> "Read(src/main.rs)" , render=function(args, result, expanded) -> node,
--     enabled=function(model, mode) -> bool }
-- result = { content=string|blocks, is_error=bool, details=table, display=node }

local MAX_LINES = 2000
local MAX_BYTES = 50 * 1024

return {
	name = "tools",
	-- in the minimal plugin set (`plugins.preset = "minimal"`, SPEC §5.8.2)
	tags = { "minimal" },
	-- config functions this plugin offers to init.lua (installed by the core before init.lua runs)
	config_api = {
		--- mare.tool.command { name, description, command = {..., "{param}"}, params }
		["tool.command"] = function(C, def)
			C.tool_commands = C.tool_commands or {}
			table.insert(C.tool_commands, def)
		end,
		--- mare.tools.disable { "ls", ... }
		["tools.disable"] = function(C, names)
			C.tools_disabled = C.tools_disabled or {}
			for _, n in ipairs(names) do
				table.insert(C.tools_disabled, n)
			end
		end,
	},
	provide = { "tools" },
	inject = { "bus", "policy", "task", "kernel" },
	config_schema = {
		search_results = { type = "integer", default = 5, desc = "Default result count of tool_search." },
		edit_mode = {
			type = "enum",
			choices = { "auto", "apply_patch", "replace" },
			default = "auto",
			desc = 'Edit tool: "auto" (apply_patch for GPT models, replace otherwise), "apply_patch" or "replace".',
		},
		-- read before edit (SPEC §5.4, after dsh fs-observation-policy): edit / apply_patch /
		-- overwriting write need a read of the file in this session, and refuse if it changed since
		read_before_edit = {
			type = "boolean",
			default = true,
			desc = "Require a read of a file in this session before editing or overwriting it.",
		},
		timeout_ms = { type = "integer", default = 600000, desc = "Generic per-tool timeout." },
		bash_timeout_ms = { type = "integer", default = 120000, desc = "Default bash timeout." },
		bash_max_timeout_ms = { type = "integer", default = 600000, desc = "Largest bash timeout a call may ask for." },
		bash_read_bytes = {
			type = "integer",
			default = 4 * 1024 * 1024,
			desc = "Most output a finished command returns from its job buffer.",
		},
		max_lines = { type = "integer", default = MAX_LINES, desc = "Tool output truncation: lines (pi defaults)." },
		max_bytes = { type = "integer", default = MAX_BYTES, desc = "Tool output truncation: bytes." },
		max_line_chars = {
			type = "integer",
			default = 500,
			desc = "Search output: per-line cap (pi GREP_MAX_LINE_LENGTH).",
		},
		read_max_line_bytes = {
			type = "integer",
			default = 2000,
			desc = "Read: lines longer than this are cut on a UTF-8 boundary (dsh tool-fs readMaxLineLength).",
		},
		image_max_dim = { type = "integer", default = 2000, desc = "Images read by `read` are downscaled to fit." },
		-- files at or above this size are read by streaming the requested window (dsh tool-fs
		-- readStreamMinSize); edit / apply_patch refuse larger files (dsh FS_TOO_LARGE)
		read_stream_min_bytes = {
			type = "integer",
			default = 10 * 1024 * 1024,
			desc = "Files at or above this size are read by streaming the requested window.",
		},
		edit_max_bytes = {
			type = "integer",
			default = 10 * 1024 * 1024,
			desc = "Largest file edit / apply_patch accept.",
		},
		-- the persistent shell keeps at most this much of one command's output in memory; the
		-- rest goes to a spill file (dsh tool-bash-persistent caps its buffer)
		shell_buffer_bytes = {
			type = "integer",
			default = 1024 * 1024,
			desc = "Output of one command the persistent shell keeps in memory.",
		},
		ls_limit = { type = "integer", default = 500, desc = "Default `ls` entry limit." },
		live_tail_bytes = { type = "integer", default = 4096, desc = "Running-command output shown in the UI." },
		update_interval_ms = { type = "integer", default = 150, desc = "UI update throttle for running commands." },
		cancel_grace_ms = {
			type = "integer",
			default = 2000,
			desc = "After cancellation, how long a tool may take to stop by itself.",
		},
		shell = {
			type = "string",
			desc = "Path of the shell; default $SHELL (bash/zsh) or bash; Windows: Git Bash (SPEC §2.2).",
		},
		-- Windows: also offer a `powershell` tool (pwsh, else Windows PowerShell). "replace" swaps it
		-- in for the model-facing bash tool (`!cmd` keeps using bash)
		powershell = {
			type = { "string", "boolean" },
			default = "auto",
			desc = 'PowerShell tool: "auto" (on Windows), true, false or "replace".',
		},
		prelude = {
			type = { "string", "table" },
			desc = "String or list run before every shell command (bash tool, `!cmd`), e.g. 'eval \"$(mise env -s bash)\"'.",
		},
		-- environment for spawned commands (SPEC §3.6 part two.6, dsh scrubbedParentEnv): the parent
		-- environment minus /KEY|PASSWORD|SECRET|TOKEN/i and MARE_* names. include: names to keep
		-- anyway (e.g. "GH_TOKEN"); exclude: more names to drop; set: name -> value added after
		env = {
			type = "object",
			desc = "Environment of spawned commands.",
			fields = {
				include = {
					type = "list",
					items = { type = "string" },
					default = {},
					desc = "Names to keep despite the scrubbing.",
				},
				exclude = { type = "list", items = { type = "string" }, default = {}, desc = "More names to drop." },
				set = { type = "map", default = {}, desc = "Name to value, added after scrubbing." },
			},
		},
		-- bash runs in one persistent shell per agent (SPEC §8.1 part three, dsh
		-- shell/tool-bash-persistent): cwd, exported variables and functions carry over; "fresh":
		-- a new shell for every call, starting in the session directory
		shell_session = {
			type = "string",
			default = "persistent",
			desc = '"persistent" (one shell per agent) or "fresh" (a new shell per call).',
		},
		-- a command silent this long is returned as "still running" (moved to a background job,
		-- Codex unified_exec yield; jcode stall hint, once per silence); 0 = only the timeout
		stall_ms = {
			type = "integer",
			default = 30000,
			desc = 'A command silent this long is returned as "still running"; 0 = only the timeout.',
		},
	},
	apply = function(ctx, cfg)
		MAX_LINES, MAX_BYTES = cfg.max_lines, cfg.max_bytes
		-- structural submodules (plugins/lua/tools/), loaded here in dependency order
		-- mare.Ctx still types `policy` as the transition layer's method
		local D = {
			ctx = ctx,
			cfg = cfg,
			policy = ctx.policy --[[@as mare.PolicyService]],
		}
		-- services this plugin reads when they are up (ck2-interface §14.4): D.svc.<name> or nil
		D.svc = require("mare_lib").followers(ctx, { "llm", "session", "permissions", "approvals", "agent", "jobs" })
		D.registry = require("tools.registry")(D)
		D.approval = require("tools.approval")(D)
		D.results = require("tools.results")(D)
		D.pipeline = require("tools.pipeline")(D)
		D.nested = require("tools.nested")(D)
		require("tools.executors")(D)
		require("tools.search")(D)
		D.file_guard = require("tools.file_guard")(D)
		D.file_tools = require("tools.file_tools")(D)
		D.shell_env = require("tools.shell_env")(D)
		D.bash_output = require("tools.bash_output")(D)
		D.bash_run = require("tools.bash_run")(D)
		require("tools.shell_tools")(D)
		D.file_tools.register_ls()
		require("tools.command_tools")(D)
		local tools = D.registry.tools
		-- a tool's `enabled` may read a query backend (session-search: query:supports): one coming
		-- or going changes what the next request declares, which the agent caches per generation
		ctx:on("query/changed", function()
			tools.invalidate(tools, ctx)
		end)

		-- a mare.Service (SPEC 3.2, CK-3): methods receive the traced caller ctx
		require("mare_lib").service(ctx, "tools", tools)
		require("tools.prompt")(D)
	end,
}
