-- Core action default keys, registered through the public keymap API.
-- mare.plugin("keymap-default", { enabled = false }) disables the whole set (LazyVim
-- lua/lazyvim/config/init.lua:19,192 defaults.keymaps; blink.cmp
-- lua/blink/cmp/keymap/presets.lua:5 none = {}).
return {
	name = "keymap-default",
	tags = { "minimal" },
	apply = function(ctx)
		local bindings = {
			{ "editor", "<CR>", "editor.submit" },
			{ "editor", { "<Esc>", "<C-[>" }, "interrupt" },
			{ "editor", "<C-d>", "quit-if-empty" },
			{ "editor", "<C-o>", "toggle-expand" },
			{ "editor", "<C-t>", "transcript" },
			{ "editor", { "<PageUp>", "<S-PageUp>" }, "transcript.page_up" },
			{ "editor", { "<PageDown>", "<S-PageDown>" }, "transcript.page_down" },
			{ "editor", { "<C-Home>", "<M-lt>" }, "transcript.top" },
			{ "editor", { "<C-End>", "<M-gt>" }, "transcript.bottom" },
			{ "editor", { "<C-Up>", "<C-S-Up>" }, "transcript.prev_prompt" },
			{ "editor", { "<C-Down>", "<C-S-Down>" }, "transcript.next_prompt" },
			{ "editor", "<C-s>", "steer" },
			-- Only bind Alt+Enter to follow-up when Kitty keyboard is active (so Shift+Enter
			-- and Alt+Enter are distinct); otherwise Alt+Enter stays newline (Apple Terminal
			-- encodes Shift+Enter as ESC+CR). Ctrl+Q queues follow-ups as the distinct key.
			{ "editor", "<M-CR>", "follow-up", { when = { "working", "kitty_keyboard" } } },
			{ "editor", "<C-q>", "follow-up", { when = { "working" } } },
			{ "editor", "<C-r>", "history-search" },
			{ "editor", "<C-g>", "external-editor" },
			{ "editor", mare.os == "windows" and "<M-v>" or "<C-v>", "paste-image" },
			{ "editor", "<Tab>", "complete" },
			{ "editor", "<C-l>", "redraw" },
			-- inline mode: the mouse is the terminal's until asked; then a drag selects live-area
			-- text and releasing copies it (OSC 52 over SSH). Fullscreen captures the mouse itself.
			{ "editor", "<M-s>", "select-mode" },
			-- "? for shortcuts": only on an empty input, so `?` still types into a draft, a
			-- completion query and a fast unbracketed paste
			{
				"editor",
				"?",
				"keymap-help",
				{ when = { "editor_empty", "!completion_open", "!paste_burst" } },
			},
			{ "text", { "<S-CR>", "<M-CR>", "<M-S-CR>", "<C-j>" }, "text.newline" },
			{ "text", { "<Left>", "<C-b>" }, "text.left" },
			{ "text", { "<S-Left>" }, "text.select_left" },
			{ "text", { "<Right>", "<C-f>" }, "text.right" },
			{ "text", { "<S-Right>" }, "text.select_right" },
			{ "text", { "<C-Left>", "<M-Left>", "<M-b>" }, "text.word_left" },
			{ "text", { "<C-S-Left>", "<M-S-Left>" }, "text.select_word_left" },
			{ "text", { "<C-Right>", "<M-Right>", "<M-f>" }, "text.word_right" },
			{ "text", { "<C-S-Right>", "<M-S-Right>" }, "text.select_word_right" },
			{ "text", { "<Home>", "<C-Home>", "<C-a>", "<D-Left>" }, "text.line_start" },
			{ "text", { "<S-Home>", "<D-S-Left>" }, "text.select_line_start" },
			{ "text", { "<End>", "<C-End>", "<C-e>", "<D-Right>" }, "text.line_end" },
			{ "text", { "<S-End>", "<D-S-Right>" }, "text.select_line_end" },
			{ "text", { "<Up>", "<C-p>" }, "text.up" },
			{ "text", { "<S-Up>" }, "text.select_up" },
			{ "text", { "<Down>", "<C-n>" }, "text.down" },
			{ "text", { "<S-Down>" }, "text.select_down" },
			{ "text", { "<D-a>" }, "text.select_all" },
			{ "text", { "<BS>", "<S-BS>", "<C-h>" }, "text.delete_back" },
			{ "text", { "<C-BS>", "<M-BS>", "<C-w>" }, "text.delete_word_back" },
			{ "text", { "<Del>", "<S-Del>", "<C-d>" }, "text.delete_forward" },
			{ "text", { "<C-Del>", "<M-Del>", "<M-d>" }, "text.delete_word_forward" },
			{ "text", { "<C-u>", "<D-BS>" }, "text.kill_line_start" },
			{ "text", { "<C-k>" }, "text.kill_line_end" },
			{ "text", { "<C-y>" }, "text.yank" },
			{ "text", { "<M-y>" }, "text.yank_pop" },
			{ "text", { "<C-z>", "<C-_>", "<C-7>", "<D-z>" }, "text.undo" },
			{ "text", { "<C-S-z>", "<M-S-z>", "<D-S-z>" }, "text.redo" },
			{ "editor.completion", { "<PageUp>" }, "completion.page_up" },
			{ "editor.completion", { "<PageDown>" }, "completion.page_down" },
			{ "input", "<CR>", "input.accept" },
			{ "input", { "<Esc>", "<C-[>" }, "input.cancel" },
			-- the transcript overlay (Ctrl+T, a plugin's view): less / vim keys. A key bound to nothing
			-- there does nothing; while a search is being typed (`/`) the search input takes the keys.
			{ "transcript", { "<C-t>", "q" }, "view.close" },
			{ "transcript", { "<Esc>", "<C-[>" }, "view.back" },
			{ "transcript.search", { "<Esc>", "<C-[>" }, "view.back" },
			{ "transcript", { "k", "<Up>" }, "view.up" },
			{ "transcript", { "j", "<Down>" }, "view.down" },
			{ "transcript", { "b", "<PageUp>" }, "view.page_up" },
			{ "transcript", { "<Space>", "f", "<PageDown>" }, "view.page_down" },
			{ "transcript", { "g", "<Home>" }, "view.top" },
			{ "transcript", { "<S-g>", "<End>" }, "view.bottom" },
			{ "transcript", { "/" }, "view.search" },
			{ "transcript", { "y" }, "view.copy" },
			{ "transcript", { "n" }, "view.next_match" },
			{ "transcript", { "<S-n>" }, "view.prev_match" },
			{ "transcript", { "<Left>", "h", "<C-Up>" }, "view.prev_prompt" },
			{ "transcript", { "<Right>", "l", "<C-Down>" }, "view.next_prompt" },
			{ "select", { "<Up>", "<C-p>" }, "select.up" },
			{ "select", { "<Down>", "<C-n>" }, "select.down" },
			{ "select", { "<PageUp>" }, "select.page_up" },
			{ "select", { "<PageDown>" }, "select.page_down" },
			{ "select", { "<Home>" }, "select.top" },
			{ "select", { "<End>" }, "select.bottom" },
			{ "select", { "<CR>" }, "select.accept" },
			{ "select", { "<Esc>", "<C-[>" }, "select.back" },
			{ "select", { "/" }, "select.search" },
			{ "select", { "<Tab>", "<Right>", "]" }, "select.tab_next" },
			{ "select", { "<S-Tab>", "<Left>", "[" }, "select.tab_prev" },
			{ "select", { "?" }, "select.help" },
			{ "select", { "<Space>" }, "select.toggle" },
			{ "select", { "<C-o>" }, "select.toggle_preview" },
			{ "select.approval", { "<C-t>" }, "select.transcript" },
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
			{ "confirm", { "<Esc>", "<C-[>", "q" }, "confirm.cancel" },
			{ "confirm", { "<Up>", "k" }, "confirm.scroll_up" },
			{ "confirm", { "<Down>", "j" }, "confirm.scroll_down" },
			{ "confirm", { "<PageUp>" }, "confirm.page_up" },
			{ "confirm", { "<PageDown>" }, "confirm.page_down" },
			{ "confirm", { "<Home>" }, "confirm.top" },
			{ "confirm", { "<End>" }, "confirm.bottom" },
			{ "help", { "<Up>", "<C-p>" }, "help.up" },
			{ "help", { "<Down>", "<C-n>" }, "help.down" },
			{ "help", { "<PageUp>" }, "help.page_up" },
			{ "help", { "<PageDown>" }, "help.page_down" },
			{ "help", { "<CR>" }, "help.accept" },
			{ "help", { "<Esc>", "<C-[>" }, "help.cancel" },
			{ "info", { "<Up>", "k" }, "info.up" },
			{ "info", { "<Down>", "j" }, "info.down" },
			{ "info", { "<PageUp>" }, "info.page_up" },
			{ "info", { "<PageDown>", "<Space>" }, "info.page_down" },
			{ "info", { "<Home>" }, "info.top" },
			{ "info", { "<End>" }, "info.bottom" },
			{ "info", { "<Esc>", "<C-[>" }, "info.close" },
		}
		if mare.ui.detachable() then
			for _, c in ipairs({ "editor", "select", "select.search", "confirm", "help", "info", "input", "transcript" }) do
				table.insert(bindings, { c, "<C-z>", "detach" })
			end
		elseif mare.os ~= "windows" then
			table.insert(bindings, { "editor", "<C-z>", "suspend" })
		end
		local handle = mare.keymap.set_many(bindings)
		ctx:effect(function()
			return function()
				handle:remove()
			end
		end, "keymap-default bindings")
	end,
}
