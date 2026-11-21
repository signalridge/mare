-- ui.working_looks: the working line's looks as data (`mare.o.working_indicator`, SPEC §6.3). A
-- look is a glyph, a label treatment and a tail; every value is swappable from init.lua:
--   mare.o.working_indicator = "combined"                          -- a look by name
--   mare.o.working_indicator = "combined,glyph=braille,tokens=off" -- a look + element overrides
--   mare.o.working_indicator = { preset = "wave", frames = { frames = { "◜", "◝", "◞", "◟" }, ms = 150 } }
--   mare.ui.Working.looks.mine = { glyph = "wave", label = "foam", time = "codex", esc = true }
--
-- Elements and their sources (2026-11-12 survey; references describe behaviour, glyphs are mare's):
--   glyph   braille (mare today, jcode theme.rs:82, Kimi composing rendering.ts:48-49)
--           bullet  (Codex motion.rs:35-76: bold • on truecolor, •/◦ every 600 ms otherwise,
--                    nothing under reduced motion)
--           ember   (Claude Code's idea of a glyph swelling and shrinking ~120 ms a step;
--                    mare's own frames)
--           moon    (Kimi moon-loader.ts; a reference rendering only)
--           phase   (Kimi's rhythm, monochrome ◐◓◑◒)
--           pulse   (a dot breathing dim → accent, jcode theme.rs:227-241)
--           wave / sail (mare's own, the frames below) · none
--   label   accent  (mare today, Kimi `primary`) · shimmer (Codex shimmer.rs: muted → accent
--           band) · glint (Claude Code's narrow highlight, in accent2 over the accent) · foam
--           (mare's own: an accent2 crest, steep front, fading wash, then rest) · dots
--   tail    time = secs | codex (`1m 05s`, Codex status_indicator_widget.rs:63-78) ·
--           tokens = on | off · esc = on | off · sep = dot | bullet (Codex `•`) ·
--           tail = off (Kimi: nothing after the label)
--   tools   still | spin: running tool rows keep their own spinner or hold still (one moving
--           glyph per screen, as Claude Code shows it)
local M = {}

local MARE = { time = "secs", tokens = true, esc = true, sep = "dot", tail = true }
local function look(t)
	for k, v in pairs(MARE) do
		if t[k] == nil then
			t[k] = v
		end
	end
	return t
end

M.looks = {
	spinner = look({ glyph = "braille", label = "accent", time = "secs", sep = "dot" }),
	codex = look({ glyph = "bullet", label = "shimmer", time = "codex", tokens = false, sep = "bullet" }),
	cc = look({ glyph = "ember", label = "glint", esc = false, tools = "still" }),
	kimi = look({ glyph = "moon", label = "accent", tail = false }),
	combined = look({ glyph = "ember", label = "glint", time = "codex", tools = "still" }),
	shimmer = look({ glyph = "bullet", label = "shimmer" }),
	pulse = look({ glyph = "pulse", label = "accent" }),
	dots = look({ glyph = "none", label = "dots" }),
	-- mare's own sea at dusk (SPEC §6.3.2 薄暮): the structure stays Codex's (label, time, esc)
	wave = look({ glyph = "wave", label = "accent", time = "codex", tools = "still" }),
	foam = look({ glyph = "none", label = "foam", time = "codex", tools = "still" }),
	sail = look({ glyph = "sail", label = "accent", time = "codex", tools = "still" }),
	sea = look({ glyph = "wave", label = "foam", time = "codex", tools = "still" }),
}

--- glyph animations as data, like the logo bitmap: `frames` `ms` apart, `still` under
--- reduce_motion, `ascii` for icons = "ascii"; the cells shade accent → accent2. Block elements
--- (▁▂▃▅) and ▲▴ are in every common monospace font; under ambiwidth = "double" they take two
--- cells like the other ambiguous-width glyphs (SPEC §6.5.3).
M.frames = {
	braille = {
		ms = 80,
		frames = { "⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏" },
		still = "•",
		flat = true,
		ascii = { ms = 80, frames = { "|", "/", "-", "\\" }, still = "*", flat = true },
	},
	ember = {
		ms = 120,
		frames = { "·", "∙", "•", "●", "◉", "●", "•", "∙" },
		still = "●",
		flat = true,
		ascii = { ms = 120, frames = { ".", "o", "O", "@", "O", "o" }, still = "O", flat = true },
	},
	moon = {
		ms = 120,
		frames = { "🌑", "🌒", "🌓", "🌔", "🌕", "🌖", "🌗", "🌘" },
		still = "🌕",
		flat = true,
		ascii = { ms = 120, frames = { ".", "o", "O", "@", "O", "o" }, still = "@", flat = true },
	},
	phase = {
		ms = 120,
		frames = { "◐", "◓", "◑", "◒" },
		still = "◐",
		flat = true,
		ascii = { ms = 120, frames = { "|", "/", "-", "\\" }, still = "|", flat = true },
	},
	-- a swell rolling right to left (▁▂▃▅▃▂ repeated, a 4-cell window)
	swell = {
		ms = 120,
		frames = { "▁▂▃▅", "▂▃▅▃", "▃▅▃▂", "▅▃▂▁", "▃▂▁▂", "▂▁▂▃" },
		still = "▂▃▅▃",
		ascii = { ms = 120, frames = { "_.-^", ".-^-", "-^-.", "^-._", "-._.", "._.-" }, still = ".-^-" },
	},
	-- a sail bobbing on the waterline (big / small = up / down) while the water moves
	sail = {
		ms = 240,
		frames = { "~▲-", "-▲~", "~▴-", "-▴~" },
		still = "~▲~",
		ascii = { ms = 240, frames = { "~A-", "-A~", "~^-", "-^~" }, still = "~A~" },
	},
}
M.frames.wave = M.frames.swell

--- label motions as data: a sweep is a band of `peak` over `base` (`half` cells wide, crossing
--- in `run` seconds, `pad` cells before and after, then `rest` seconds still); `shape` = "cos"
--- (Codex's symmetric band) or "crest" (mare's: steep front, exponential wash behind)
M.sweeps = {
	shimmer = {
		base = "MareMuted",
		peak = "MareSpinner",
		shape = "cos",
		half = 5,
		run = 2.0,
		pad = 10,
		rest = 0,
		tick = 80,
	},
	glint = {
		base = "MareSpinner",
		peak = "MareSpinnerGlint",
		shape = "cos",
		half = 2,
		run = 1.6,
		pad = 4,
		rest = 0,
		tick = 80,
	},
	foam = {
		base = "MareSpinner",
		peak = "MareSpinnerGlint",
		shape = "crest",
		half = 3,
		run = 1.8,
		pad = 3,
		rest = 0.9,
		tick = 90,
	},
}

return M
