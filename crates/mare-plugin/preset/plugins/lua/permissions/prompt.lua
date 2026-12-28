-- permissions.prompt: the `sandbox` system prompt section: the current level
-- and writable roots, what the preset already allows, plus the nudge so models try a needed
-- change instead of skipping it. Part of the `permissions` plugin (plugins/permissions.lua),
-- loaded at the end of its apply.
return function(D)
	local ctx, P = D.ctx, D.P
	-- bwrap mounts a private tmpfs on /tmp in every confined shell (the host /tmp the file tools
	-- write stays unbound). The backend is probed once per process: look it up lazily, once.
	local private_tmp
	local function bwrap_private_tmp()
		if private_tmp == nil then
			local ok, caps = pcall(mare.proc.sandbox.capabilities)
			private_tmp = ok and type(caps) == "table" and caps.mechanism == "bwrap"
		end
		return private_tmp
	end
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
			-- what the current preset already allows, item by item:
			-- the model must not request what it already has (e.g. network under auto)
			local lines = {}
			lines[#lines + 1] = "Sandbox: " .. p.level .. " (permission preset: " .. tostring(P.preset) .. ")"
			lines[#lines + 1] = "Already allowed without asking:"
			local restricted_reads = p.restrict_read or #(p.deny_read or {}) > 0
			if p.restrict_read then
				local roots = D.copy(p.readable or {})
				if not p.reads_pinned then
					for _, path in ipairs(p.roots or {}) do
						table.insert(roots, path)
					end
				end
				lines[#lines + 1] = #roots > 0
						and ("- reading system paths and configured roots: " .. table.concat(roots, ", "))
					or "- reading system paths only"
			elseif #(p.deny_read or {}) > 0 then
				lines[#lines + 1] = "- reading files, except configured deny_read paths"
			else
				lines[#lines + 1] = "- reading files"
			end
			if p.level == "danger-full-access" then
				lines[#lines + 1] = "- writing anywhere"
			elseif p.level == "workspace-write" then
				lines[#lines + 1] = "- writing inside: " .. table.concat(p.roots or {}, ", ")
				if p.exclude_slash_tmp ~= true and bwrap_private_tmp() then
					lines[#lines + 1] = "- In sandboxed commands /tmp is a private mount for each shell and is deleted when "
						.. "that shell ends. Files that read, write and edit put in /tmp are generally not visible to "
						.. "commands, and files commands write there do not reach the host. The persistent shell keeps "
						.. "its /tmp across calls, but background jobs, workdir/tty/stdin calls, fresh-shell calls and "
						.. "other agents' shells start with a fresh one. Put files that must outlive one command, or be "
						.. "shared with file tools, in the workspace."
				end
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
			if p.restrict_read then
				lines[#lines + 1] = "- reading outside the allowed read roots"
			end
			if #(p.deny_read or {}) > 0 then
				lines[#lines + 1] = "- reading deny_read paths: " .. table.concat(p.deny_read, ", ")
			end
			if net == false or net == nil then
				lines[#lines + 1] = "- network access (blocked)"
			elseif type(net) == "table" and net.default ~= "allow" then
				lines[#lines + 1] = "- network access to other hosts"
			end
			if #lines > 0 and lines[#lines] == "Not allowed by this sandbox:" then
				lines[#lines] = nil
			end
			-- deny first, then request
			lines[#lines + 1] =
				"Approved additional rights are announced in conversation history and expire at their returned turn/session scope."
			lines[#lines + 1] = "Commands run inside this sandbox. Never request what is already allowed above "
				.. "(for example network access when it is open). "
				.. (restricted_reads and "Read restrictions above remain in force. Writing inside the writable directories never needs extra permission. " or "Reading files, and writing inside the writable directories, never need extra permission: just run the command. ")
				.. "Don't request "
				.. "permissions in advance. Only after the sandbox denies a command the task needs, retry that "
				.. "exact command with sandbox_permissions set to the narrowest scope the denial names "
				.. '(network:<host> or write:<path>; "all" only if nothing narrower works) and a '
				.. "justification. After an access denial, request_permissions can request the required read/write/network rights "
				.. "for this turn or session. It may grant a subset: use only the returned additional rights. It cannot override deny_read "
				.. "or a denied tool call. Don't give up on a necessary change because of the sandbox."
			return table.concat(lines, "\n")
		end,
	})

	-- Announce transient turn/session capability grants in conversation history rather than
	-- mutating the static `sandbox` system prompt section, keeping prompt caches warm.
	-- Defer registering the step participant until the first turn or grant so startup keeps
	-- the cold `agent.step` submodule unloaded.
	ctx:inject({ "agent" }, function(sub)
		if not sub.agent.step_participant then
			return
		end
		local registered = false
		local function ensure_participant()
			if registered then
				return
			end
			registered = true
			sub.agent:step_participant("permissions.grants", function(previous)
				local turn_inc = D.request.valid_store(P.approved.turn)
				local sess_inc = D.request.valid_store(P.approved.session)
				local turn_text = D.escalation.inc_empty(turn_inc) and "" or D.escalation.inc_text(turn_inc)
				local session_text = D.escalation.inc_empty(sess_inc) and "" or D.escalation.inc_text(sess_inc)
				if previous == nil and turn_text == "" and session_text == "" then
					return nil
				end
				if previous ~= nil and previous.turn == turn_text and previous.session == session_text then
					return nil
				end
				local parts = {}
				if turn_text ~= "" then
					parts[#parts + 1] = "turn: " .. turn_text
				end
				if session_text ~= "" then
					parts[#parts + 1] = "session: " .. session_text
				end
				local notice = #parts > 0
						and ("<system-reminder>Active transient permission grants (beyond baseline sandbox): " .. table.concat(
							parts,
							"; "
						) .. ".</system-reminder>")
					or "<system-reminder>Transient permission grants expired; only the baseline sandbox applies.</system-reminder>"
				return {
					state = { turn = turn_text, session = session_text },
					disclosures = {
						{
							source = "permissions.grants",
							text = notice,
						},
					},
				}
			end, { output = "transaction", failure_policy = "defer" })
		end
		sub:on("turn/started", ensure_participant)
		sub:on("tool/authorized", ensure_participant)
	end)
end
