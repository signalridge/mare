-- permissions.prompt: the `sandbox` system prompt section (SPEC §5.9, dsh): the current level
-- and writable roots, what the preset already allows, plus the nudge dsh found necessary —
-- without it models often skip a needed change instead of trying the tool. Part of the
-- `permissions` plugin (plugins/permissions.lua), loaded at the end of its apply (SPEC §3.2.1).
return function(D)
	local ctx, P = D.ctx, D.P
	-- permissions doesn't depend on context: registered through mare_lib.prompt_section (now if
	-- context is up, and again for each new provider of it); context rebuilds the prompt on
	-- permission/changed and sandbox/changed
	require("mare_lib").prompt_section(ctx, {
		name = "sandbox",
		order = 10010,
		interpolate = false, -- writable roots and hosts are paths and names: verbatim
		text = function()
			local p = mare.proc.sandbox.current()
			if not p then
				return nil
			end
			-- what the current preset already allows, item by item (SPEC §5.9 parts 2.5 and three):
			-- the model must not request what it already has (e.g. network under auto)
			local lines = {}
			lines[#lines + 1] = "Sandbox: " .. p.level .. " (permission preset: " .. tostring(P.preset) .. ")"
			lines[#lines + 1] = "Already allowed without asking:"
			lines[#lines + 1] = "- reading files"
			if p.level == "danger-full-access" then
				lines[#lines + 1] = "- writing anywhere"
			elseif p.level == "workspace-write" then
				lines[#lines + 1] = "- writing inside: " .. table.concat(p.roots or {}, ", ")
			end
			local net = p.network
			if net == true then
				lines[#lines + 1] = "- network access (open)"
			elseif type(net) == "table" and net.default == "allow" then
				lines[#lines + 1] = "- network access, except: " .. table.concat(net.deny or {}, ", ")
			elseif type(net) == "table" and #(net.allow or {}) > 0 then
				lines[#lines + 1] = "- network access to: " .. table.concat(net.allow, ", ")
			end
			lines[#lines + 1] = "Not allowed by this sandbox:"
			if p.level == "read-only" then
				lines[#lines + 1] = "- writing files"
			elseif p.level == "workspace-write" then
				lines[#lines + 1] = "- writing outside the directories above"
			end
			if net == false or net == nil then
				lines[#lines + 1] = "- network access (blocked)"
			elseif type(net) == "table" and net.default ~= "allow" then
				lines[#lines + 1] = "- network access to other hosts"
			end
			if #lines > 0 and lines[#lines] == "Not allowed by this sandbox:" then
				lines[#lines] = nil
			end
			-- SPEC §5.9 part three: deny first, then request (dsh bash-sandbox; Codex on_request.md)
			lines[#lines + 1] = "Commands run inside this sandbox. Never request what is already allowed above "
				.. "(for example network access when it is open). Reading files, and writing inside the "
				.. "writable directories, never need extra permission: just run the command. Don't request "
				.. "permissions in advance. Only after the sandbox denies a command the task needs, retry that "
				.. "exact command with sandbox_permissions set to the narrowest scope the denial names "
				.. '(network:<host> or write:<path>; "all" only if nothing narrower works) and a '
				.. "justification. Don't give up on a necessary change because of the sandbox."
			return table.concat(lines, "\n")
		end,
	})
end
