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
			{ "<Esc>", "interrupt", "interrupt the agent · twice when idle: rewind picker (/undo)" },
			{ "<C-c>", "clear-or-quit", "interrupt / clear input · twice to exit" },
			{ "<C-d>", "quit-if-empty", "exit when the input is empty" },
			{ "<C-o>", "toggle-expand", "toggle compact / expanded tool output and thinking" },
			{ "<C-t>", "transcript", "expanded transcript" },
			{ "<C-s>", "steer", "send the input into the running turn" },
			{ "<M-CR>", "follow-up", "queue the input as a follow-up" },
			{
				"<C-r>",
				"history-search",
				"search input history (the review plugin takes Ctrl+R; ↑ then Ctrl+R searches)",
			},
			{ "<C-g>", "external-editor", "edit the input in $EDITOR" },
			{ "<C-v>", "paste-image", "paste an image from the clipboard" },
			{ "<Tab>", "complete", "complete @file or /command" },
			{ "<C-l>", "redraw", "redraw the screen" },
			{ "<C-z>", "suspend", "suspend mare (resume with fg)" },
			-- Kimi Code / Claude Code: the running bash command becomes a background job (the agent goes
			-- on); with nothing running, Ctrl+B stays the editor's cursor-left
			{ "<C-b>", "background", "move the running command to the background" },
			-- SPEC §6.5: the mouse is the terminal's until asked; then a drag selects live-area text and
			-- releasing copies it (OSC 52 over SSH)
			{ "<M-s>", "select-mode", "select text in the live area with the mouse, release copies" },
			-- Claude Code "? for shortcuts": only on an empty input, so `?` still types into a draft, a
			-- completion query and a fast unbracketed paste (Codex chat_composer.rs:3635-3637)
			{
				"?",
				"keymap-help",
				"all key bindings (on an empty input)",
				when = { "editor_empty", "!completion_open", "!paste_burst" },
			},
		}
		-- Windows (SPEC §2.2): the terminal owns Ctrl+V (text paste), so images paste with Alt+V
		-- (like Kimi Code); Ctrl+Z can't suspend there and only explains why
		if mare.os == "windows" then
			-- Windows Terminal binds Alt+Enter to fullscreen unless forwarded (mare doctor explains)
			table.insert(defaults, { "<C-q>", "follow-up", "queue the input as a follow-up" })
			for _, d in ipairs(defaults) do
				if d[2] == "paste-image" then
					d[1] = "<M-v>"
				elseif d[2] == "suspend" then
					d[3] = "suspend is not supported on Windows"
				end
			end
		end
		for _, d in ipairs(defaults) do
			handles[#handles + 1] = mare.keymap.set("editor", d[1], d[2], { desc = d[3], when = d.when })
		end

		-- the transcript overlay (Ctrl+T, a plugin's view): less / vim keys. A key bound to nothing
		-- there does nothing; while a search is being typed (`/`) the search input takes the keys.
		local view_defaults = {
			{ { "q", "<C-t>" }, "view.close", "close the transcript" },
			{ { "<Esc>", "<C-c>" }, "view.back", "clear the search, else close the transcript" },
			{ { "k", "<Up>" }, "view.up", "scroll up a line" },
			{ { "j", "<Down>" }, "view.down", "scroll down a line" },
			{ { "b", "<PageUp>" }, "view.page_up", "scroll up a page" },
			{ { "<Space>", "f", "<PageDown>" }, "view.page_down", "scroll down a page" },
			{ { "g", "<Home>" }, "view.top", "go to the top" },
			{ { "<S-g>", "<End>" }, "view.bottom", "go to the bottom" },
			{ { "/" }, "view.search", "search" },
			{ { "y" }, "view.copy", "copy the message at the reading position" },
			{ { "n" }, "view.next_match", "next search match" },
			{ { "<S-n>" }, "view.prev_match", "previous search match" },
		}
		for _, d in ipairs(view_defaults) do
			for _, key in ipairs(d[1]) do
				handles[#handles + 1] = mare.keymap.set("transcript", key, d[2], { desc = d[3] })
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
