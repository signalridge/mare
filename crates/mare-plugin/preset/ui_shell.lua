-- Default UI shell pieces (SPEC §6.3.1 / §6.3.2): icon sets, color depth, file-type colors, the
-- startup logo, status-bar segments and the context gauge. Split out of ui_components.lua (module
-- size rule); loaded right after it by the same runtime, with the same `mare` argument, so users
-- override these exactly like the components there (`mare.ui.icons`, `mare.ui.Logo`, ...).

local mare = ...
local ui = mare.ui

---------------------------------------------------------------------------
-- interface shell (SPEC §6.3.1, after Yazi / lazygit): icons, file-type colors, status bar
-- segments with Powerline caps. All overridable: replace ui.icons[set][name], ui.filetypes, or
-- ui.Segments itself.
---------------------------------------------------------------------------
ui.icons = {
	nerd = {
		file = "\u{f15b}",
		dir = "\u{f07b}",
		command = "\u{f120}",
		branch = "\u{e0a0}",
		model = "\u{f2db}",
		jobs = "\u{f013}",
		workflow = "\u{f0e8}",
		info = "\u{f05a}",
		warn = "\u{f071}",
		error = "\u{f057}",
		sep_left = "\u{e0b6}",
		sep_right = "\u{e0b4}",
		pr = "\u{f407}",
		changes = "\u{f440}",
	},
	unicode = {
		file = "▪",
		dir = "▸",
		command = "›",
		branch = "⎇",
		model = "◆",
		jobs = "⚙",
		workflow = "⇶",
		info = "ℹ",
		warn = "⚠",
		error = "✖",
		pr = "⇄",
		changes = "±",
	},
	ascii = {
		file = "-",
		dir = "+",
		command = ">",
		branch = "@",
		model = "*",
		jobs = "&",
		workflow = "=",
		info = "i",
		warn = "!",
		error = "x",
		pr = "PR",
		changes = "+-",
	},
}

--- icon(name) -> glyph for the active icon set (mare.o.icons), "" if unknown
function ui.icon(name)
	local set = ui.icons[ui.icon_set and ui.icon_set() or "unicode"] or ui.icons.unicode
	return set[name] or ""
end

--- Detect the icon set: nerd fonts in terminals that usually ship them configured, unicode
--- with a UTF-8 locale, ascii otherwise (lazygit nerdFontsVersion / Yazi icon). `caps` is the
--- capability table (default: mare.ui.caps()).
function ui.detect_icons(caps)
	local env = mare.env or function()
		return nil
	end
	if env("MARE_NERD_FONT") == "1" or env("NERD_FONT") == "1" then
		return "nerd"
	end
	local locale = (env("LC_ALL") or env("LC_CTYPE") or env("LANG") or ""):upper()
	if not locale:find("UTF%-?8") and (env("TERM") or "") == "linux" then
		return "ascii"
	end
	-- a terminal that draws emoji one cell wide (Terminal.app before macOS Tahoe, screen)
	-- misaligns columns with emoji-ish icons: use the ASCII-safe set (SPEC §8.1 part two
	-- 字符宽度; jcode TERMINAL_CAPABILITIES §2). The capability table says so (`emoji_wide`,
	-- overridable with `terminal_caps`); before it is published, Terminal.app is recognised by
	-- its version the same way the table does.
	if caps == nil and ui.caps then
		local ok, c = pcall(ui.caps)
		caps = ok and c or nil
	end
	if type(caps) == "table" and caps.emoji_wide ~= nil then
		return caps.emoji_wide == false and "ascii" or "unicode"
	end
	if
		env("TERM_PROGRAM") == "Apple_Terminal"
		and (tonumber(string.match(env("TERM_PROGRAM_VERSION") or "", "^%d+")) or 0) < 460
	then
		return "ascii"
	end
	return "unicode"
end

--- Terminal color depth: "truecolor" | "256" | "16" | "none" (MARE_COLOR overrides; NO_COLOR
--- gives "none", SPEC §6.5). Used e.g. by the logo, which needs real colors for its accent /
--- accent2 drop shadow.
function ui.color_depth()
	local env = mare.env or function()
		return nil
	end
	local nc = env("NO_COLOR")
	if nc and nc ~= "" then
		return "none"
	end
	local forced = env("MARE_COLOR")
	if forced == "truecolor" or forced == "256" or forced == "16" then
		return forced
	end
	local ct = env("COLORTERM") or ""
	if ct == "truecolor" or ct == "24bit" then
		return "truecolor"
	end
	local term = env("TERM") or ""
	if term:find("256", 1, true) then
		return "256"
	end
	local prog = env("TERM_PROGRAM")
	if prog == "Apple_Terminal" then
		return "256"
	elseif prog and prog ~= "" then
		return "truecolor"
	end
	if term == "" or term == "dumb" or term == "linux" or term == "vt100" or term == "ansi" or term == "xterm" then
		return "16"
	end
	return "256"
