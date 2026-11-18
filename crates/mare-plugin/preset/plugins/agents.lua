-- agents: the /agents screen (SPEC §5.12 part four, agents-ui design.md, user decisions
-- 2026-11-12) — this session's sub-agents and workflow members (run → phase → member, then the
-- background jobs) and, in a Peers tab, the other mare sessions on this machine. Enter on a
-- sub-agent opens its conversation read-only and live; Esc there comes back to the list and
-- Alt+←/→ step through the sub-agents; Ctrl+G goes to /resume (and /resume's Ctrl+G here).
-- Approvals stay in arrival order; a member waiting for one is marked `!` with its place.
--
-- Keys (named actions, so `mare.keymap.set` rebinds them and hints follow): `agents` on ← with
-- an empty input (with text ← moves the cursor; with nothing to list it declines),
-- `agents.back` / `agents.prev` / `agents.next` in the transcript layer, which decline in any
-- view this plugin didn't open. `keys = { open = false }` leaves one unbound.
return {
	name = "agents",
	cordis = true,
	-- eager (SPEC 3.2.1): it keeps the sub-agent list from agent/child-* events, which the first
	-- request can already raise; a deferred start would miss them
	inject = { "ui", "task" },
	desc = "/agents: sub-agents, workflow members, jobs and other sessions (← on an empty input)",
	config_schema = {
		-- open: the editor, on an empty input only; back / prev / next: the agent views (the
		-- transcript layer); false = unbound
		keys = {
			type = "object",
			desc = "Key bindings of the agent views; false leaves one unbound.",
			fields = {
				open = {
					type = { "string", "boolean" },
					default = "<Left>",
					desc = "Open the agent list (the editor, on an empty input only).",
				},
				back = { type = { "string", "boolean" }, default = "<Esc>", desc = "Leave an agent view." },
				prev = { type = { "string", "boolean" }, default = "<M-Left>", desc = "The previous agent view." },
				next = { type = { "string", "boolean" }, default = "<M-Right>", desc = "The next agent view." },
			},
		},
		refresh_ms = {
			type = "integer",
			default = 1000,
			desc = "The open list refreshes in place this often (only when it changed).",
		},
		preview_min_width = {
			type = "integer",
			default = 84,
			desc = "The preview pane shows from this terminal width (side by side).",
		},
		split = {
			type = "object",
			desc = "The list's share of the wide screen (mare.ui.select).",
			fields = {
				ratio = { type = "number", default = 0.5, desc = "Share of the width the list takes." },
				min = { type = "integer", default = 80, desc = "Narrowest the list may get, in cells." },
			},
		},
	},
	apply = function(ctx, cfg)
		-- the optional services, read on each call (ck2-interface §14.4)
		local svc = require("mare_lib").followers(ctx, { "session", "jobs", "commands" })
		local store = require("agents.store")(ctx, svc)
		local peers = require("agents.peers")(svc)
		local list = require("agents.list")(ctx, cfg, store, peers, svc)

		ctx.ui:action("agents", function()
			if not list.any() then
				return false
			end
			list.open()
		end, { desc = "sub-agents and other sessions (/agents)" })
		ctx.ui:action("agents.back", function()
			return list.back()
		end, { desc = "back to the agents list" })
		ctx.ui:action("agents.prev", function()
			return list.step(-1)
		end, { desc = "the previous sub-agent" })
		ctx.ui:action("agents.next", function()
			return list.step(1)
		end, { desc = "the next sub-agent" })

		local keys = type(cfg.keys) == "table" and cfg.keys or {}
		local function key(name, default)
			if keys[name] == nil then
				return default
			end
			return keys[name] or nil
		end
		for _, b in ipairs({
			{ "editor", key("open", "<Left>"), "agents", { "editor_empty" } },
			{ "transcript", key("back", "<Esc>"), "agents.back" },
			{ "transcript", key("prev", "<M-Left>"), "agents.prev" },
			{ "transcript", key("next", "<M-Right>"), "agents.next" },
		}) do
			if b[2] then
				local h = mare.keymap.set(b[1], b[2], b[3], { when = b[4] })
				ctx:effect(function()
					return function()
						mare.keymap.remove(h)
					end
				end, "cleanup")
			end
		end

		-- registered while the optional `commands` service is up (a child fiber on the cordis tree)
		ctx:inject({ "commands" }, function(ctx)
			ctx.commands:register("agents", {
				description = "Sub-agents, workflow members, jobs and other sessions",
				run = function()
					ctx:spawn(function()
						list.open()
					end)
				end,
			})
		end)
	end,
}
