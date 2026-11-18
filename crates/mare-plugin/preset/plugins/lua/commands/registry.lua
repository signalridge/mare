-- commands.registry: slash-command stack registry and `commands` service;
-- part of the `commands` plugin (plugins/commands.lua).
local avail = require("commands.availability")

local M = {}

local function validate_availability(name, def)
	local list = def.availability
	if list ~= nil and type(list) ~= "table" then
		list = { list }
	end
	for _, c in ipairs(list or {}) do
		if not avail.AVAILABILITY[c] then
			error(
				('command /%s: availability must be "always", "idle", "session" or "main" (or a list), not %s'):format(
					name,
					tostring(c)
				),
				3
			)
		end
	end
	if type(list) == "table" and #list == 0 and next(list) ~= nil then
		error(("command /%s: availability must be a list of conditions"):format(name), 3)
	end
end

function M.create(ctx)
	local cordis = require("cordis")
	-- name -> stack of definitions; disposing an override restores the previous command
	local stacks = {}
	local registry = setmetatable({}, {
		__index = function(_, name)
			local st = stacks[name]
			return st and st[#st] or nil
		end,
	})

	-- a mare.Service (SPEC 3.2, CK-3): inside a method `self.ctx` is the caller, so a command
	-- registration is an effect of the registering plugin's fiber
	local Commands = cordis.class("Commands", mare.Service)
	function Commands:constructor(owner)
		Commands.super.constructor(self, owner, "commands")
	end

	--- register(name, {description, run=function(args_string), complete=function(prefix) -> items,
	---   availability = "always"|"idle"|"session"|"main" or a list of them})
	function Commands:register(name, def)
		validate_availability(name, def)
		def.name = name
		stacks[name] = stacks[name] or {}
		local st = stacks[name]
		table.insert(st, def)
		-- the release is the effect's disposer (ck2-interface §14.x): idempotent, the removal runs once
		return self.ctx:effect(function()
			return function()
				local i = table.find(st, def)
				if i then
					table.remove(st, i)
				end
				if #st == 0 and stacks[name] == st then
					stacks[name] = nil
				end
			end
		end, "command /" .. name)
	end

	--- alias(name, target): `/name` runs `/target` (hidden from listings)
	function Commands:alias(name, target)
		return self:register(name, {
			alias_of = target,
			description = "alias of /" .. target,
			-- the target's availability applies (checked when the target runs)
			run = function(args)
				local d = registry[target]
				if not d then
					error("unknown command /" .. target)
				end
				local why = avail.refuse(ctx, name, d)
				if why then
					return { ok = false, message = why }
				end
				return d.run(args)
			end,
		})
	end

	function Commands:get(name)
		return registry[name]
	end

	function Commands:list()
		local out = {}
		for _, st in pairs(stacks) do
			local d = st[#st]
			if not d.alias_of then
				out[#out + 1] = d
			end
		end
		table.sort(out, function(a, b)
			return a.name < b.name
		end)
		return out
	end

	local function parse_command_line(line)
		local name, args = string.match(line or "", "^/([^/%s]+)(.*)$")
		if not name or not (args == "" or string.find(args, "^%s")) then
			return nil
		end
		return name, args
	end

	--- run("/name args") -> true if handled, plus settled result table when handled
	function Commands:run(line)
		local name, args = parse_command_line(line)
		if not name or not args then
			return false
		end
		-- arguments never carry the surrounding blanks (a trailing space after a completion,
		-- a pasted newline): `/thinking high ` is `/thinking high`
		args = string.match(args, "^%s*(.-)%s*$")
		local def = registry[name]
		-- an alias whose target is not registered is an unknown command (e.g. /permissions
		-- without the permissions plugin)
		local function missing()
			return not def or (def.alias_of ~= nil and not registry[def.alias_of])
		end
		-- CK-2 §13: a command of a plugin with `startup = "deferred"` may not be registered yet
		if missing() and mare.plugins and mare.plugins.deferred and mare.plugins.deferred() then
			mare.plugins.wait_deferred()
			def = registry[name]
		end
		if missing() then
			local msg = "Unknown command: /" .. name
			ui.notify(msg, "warning")
			return true, { ok = false, message = msg }
		end
		local why = avail.refuse(ctx, name, def)
		if why then
			return true, { ok = false, message = why }
		end
		local ok, res, extra = pcall(def.run, args)
		if not ok then
			local msg = "/" .. name .. ": " .. tostring(res)
			ui.notify(msg, "error")
			return true, { ok = false, message = msg }
		end
		return true, avail.normalize_result(res, extra)
	end

	--- local_only(line) -> true when the command must only run from the TUI's own input
	--- (`def.local_only`, e.g. /lua): RPC `command.run` and peer connections refuse it
	function Commands:local_only(line)
		local name = parse_command_line(line)
		local def = name and registry[name]
		return def ~= nil and def.local_only == true
	end

	local commands = Commands.new(ctx)
	return { commands = commands, stacks = stacks, registry = registry }
end

return M
