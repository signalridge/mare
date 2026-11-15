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
	optional = { "llm" },
	config_types = { shell = "string", prelude = { "string", "table" }, powershell = { "string", "boolean" } },
	config = {
		edit_mode = "auto", -- "auto" (apply_patch for GPT models, replace otherwise) | "apply_patch" | "replace"
		-- read before edit (SPEC §5.4, after dsh fs-observation-policy): edit / apply_patch /
		-- overwriting write need a read of the file in this session, and refuse if it changed since
		read_before_edit = true,
		timeout_ms = 600000, -- generic per-tool timeout
		bash_timeout_ms = 120000,
		bash_max_timeout_ms = 600000,
		bash_read_bytes = 4 * 1024 * 1024, -- most output a finished command returns from its job buffer
		max_lines = MAX_LINES, -- tool output truncation (pi defaults)
		max_bytes = MAX_BYTES,
		max_line_chars = 500, -- search output: per-line cap (pi GREP_MAX_LINE_LENGTH)
		-- read: lines longer than this are cut on a UTF-8 boundary (dsh tool-fs readMaxLineLength 2000)
		read_max_line_bytes = 2000,
		image_max_dim = 2000, -- images read by `read` are downscaled to fit
		-- files at or above this size are read by streaming the requested window (dsh tool-fs
		-- readStreamMinSize); edit / apply_patch refuse larger files (dsh FS_TOO_LARGE)
		read_stream_min_bytes = 10 * 1024 * 1024,
		edit_max_bytes = 10 * 1024 * 1024,
		-- the persistent shell keeps at most this much of one command's output in memory; the
		-- rest goes to a spill file (dsh tool-bash-persistent caps its buffer)
		shell_buffer_bytes = 1024 * 1024,
		ls_limit = 500, -- default `ls` entry limit
		live_tail_bytes = 4096, -- running-command output shown in the UI
		update_interval_ms = 150, -- UI update throttle for running commands
		cancel_grace_ms = 2000, -- after cancellation, how long a tool may take to stop by itself
		shell = nil, -- path of the shell; default: $SHELL (bash/zsh) or bash; Windows: Git Bash (SPEC §2.2)
		-- Windows: also offer a `powershell` tool (pwsh, else Windows PowerShell). "replace" swaps it
		-- in for the model-facing bash tool (`!cmd` keeps using bash)
		powershell = "auto", -- "auto" (on Windows) | true | false | "replace"
		prelude = nil, -- string or list run before every shell command (bash tool, `!cmd`), e.g. 'eval "$(mise env -s bash)"'
		-- environment for spawned commands (SPEC §3.6 part two.6, dsh scrubbedParentEnv): the parent
		-- environment minus /KEY|PASSWORD|SECRET|TOKEN/i and MARE_* names. include: names to keep
		-- anyway (e.g. "GH_TOKEN"); exclude: more names to drop; set: name -> value added after
		env = { include = {}, exclude = {}, set = {} },
		-- bash runs in one persistent shell per agent (SPEC §8.1 part three, dsh
		-- shell/tool-bash-persistent): cwd, exported variables and functions carry over; "fresh":
		-- a new shell for every call, starting in the session directory
		shell_session = "persistent",
		-- a command silent this long is returned as "still running" (moved to a background job,
		-- Codex unified_exec yield; jcode stall hint, once per silence); 0 = only the timeout
		stall_ms = 30000,
	},
	apply = function(ctx, cfg)
		MAX_LINES, MAX_BYTES = cfg.max_lines, cfg.max_bytes
		-- structural submodules (plugins/lua/tools/), loaded here in dependency order
		local D = { ctx = ctx, cfg = cfg }
		D.registry = require("tools.registry")(D)
		D.approval = require("tools.approval")(D)
		D.results = require("tools.results")(D)
		D.pipeline = require("tools.pipeline")(D)
		D.nested = require("tools.nested")(D)
		require("tools.executors")(D)
		D.file_guard = require("tools.file_guard")(D)
		D.file_tools = require("tools.file_tools")(D)
		D.shell_env = require("tools.shell_env")(D)
		D.bash_output = require("tools.bash_output")(D)
		D.bash_run = require("tools.bash_run")(D)
		require("tools.shell_tools")(D)
		D.file_tools.register_ls()
		require("tools.command_tools")(D)
		local tools = D.registry.tools

		ctx:provide("tools", tools)
		require("tools.prompt")(D)
	end,
}
