-- Core action default keys, registered through the public keymap API.
-- mare.plugin("keymap-default", { enabled = false }) disables the whole set (LazyVim
-- lua/lazyvim/config/init.lua:19,192 defaults.keymaps; blink.cmp
-- lua/blink/cmp/keymap/presets.lua:5 none = {}).
return {
	name = "keymap-default",
	tags = { "minimal" },
	apply = function(ctx)
		local handles = {}
		local defaults = {
			{ "<CR>", "editor.submit" },
			{ "<Esc>", "interrupt" },
			{ "<C-d>", "quit-if-empty" },
			{ "<C-o>", "toggle-expand" },
			{ "<C-t>", "transcript" },
			{ "<C-s>", "steer" },
			{ "<M-CR>", "follow-up" },
			{ "<C-r>", "history-search" },
			{ "<C-g>", "external-editor" },
			{ "<C-v>", "paste-image" },
			{ "<Tab>", "complete" },
			{ "<C-l>", "redraw" },
			{ "<C-z>", "suspend" },
			-- Kimi Code / Claude Code: the running bash command becomes a background job (the agent goes
			-- on); with nothing running, Ctrl+B stays the editor's cursor-left
			{ "<C-b>", "background" },
			-- SPEC §6.5: the mouse is the terminal's until asked; then a drag selects live-area text and
			-- releasing copies it (OSC 52 over SSH)
			{ "<M-s>", "select-mode" },
			-- Claude Code "? for shortcuts": only on an empty input, so `?` still types into a draft, a
			-- completion query and a fast unbracketed paste (Codex chat_composer.rs:3635-3637)
			{
				"?",
				"keymap-help",
				when = { "editor_empty", "!completion_open", "!paste_burst" },
			},
		}
		-- Windows (SPEC §2.2): the terminal owns Ctrl+V (text paste), so images paste with Alt+V
		-- (like Kimi Code); Ctrl+Z can't suspend there and only explains why
		if mare.os == "windows" then
			-- Windows Terminal binds Alt+Enter to fullscreen unless forwarded (mare doctor explains)
			table.insert(defaults, { "<C-q>", "follow-up" })
			for _, d in ipairs(defaults) do
				if d[2] == "paste-image" then
					d[1] = "<M-v>"
				end
			end
		end
		for _, d in ipairs(defaults) do
			handles[#handles + 1] = mare.keymap.set("editor", d[1], d[2], d.when and { when = d.when } or nil)
		end

		local text_defaults = {
			{ { "<S-CR>", "<M-CR>", "<M-S-CR>", "<C-j>" }, "text.newline" },
			{ { "<Left>", "<C-b>" }, "text.left" },
			{ { "<S-Left>" }, "text.select_left" },
			{ { "<Right>", "<C-f>" }, "text.right" },
			{ { "<S-Right>" }, "text.select_right" },
			{ { "<C-Left>", "<M-Left>", "<M-b>" }, "text.word_left" },
			{ { "<C-S-Left>", "<M-S-Left>" }, "text.select_word_left" },
			{ { "<C-Right>", "<M-Right>", "<M-f>" }, "text.word_right" },
			{ { "<C-S-Right>", "<M-S-Right>" }, "text.select_word_right" },
			{ { "<Home>", "<C-Home>", "<C-a>" }, "text.line_start" },
			{ { "<S-Home>" }, "text.select_line_start" },
			{ { "<End>", "<C-End>", "<C-e>" }, "text.line_end" },
			{ { "<S-End>" }, "text.select_line_end" },
			{ { "<Up>", "<C-p>" }, "text.up" },
			{ { "<S-Up>" }, "text.select_up" },
			{ { "<Down>", "<C-n>" }, "text.down" },
			{ { "<S-Down>" }, "text.select_down" },
			{ { "<BS>", "<S-BS>", "<C-h>" }, "text.delete_back" },
			{ { "<C-BS>", "<M-BS>", "<C-w>" }, "text.delete_word_back" },
			{ { "<Del>", "<S-Del>", "<C-d>" }, "text.delete_forward" },
			{ { "<C-Del>", "<M-Del>", "<M-d>" }, "text.delete_word_forward" },
			{ { "<C-u>" }, "text.kill_line_start" },
			{ { "<C-k>" }, "text.kill_line_end" },
			{ { "<C-y>" }, "text.yank" },
			{ { "<M-y>" }, "text.yank_pop" },
			{ { "<C-z>", "<C-_>" }, "text.undo" },
			{ { "<C-S-z>", "<M-S-z>" }, "text.redo" },
		}
		for _, d in ipairs(text_defaults) do
			for _, key in ipairs(d[1]) do
				handles[#handles + 1] = mare.keymap.set("text", key, d[2])
			end
		end

		local input_defaults = {
			{ "<CR>", "input.accept" },
			{ "<Esc>", "input.cancel" },
		}
		for _, d in ipairs(input_defaults) do
			handles[#handles + 1] = mare.keymap.set("input", d[1], d[2])
		end

		-- the transcript overlay (Ctrl+T, a plugin's view): less / vim keys. A key bound to nothing
		-- there does nothing; while a search is being typed (`/`) the search input takes the keys.
		local view_defaults = {
			{ { "<C-t>", "q" }, "view.close" },
			{ { "<Esc>" }, "view.back" },
			{ { "k", "<Up>" }, "view.up" },
			{ { "j", "<Down>" }, "view.down" },
			{ { "b", "<PageUp>" }, "view.page_up" },
			{ { "<Space>", "f", "<PageDown>" }, "view.page_down" },
			{ { "g", "<Home>" }, "view.top" },
			{ { "<S-g>", "<End>" }, "view.bottom" },
			{ { "/" }, "view.search" },
			{ { "y" }, "view.copy" },
			{ { "n" }, "view.next_match" },
			{ { "<S-n>" }, "view.prev_match" },
		}
		for _, d in ipairs(view_defaults) do
			for _, key in ipairs(d[1]) do
				handles[#handles + 1] = mare.keymap.set("transcript", key, d[2])
			end
		end

		local modal_defaults = {
			{ "select", { "<Up>" }, "select.up" },
			{ "select", { "<Down>" }, "select.down" },
			{ "select", { "<PageUp>" }, "select.page_up" },
			{ "select", { "<PageDown>" }, "select.page_down" },
			{ "select", { "<Home>" }, "select.top" },
			{ "select", { "<End>" }, "select.bottom" },
			{ "select", { "<CR>" }, "select.accept" },
			{ "select", { "<Esc>" }, "select.back" },
			{ "select", { "/" }, "select.search" },
			{ "select", { "<Tab>", "<Right>", "]" }, "select.tab_next" },
			{ "select", { "<S-Tab>", "<Left>", "[" }, "select.tab_prev" },
			{ "select", { "?" }, "select.help" },
			{ "select", { "<S-Up>" }, "select.preview_up" },
			{ "select", { "<S-Down>" }, "select.preview_down" },
			{ "select", { "<S-PageUp>" }, "select.preview_page_up" },
			{ "select", { "<S-PageDown>" }, "select.preview_page_down" },
			{ "select", { "<S-Home>" }, "select.preview_top" },
			{ "select", { "<S-End>" }, "select.preview_bottom" },
			{ "select", { "<C-Up>" }, "select.body_up" },
			{ "select", { "<C-Down>" }, "select.body_down" },
			{ "select", { "<C-PageUp>" }, "select.body_page_up" },
			{ "select", { "<C-PageDown>" }, "select.body_page_down" },
			{ "select", { "<C-Home>" }, "select.body_top" },
			{ "select", { "<C-End>" }, "select.body_bottom" },
			{ "select.vim", { "k" }, "select.up" },
			{ "select.vim", { "j" }, "select.down" },
			{ "select.vim", { "g" }, "select.top" },
			{ "select.vim", { "<S-g>" }, "select.bottom" },
			{ "select.vim", { "l" }, "select.tab_next" },
			{ "select.vim", { "h" }, "select.tab_prev" },
			{ "confirm", { "y", "<S-y>" }, "confirm.yes" },
			{ "confirm", { "n", "<S-n>" }, "confirm.no" },
			{ "confirm", { "<Left>", "<Right>", "<Tab>", "<S-Tab>", "h", "l" }, "confirm.toggle" },
			{ "confirm", { "<CR>" }, "confirm.accept" },
			{ "confirm", { "<Esc>", "q" }, "confirm.cancel" },
			{ "confirm", { "<Up>", "k" }, "confirm.scroll_up" },
			{ "confirm", { "<Down>", "j" }, "confirm.scroll_down" },
			{ "confirm", { "<PageUp>" }, "confirm.page_up" },
			{ "confirm", { "<PageDown>" }, "confirm.page_down" },
			{ "confirm", { "<Home>" }, "confirm.top" },
			{ "confirm", { "<End>" }, "confirm.bottom" },
			{ "help", { "<Up>" }, "help.up" },
			{ "help", { "<Down>" }, "help.down" },
			{ "help", { "<CR>" }, "help.accept" },
			{ "help", { "<Esc>" }, "help.cancel" },
			{ "info", { "<Up>", "k" }, "info.up" },
			{ "info", { "<Down>", "j" }, "info.down" },
			{ "info", { "<PageUp>" }, "info.page_up" },
			{ "info", { "<PageDown>", "<Space>" }, "info.page_down" },
			{ "info", { "<Home>" }, "info.top" },
			{ "info", { "<End>" }, "info.bottom" },
			{ "info", { "<Esc>" }, "info.close" },
		}
		for _, d in ipairs(modal_defaults) do
			for _, key in ipairs(d[2]) do
				handles[#handles + 1] = mare.keymap.set(d[1], key, d[3])
			end
		end
		ctx:effect(function()
			return function()
				for _, h in ipairs(handles) do
					h:remove()
				end
			end
		end, "keymap-default bindings")
	end,
}
