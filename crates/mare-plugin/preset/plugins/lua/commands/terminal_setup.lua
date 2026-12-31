-- /terminal-setup: implementation of the command registered by plugins/commands.lua; loaded on
-- first use. Runs in the commands plugin's env. What this terminal reports (the
-- startup probe, ui.caps) and, for the terminal in use, how to make Shift+Enter and Alt+Enter
-- reach mare. Nothing is
-- written to the terminal's own configuration: the snippets are shown to copy.
local T = mare.i18n.bind("commands")
local function guides()
	return {
		iterm = {
			name = "iTerm2",
			lines = {
				T("Shift+Enter works once the terminal reports modified keys:"),
				T("Settings → Profiles → Keys → General → enable “Report keys using CSI u”."),
				T("Option as Meta (for Alt+Enter / Alt+M …): Profiles → Keys → Left Option key → Esc+."),
			},
		},
		apple = {
			name = "Terminal.app",
			lines = {
				T("Terminal.app has no extended key reporting: use Ctrl+J or \\ then Enter for a new line."),
				T("Option as Meta: Settings → Profiles → Keyboard → “Use Option as Meta key”."),
			},
		},
		ghostty = {
			name = "Ghostty",
			lines = {
				T("The kitty keyboard protocol is on by default: Shift+Enter works as is."),
				T("Remove an old `keybind = shift+enter=text:\\n` (it sends Ctrl+J, not Shift+Enter)."),
				T("Alt+Backspace: `keybind = alt+backspace=text:\\x1b\\x7f`."),
			},
		},
		wezterm = {
			name = "WezTerm",
			lines = {
				T("~/.wezterm.lua: `config.enable_kitty_keyboard = true`."),
				T("macOS Option+Enter is fullscreen by default; forward it:"),
				"  { key = 'Enter', mods = 'ALT', action = wezterm.action.SendString('\\x1b[13;3u') }",
			},
		},
		kitty = { name = "kitty", lines = { T("Supported without configuration.") } },
		alacritty = {
			name = "Alacritty",
			lines = {
				T("~/.config/alacritty/alacritty.toml — forward Option+Enter on macOS:"),
				'  [[keyboard.bindings]] key = "Enter" mods = "Alt" chars = "\\u001b\\r"',
			},
		},
		vscode = {
			name = T("VS Code terminal"),
			lines = {
				T("keybindings.json — send Shift+Enter as CSI u:"),
				'  { "key": "shift+enter", "command": "workbench.action.terminal.sendSequence",',
				'    "args": { "text": "\\u001b[13;2u" }, "when": "terminalFocus" }',
			},
		},
		windows = {
			name = "Windows Terminal",
			lines = {
				T("Alt+Enter is fullscreen by default: unbind it in settings.json (actions) to use it in mare;"),
				T("mare also accepts Ctrl+Q to queue a follow-up on Windows."),
			},
		},
	}
end

local function guide_for(c)
	local g = guides()
	local tp = string.lower((c.term_program ~= "" and c.term_program) or "")
	local term = string.lower(c.term or "")
	if tp:find("iterm") then
		return g.iterm
	elseif tp:find("apple_terminal") then
		return g.apple
	elseif tp:find("ghostty") or term:find("ghostty") then
		return g.ghostty
	elseif tp:find("wezterm") then
		return g.wezterm
	elseif term:find("kitty") then
		return g.kitty
	elseif term:find("alacritty") then
		return g.alacritty
	elseif tp:find("vscode") then
		return g.vscode
	elseif mare.env and mare.env("WT_SESSION") then
		return g.windows
	end
	return nil
end

return function(_ctx)
	local fmt = require("commands.fmt")
	local okc, c = pcall(ui.caps)
	c = okc and type(c) == "table" and c or {}
	local col_w = 18
	local function row(k, v, style)
		return ui.Paragraph(
			ui.Line({ ui.Span(fmt.pad_col(k, col_w, 1)):hl("MareMuted"), ui.Span(tostring(v)):hl(style or "MareText") }),
			{ ui.Span(string.rep(" ", col_w)) }
		)
	end
	local term = (c.term_program and c.term_program ~= "" and c.term_program) or c.term or T("unknown")
	local lines = {
		row(T("terminal"), term .. ((c.xtversion and c.xtversion ~= "") and ("  (" .. c.xtversion .. ")") or "")),
		row(
			T("keyboard protocol"),
			c.kitty_keyboard and T("on — Shift+Enter and Alt+Enter are distinct keys")
				or T("off — Shift+Enter may arrive as plain Enter"),
			c.kitty_keyboard and "MareSuccess" or "MareWarning"
		),
		row(T("multiplexer"), (c.multiplexer and c.multiplexer ~= "") and c.multiplexer or T("none")),
		row(T("hyperlinks"), c.hyperlinks and T("yes") or T("no")),
		row(T("images"), c.images or T("none")),
		ui.Gap(),
	}
	local g = guide_for(c)
	lines[#lines + 1] = ui.Line({ ui.Span(g and g.name or T("Your terminal")):hl("MareHeading") })
	for _, l in
		ipairs(g and g.lines or {
			T("No specific guide for this terminal. A new line always works with Ctrl+J or \\ then Enter."),
		})
	do
		lines[#lines + 1] = ui.Paragraph(ui.Line({ ui.Span(l) }), { ui.Span("  ") })
	end
	local has_tmux = c.multiplexer == "tmux"
		or (c.multiplexer ~= "" and ((os.getenv("TMUX") or "") ~= "" or (os.getenv("TMUX_PANE") or "") ~= ""))
	if has_tmux then
		lines[#lines + 1] = ui.Gap()
		lines[#lines + 1] = ui.Line({ ui.Span("tmux"):hl("MareHeading") })
		for _, l in ipairs({
			T("~/.tmux.conf: `set -s extended-keys on` and `set -as terminal-features 'xterm*:extkeys'`"),
			T("Ctrl+B is tmux's prefix: press it twice to send it to mare."),
		}) do
			lines[#lines + 1] = ui.Paragraph(ui.Line({ ui.Span(l) }), { ui.Span("  ") })
		end
	end
	lines[#lines + 1] = ui.Gap()
	lines[#lines + 1] = ui.Paragraph(ui.Line({
		ui.Span(T("Nothing was changed. Conflicting bindings: /doctor · all keys: /hotkeys")):hl("MareHint"),
	}))
	ui.overlay(T("Terminal setup"), ui.Lines(lines))
end
