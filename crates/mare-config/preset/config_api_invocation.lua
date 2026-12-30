-- Core options that take effect before init.lua runs (`--set` or `MARE_<OPTION>` only), merged into the
-- `mare.options` registry by config_api.lua when it builds the registry.

return function()
	return {
		watchdog_ms = {
			invocation_only = true,
			invocation_note = "the watchdog starts before init.lua",
			type = "integer",
			min = 0,
			default = 10000,
			desc = "per-callback limit for Lua that never yields (ms). CLI/env only: --set watchdog_ms=… or MARE_WATCHDOG_MS (the watchdog starts before init.lua, so a value written in init.lua has no effect)",
		},
		lua_memory_mb = {
			invocation_only = true,
			invocation_note = "the VM memory limit is applied before init.lua",
			type = "integer",
			min = 0,
			default = 512,
			desc = "Lua VM memory limit in MiB (0 disables the limit). CLI/env only: --set lua_memory_mb=… or MARE_LUA_MEMORY_MB (the VM memory limit is applied before init.lua, so a value written in init.lua has no effect)",
		},
	}
end
