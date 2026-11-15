-- commands: slash-command registry + basic commands. Names and aliases follow Claude Code /
-- Kimi Code (/help /exit /model /status /init /copy /export /config …); input starting with `/`
-- is routed here. Aliases resolve to their target and stay out of /help and completion.

return {
	name = "commands",
	-- in the minimal plugin set (`plugins.preset = "minimal"`, SPEC §5.8.2)
	tags = { "minimal" },
	provide = { "commands" },
	optional = { "llm", "theme" },
	config = {
		-- open the model picker without touching the input draft (Claude Code: Alt+P)
		model_picker_key = "<M-p>",
		-- switch to the next favorite model (`mare.o.favorite_models`), else the next recently
		-- used one, without opening the picker (SPEC §6.8)
		model_cycle_key = "<M-m>",
		-- one supported reasoning-effort level down / up (Codex Alt+, / Alt+.)
		effort_down_key = "<M-,>",
		effort_up_key = "<M-.>",
		-- more model parameters on keys: { ["<M-v>"] = "verbosity" } cycles a `cycleable`
		-- parameter of the current model through its options (llm:cycle_param)
		param_cycle_keys = {},
	},
	apply = function(ctx, cfg)
		local reg = require("commands.registry").create(ctx)
		require("commands.completion").register(ctx, reg.commands)
		require("commands.builtins").register(ctx, reg.commands, reg.stacks, reg.registry)
		require("commands.keymaps").register(ctx, cfg, reg.commands)
	end,
}
