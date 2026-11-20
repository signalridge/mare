-- statusline.looks: the layouts `mare.plugin("statusline", { layout = … })` can pick. Each is
-- data: which segments go left and right, the order they give way in as the terminal narrows
-- (`drop`: an id drops it, `id:short` shortens it first), and the look of each element. Copy one
-- into `looks` to change it; `layout_opts` overrides single elements of the chosen look.
--
-- Element values and their source (2026-11-12 survey):
--   sep      "dot"   " · " in MareSubtle (Codex status_line_style.rs:12,104-105)
--            "space" two spaces (Kimi footer.ts:311)
--   mode     "word"  bold coloured word, nothing for the safest preset (Kimi footer.ts:390-396)
--            "capsule" mare's coloured capsule (SPEC §6.3.1) · "dim" a dim word · "off"
--   model    "text"  default text colour (Kimi :401-421) · "dim" (Codex: all status text dim)
--            · "muted" (mare's classic bar)
--   effort   "thinking" `model thinking: high` (Kimi :408-417) · "suffix" `model high`
--            (Codex model-with-reasoning) · "off"
--   jobs     "bracket" `[2 jobs running]` in the accent (Kimi :427-440) · "icon" mare's `⚙ 2`
--   context  "kimi" `context: 27% (27k/100k)` (Kimi :174-180) · "left" `73% context left`
--            (Codex footer.rs:998-1002) · "gauge" mare's `▰▰▱▱▱▱ 27k/100k 27%` (short: `▰▰▱▱▱▱ 27%`)
--   context_color  true: dim → warning ≥ 65 % → error ≥ 85 % (mare today, jcode ui_input.rs:1766-1782)
--   hints    true: Codex's hint row on the left (footer.rs:1-45, 306-343), keys from the keymap
--   flash    seconds a change stays visible on the left (`effort → high`, `MCP ready`; mare's
--            own, Kimi's transient hint footer.ts:249-257); 0 = off
--   cwd_segments   directory components kept (`…/a/b`, Kimi :39, :151-166)
local M = {}

M.codex = {
	left = { "hints" },
	right = { "flags", "mcp", "model", "cwd", "branch", "context" },
	drop = { "cwd", "branch", "hints:short", "model:short", "hints" },
	sep = "dot",
	mode = "off",
	model = "dim",
	effort = "suffix",
	jobs = "icon",
	context = "left",
	context_color = false,
	hints = true,
	flash = 0,
	cwd_segments = 3,
}

M.kimi = {
	left = { "mode", "flags", "mcp", "model", "jobs", "cwd", "branch", "pr" },
	right = { "context" },
	drop = { "pr", "branch", "cwd", "context:short", "model:short" },
	sep = "space",
	mode = "word",
	model = "text",
	effort = "thinking",
	jobs = "bracket",
	context = "kimi",
	context_color = false,
	hints = false,
	flash = 0,
	cwd_segments = 3,
}

M.classic = {
	left = { "mode", "flags", "mcp", "workflow", "jobs" },
	right = { "model", "context", "cwd", "branch", "pr", "changes", "quota", "cost", "peer_allow" },
	drop = {},
	sep = "dot",
	mode = "capsule",
	model = "muted",
	effort = "suffix",
	jobs = "icon",
	context = "gauge",
	context_color = true,
	hints = false,
	flash = 0,
	cwd_mode = "display_path",
	cwd_segments = 2,
}

-- the candidate: Codex's structure (hint row on the left, status on the right, Codex's
-- collapse) keeping mare's own §6.3.1 pieces (the mode capsule first on the left, the context
-- gauge, numbers only while they fit), with Kimi's look where it reads better (model in the
-- text colour with `thinking: high`, `[2 jobs running]` badges, a short `…/a/b` directory), plus
-- mare's threshold colours and transient flashes
M.combined = {
	left = { "mode", "hints", "flash" },
	right = {
		"flags",
		"mcp",
		"jobs",
		"model",
		"cwd",
		"branch",
		"pr",
		"changes",
		"quota",
		"cost",
		"peer_allow",
		"context",
	},
	drop = {
		"pr",
		"changes",
		"quota",
		"cost",
		"cwd",
		"hints:short",
		"branch",
		"context:short",
		"mcp:short",
		"hints",
		"model:short",
	},
	sep = "dot",
	mode = "capsule",
	model = "text",
	effort = "thinking",
	jobs = "bracket",
	context = "gauge",
	context_color = true,
	hints = true,
	flash = 3,
	cwd_segments = 2,
}

--- the look named by `cfg.layout` (a name of M or of cfg.looks, or a table), with
--- `cfg.layout_opts` laid over it; defaults to `"combined"`.
function M.resolve(cfg)
	local l = cfg.layout or "combined"
	local base = type(l) == "table" and l or (cfg.looks and cfg.looks[l]) or M[l]
	if type(base) ~= "table" then
		base = M.combined
	end
	local out = {}
	for k, v in pairs(base) do
		out[k] = v
	end
	for k, v in pairs(type(cfg.layout_opts) == "table" and cfg.layout_opts or {}) do
		out[k] = v
	end
	return out
end

return M