end

---------------------------------------------------------------------------
-- startup logo (SPEC §6.3.2): pixel letters, drop shadow in the second accent color. Replace
-- `ui.Logo.bitmap` with your own (rows of "x" = pixel, anything else = empty), or override
-- `ui.Logo:render` / `ui.Logo:compact` entirely.
---------------------------------------------------------------------------
ui.Logo = {
	bitmap = {
		".xxxx...xxxx.. .xxxxxxx.. xx.xxxx. .xxxxxxx..",
		"xxxxxx.xxxxxx. xxxxxxxxx. xxxxxxxx xxxxxxxxx.",
		"xx..xxxxx..xx. ......xxx. xxx...xx xx.....xx.",
		"xx...xx....xx. .xxxxxxxx. xx...... xx.....xx.",
		"xx...xx....xx. xxxxxxxxx. xx...... xxxxxxxxx.",
		"xx...xx....xx. xx....xxx. xx...... xxxxxxxxx.",
		"xx...xx....xx. xx....xxx. xx...... xx........",
		"xx...xx....xx. xxxxxxxxx. xx...... xx.....xx.",
		"xx...xx....xx. .xxxxx.xxx xx...... xxxxxxxxx.",
		"xx...xx....xx. ........xx xx...... .xxxxxxx..",
	},
	min_width = 52,
}

local LOGO_STYLE =
	{ b = "MareLogo", s = "MareLogoShadow", bs = "MareLogoBodyOverShadow", sb = "MareLogoShadowOverBody" }

--- the bitmap as text rows: two pixel rows per row with ▀ ▄ █; the shadow is the body shifted one
--- pixel right and down, kept only where it lands on empty pixels (clipped to the bitmap height)
--- key hints under the full logo (SPEC §6.3.2): { key, what? }, key muted, what and the " · "
--- separators dim: "/help · ! bash · ctrl+o"
ui.Logo.hints = { { "/help" }, { "!", "bash" }, { "ctrl+o" } }

