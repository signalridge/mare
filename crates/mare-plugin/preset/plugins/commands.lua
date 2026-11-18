-- commands: slash-command registry + basic commands. Names and aliases follow Claude Code /
-- Kimi Code (/help /exit /model /status /init /copy /export /config …); input starting with `/`
-- is routed here. Aliases resolve to their target and stay out of /help and completion.

return {
	name = "commands",
	-- in the minimal plugin set (`plugins.preset = "minimal"`, SPEC §5.8.2)
	tags = { "minimal" },
	provide = { "commands" },
	cordis = true,
	-- task: ctx:spawn; kernel: /plugins, /reload, /doctor, /status; llm, theme and session are
	-- read when they are up (ctx:get), and registrations into them come from followers
	inject = { "bus", "task", "kernel" },
	config_schema = {
		model_picker_key = {
			type = "string",
			default = "<M-p>",
			desc = "Open the model picker without touching the input draft (Claude Code: Alt+P).",
		},
		-- switch to the next favorite model (`mare.o.favorite_models`), else the next recently
		-- used one, without opening the picker (SPEC §6.8)
		model_cycle_key = {
			type = "string",
			default = "<M-m>",
			desc = "Switch to the next favorite (else recently used) model without opening the picker.",
		},
		effort_down_key = {
			type = "string",
			default = "<M-,>",
			desc = "One supported reasoning-effort level down (Codex Alt+,).",
		},
		effort_up_key = {
			type = "string",
			default = "<M-.>",
			desc = "One supported reasoning-effort level up (Codex Alt+.).",
		},
		-- more model parameters on keys: { ["<M-v>"] = "verbosity" } cycles a `cycleable`
		-- parameter of the current model through its options (llm:cycle_param)
		param_cycle_keys = {
			type = "map",
			default = {},
			desc = "Key to model parameter name that cycles through its options.",
		},
	},
	apply = function(ctx, cfg)
		local reg = require("commands.registry").create(ctx)
		require("commands.completion").register(ctx, reg.commands)
		require("commands.builtins").register(ctx, reg.commands, reg.stacks, reg.registry)
		require("commands.keymaps").register(ctx, cfg, reg.commands)
	end,
}
