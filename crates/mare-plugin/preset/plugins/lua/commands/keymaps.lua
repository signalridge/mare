-- commands.keymaps: editor key bindings for model selection, cycling, effort, and model params;
-- part of the `commands` plugin (plugins/commands.lua).
local M = {}

local function cycle_model(ctx)
	local fav = (mare.o and mare.o.favorite_models) or mare.config.favorite_models
	local list = {}
	for _, ref in ipairs(type(fav) == "table" and #fav > 0 and fav or ctx:get("llm"):recent()) do
		local m = ctx:get("llm"):resolve(ref)
		if m and not table.find(list, m.ref) then
			list[#list + 1] = m.ref
		end
	end
	if #list < 2 then
		ui.notify("No other model to switch to: /model picks one; `favorite_models` lists models to cycle", "info")
		return
	end
	local cur = ctx:get("llm"):current()
	local at = cur and table.find(list, cur.ref) or 0
	local nxt = list[at % #list + 1]
	ctx:get("llm"):set_model(nxt)
	ui.notify(("Model: %s (%d/%d)"):format(nxt, table.find(list, nxt), #list))
end

local function bind_editor_key(ctx, key, fn, desc)
	local h = mare.keymap.set("editor", key, fn, { desc = desc })
	ctx:effect(function()
		return function()
			mare.keymap.remove(h)
		end
	end)
end

function M.register(ctx, cfg, commands)
	-- the model keys exist while the llm service is up: registered from a follower of it (they go
	-- with it and come back with a new provider); spawned work stays on the plugin's own fiber
	ctx:inject({ "llm" }, function(sub)
		-- the picker is a popup over the input box, so the draft stays where it was (SPEC §6.8)
		if cfg.model_picker_key and cfg.model_picker_key ~= "" then
			bind_editor_key(sub, cfg.model_picker_key, function()
				ctx:spawn(function()
					local ok, err = pcall(commands.run, commands, "/model")
					if
						not ok
						and err ~= nil
						and not (type(err) == "table" and err.code == "commands.command_unavailable")
					then
						ui.notify(tostring(err), "warning")
					end
				end)
			end, "select model (keeps the input)")
		end

		-- cycle favorite (else recently used) models without the picker
		if cfg.model_cycle_key and cfg.model_cycle_key ~= "" then
			bind_editor_key(sub, cfg.model_cycle_key, function()
				ctx:spawn(function()
					cycle_model(ctx)
				end)
			end, "next favorite / recent model")
		end

		-- Alt+, / Alt+.: one supported effort level down / up (Codex)
		for _, k in ipairs({ { cfg.effort_down_key, -1, "lower" }, { cfg.effort_up_key, 1, "raise" } }) do
			if k[1] and k[1] ~= "" then
				bind_editor_key(sub, k[1], function()
					ctx:spawn(function()
						require("commands.effort").step(ctx, k[2])
					end)
				end, k[3] .. " reasoning effort (the model's levels)")
			end
		end

		for key, param in pairs(cfg.param_cycle_keys or {}) do
			if type(key) == "string" and key ~= "" and type(param) == "string" then
				bind_editor_key(sub, key, function()
					ctx:spawn(function()
						local v, err = ctx:get("llm"):cycle_param(param, 1)
						if v == nil then
							ui.notify(tostring(err), "info")
						else
							ui.notify(("%s: %s"):format(param, tostring(v)))
						end
					end)
				end, "cycle the model's " .. param .. " parameter")
			end
		end

		-- per-model effort: a switch restores the level remembered for the model, or says
		-- when the current one is adjusted (never a silent clamp)
		sub:on("llm/model-changed", function(ev)
			if type(ev) == "table" and ev.model and not ev.params_only then
				require("commands.effort").on_model_changed(ctx, ev.model)
			end
		end)
	end)
end

return M