function ui.Logo:lines()
	local rows, h, w = self.bitmap, #self.bitmap, 0
	for _, r in ipairs(rows) do
		w = math.max(w, #r)
	end
	local function body(r, c)
		local row = rows[r]
		return row ~= nil and c >= 1 and c <= #row and row:sub(c, c) == "x"
	end
	local function px(r, c) -- nil | "b" | "s"
		if r > h then
			return nil
		end
		if body(r, c) then
			return "b"
		end
		if body(r - 1, c - 1) then
			return "s"
		end
		return nil
	end
	local out = {}
	for t = 1, h, 2 do
		local spans, cur_style, buf = {}, false, {}
		local function flush()
			if #buf > 0 then
				local sp = ui.Span(table.concat(buf))
				spans[#spans + 1] = cur_style and sp:hl(cur_style) or sp
				buf = {}
			end
		end
		for c = 1, w + 1 do
			local up, lo = px(t, c), px(t + 1, c)
			local ch, st
			if not up and not lo then
				ch, st = " ", nil
			elseif up == lo then
				ch, st = "█", LOGO_STYLE[up]
			elseif up and not lo then
				ch, st = "▀", LOGO_STYLE[up]
			elseif lo and not up then
				ch, st = "▄", LOGO_STYLE[lo]
			else
				ch, st = "▀", LOGO_STYLE[up .. lo]
			end
			if st ~= cur_style then
				flush()
				cur_style = st
			end
			buf[#buf + 1] = ch
		end
		flush()
		out[#out + 1] = ui.Line(spans)
	end
	return out
end

--- one-line form: narrow terminals, 16 colors, ascii icons, resumed sessions, logo = "compact"
--- info = { version, cwd, model }
function ui.Logo:compact(info)
	return ui.Line({
		ui.Span("◆ "):hl("MareMark"),
		ui.Span("mare"):bold(),
		ui.Span(" " .. info.version):hl("MareDim"),
		ui.Span("  " .. info.cwd):hl("MareMuted"),
		ui.Span("  " .. (info.model or "no model — /login")):hl("MareDim"),
	})
end

--- full form: the pixel logo, then `mare <version>  <cwd>`, then model and key hints
function ui.Logo:render(info)
	local items = self:lines()
	table.insert(items, 1, ui.Gap())
	items[#items + 1] = ui.Gap()
	items[#items + 1] = ui.Line({
		ui.Span("mare"):bold(),
		ui.Span(" " .. info.version):hl("MareDim"),
		ui.Span("  " .. info.cwd):hl("MareMuted"),
	})
	-- model, then the key hints with dim separators ("/help · ! bash · ctrl+o")
	local hint = { ui.Span((info.model or "no model configured — /login") .. "   "):hl("MareDim") }
	for i, h in ipairs(ui.Logo.hints) do
		if i > 1 then
			hint[#hint + 1] = ui.Span(" · "):hl("MareDim")
		end
		hint[#hint + 1] = ui.Span(h[1]):hl("MareMuted")
		if h[2] then
			hint[#hint + 1] = ui.Span(" " .. h[2]):hl("MareDim")
		end
	end
	items[#items + 1] = ui.Line(hint)
	return ui.Lines(items)
end

--- File-type styles (Yazi filetype): first matching rule wins; `dir` for paths ending in "/".
ui.filetypes = {
	{ pattern = "/$", style = "MareFileDir" },
	{
		pattern = "%.([%w]+)$",
		ext = {
			rs = "MareFileCode",
			lua = "MareFileCode",
			py = "MareFileCode",
			ts = "MareFileCode",
			tsx = "MareFileCode",
			js = "MareFileCode",
			go = "MareFileCode",
			c = "MareFileCode",
			h = "MareFileCode",
			cpp = "MareFileCode",
			java = "MareFileCode",
			rb = "MareFileCode",
			sh = "MareFileCode",
			zig = "MareFileCode",
			md = "MareFileDoc",
			txt = "MareFileDoc",
			rst = "MareFileDoc",
			toml = "MareFileConfig",
			json = "MareFileConfig",
			yaml = "MareFileConfig",
			yml = "MareFileConfig",
			lock = "MareFileConfig",
			ini = "MareFileConfig",
			png = "MareFileMedia",
			jpg = "MareFileMedia",
			jpeg = "MareFileMedia",
			gif = "MareFileMedia",
			svg = "MareFileMedia",
			webp = "MareFileMedia",
			zip = "MareFileArchive",
			gz = "MareFileArchive",
			tar = "MareFileArchive",
			xz = "MareFileArchive",
		},
	},
}

--- filetype_style(path) -> named style for a path (completion, read/edit summaries)
function ui.filetype_style(path)
	path = tostring(path or "")
	for _, rule in ipairs(ui.filetypes) do
		local m = string.match(path, rule.pattern)
		if m then
			if rule.ext then
				local st = rule.ext[string.lower(m)]
				if st then
					return st
				end
			else
				return rule.style
			end
		end
	end
	return "MareFileDefault"
end

--- file_icon(path) -> icon for a path (dir vs file)
function ui.file_icon(path)
	return ui.icon(string.sub(tostring(path or ""), -1) == "/" and "dir" or "file")
end

--- Segments(list, side) -> spans: Yazi-style status capsules. list = { {text=, style=} }; with a
--- Nerd Font each segment gets Powerline half-circle caps, otherwise padding + background.
function ui.Segments(list, side)
	local spans = {}
	local caps = ui.icon_set and ui.icon_set() == "nerd"
	local prev_bg = nil
	for _, seg in ipairs(list) do
		if seg.text and seg.text ~= "" then
			local spec = seg.style and ui.style(seg.style) or {}
			if #spans > 0 then
				-- capsules sit apart; plain text segments get a quiet separator
				spans[#spans + 1] = (spec.bg or prev_bg) and ui.Span(" ") or ui.Span(" · "):hl("MareSubtle")
			end
			prev_bg = spec.bg
			if spec.bg and caps then
				spans[#spans + 1] = ui.Span(ui.icon("sep_left")):fg(spec.bg)
				spans[#spans + 1] = ui.Span(seg.text):hl(seg.style)
				spans[#spans + 1] = ui.Span(ui.icon("sep_right")):fg(spec.bg)
			elseif spec.bg then
				spans[#spans + 1] = ui.Span(" " .. seg.text .. " "):hl(seg.style)
			else
				spans[#spans + 1] = ui.Span(seg.text):hl(seg.style or "MareStatus")
			end
		end
	end
	return spans
end

--- Gauge(fraction, width) -> "▰▰▰▱▱" (context usage bar)
function ui.Gauge(frac, width)
	width = width or 8
	local n = math.max(0, math.min(width, math.floor((frac or 0) * width + 0.5)))
	return string.rep("▰", n) .. string.rep("▱", width - n)
end
