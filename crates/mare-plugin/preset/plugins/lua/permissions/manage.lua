-- permissions.manage: the permission rules and this session's approvals and grants as one list of
-- entries, and the revoke of one; part of the `permissions` plugin (plugins/permissions.lua),
-- loaded the first time `/permission rules` opens. Rendering and questions are in
-- permissions.manage_ui.

---@class permissions.Entry
---@field id string "<source>:<n>", stable within one listing
---@field source "file"|"session_rule"|"session_call"|"grant_session"|"grant_turn"|"config"|"plugin"
---@field label string one sanitized line
---@field lifetime string where it applies, or where to change it when it can't be revoked here
---@field removable boolean
---@field ref any what revoke acts on: the rule, the approval, or one granted right

---@class permissions.Right
---@field kind "read"|"write"|"network"
---@field value string|true true: the whole network

local LABEL_CHARS = 200

return function(D)
	local lib, shared, P, copy = D.lib, D.shared, D.P, D.copy
	local M = {}

	--- a value as one bounded, sanitized line
	local function line(value)
		local text = type(value) == "string" and value or mare.json.encode(value)
		return (lib.truncate_utf8(lib.sanitize_label(text), { max_chars = LABEL_CHARS, suffix = "…" }))
	end

	--- what a rule matches, from its fields: a hand-edited file can hold anything
	function M.rule_label(rule)
		if not D.rules.validate_source({ rule }) then
			return "invalid rule " .. line(rule)
		end
		local text
		if rule.argv then
			text = ("%s `%s`"):format(rule.decision, table.concat(rule.argv, " "))
		elseif rule.path or rule.op then
			text = ("%s `%s` of %s"):format(
				rule.decision,
				rule.op or "any access",
				rule.path and ("`" .. rule.path .. "`") or "any path"
			)
			if rule.tool then
				text = ("%s by `%s`"):format(text, rule.tool)
			end
		else
			text = ("%s tool `%s`"):format(rule.decision, rule.tool)
		end
		if rule.scope then
			text = text .. " · scope " .. rule.scope
		end
		if rule.env then
			text = text .. " · env " .. rule.env
		end
		if rule.cwd then
			text = text
				.. " · cwd "
				.. (rule.env and rule.env ~= "local" and rule.cwd or mare.ui.display_path(rule.cwd))
		end
		return line(text)
	end

	--- how long and where a remembered rule applies
	function M.rule_lifetime(rule)
		if type(rule) == "table" and rule.env then
			return rule.cwd and ("every session on " .. rule.env .. ", this cwd only")
				or ("every session on " .. rule.env)
		end
		return type(rule) == "table" and rule.cwd and "every session, this cwd only" or "every session, every project"
	end

	local function call_label(approval)
		local text = line(("`%s` %s"):format(approval.tool, approval.text))
		if approval.scope then
			text = text .. " · scope " .. approval.scope
		end
		local where = approval.env and (approval.env .. ":" .. tostring(approval.cwd))
			or mare.ui.display_path(approval.cwd)
		return text .. " · cwd " .. line(where)
	end

	--- the rights an approved store holds, one per read path, write path and network value
	---@return permissions.Right[]
	local function rights(store)
		---@type permissions.Right[]
		local out = {}
		local seen = {}
		---@param kind "read"|"write"|"network"
		---@param value string|true
		local function add(kind, value)
			local id = kind .. "\0" .. tostring(value)
			if not seen[id] then
				seen[id] = true
				out[#out + 1] = { kind = kind, value = value }
			end
		end
		if store.network == true then
			add("network", true)
		else
			for _, host in ipairs(store.network or {}) do
				add("network", host)
			end
		end
		for _, kind in ipairs({ "read", "write" }) do
			for _, path in ipairs(store[kind] or {}) do
				add(kind, path)
			end
		end
		return out
	end

	local function right_label(right)
		if right.value == true then
			return right.kind
		end
		local value = right.kind == "network" and right.value or mare.ui.display_path(right.value)
		return line(right.kind .. " " .. value)
	end

	--- every field of an entry's rule as "key: value" lines, unknown fields included
	---@param entry permissions.Entry
	---@return string[]
	function M.fields(entry)
		if type(entry.ref) ~= "table" then
			return { line(entry.ref) }
		end
		local out = {}
		for k, v in pairs(entry.ref) do
			out[#out + 1] = lib.sanitize_label(k) .. ": " .. line(v)
		end
		table.sort(out)
		return out
	end

	--- the rules, approvals and grants in effect now, and why the rules file can't be read (nil
	--- when it can)
	---@return permissions.Entry[], string?
	function M.list()
		shared.refresh()
		---@type permissions.Entry[]
		local out = {}
		local function add(source, label, lifetime, ref)
			out[#out + 1] = {
				id = source .. ":" .. (#out + 1),
				source = source,
				label = label,
				lifetime = lifetime,
				removable = source ~= "config" and source ~= "plugin",
				ref = ref,
			}
		end
		local function add_rules(source, rules, lifetime)
			for _, rule in ipairs(rules) do
				add(source, M.rule_label(rule), lifetime or M.rule_lifetime(rule), rule)
			end
		end
		add_rules("file", shared.list())
		add_rules("session_rule", P.session_rules, "this session")
		local calls = {}
		for _, approval in pairs(P.session_cache) do
			-- one that added a grant is listed as that grant and ends with it (revoke_right)
			if not approval.granted then
				calls[#calls + 1] = { label = call_label(approval), approval = approval }
			end
		end
		table.sort(calls, function(a, b)
			return a.label < b.label
		end)
		for _, call in ipairs(calls) do
			add("session_call", call.label, "this session", call.approval)
		end
		for _, kind in ipairs({ "session", "turn" }) do
			for _, right in ipairs(rights(P.approved[kind])) do
				add("grant_" .. kind, right_label(right), "this " .. kind, right)
			end
		end
		add_rules("config", D.cfg.rules or {}, "set in your configuration; edit it there")
		for _, rules in ipairs(D.plugin_rules) do
			local owner = lib.sanitize_label(D.plugin_rule_owner[rules] or "unknown")
			add_rules("plugin", rules, ("added by plugin `%s`; disable the plugin to remove it"):format(owner))
		end
		return out, shared.error
	end

	--- drop one right from the "session" or "turn" store. -> {} | nil, "gone"
	local function revoke_right(kind, right)
		local store = copy(P.approved[kind])
		local found = false
		if right.value == true then
			found = store[right.kind] == true
			store[right.kind] = nil
		elseif type(store[right.kind]) == "table" then
			local kept = {}
			for _, value in ipairs(store[right.kind]) do
				if value == right.value then
					found = true
				else
					kept[#kept + 1] = value
				end
			end
			store[right.kind] = #kept > 0 and kept or nil
		end
		if not found then
			return nil, "gone"
		end
		P.approved[kind] = D.escalation.inc_empty(store) and {} or store
		if kind == "session" then
			-- left behind, an approval would allow its call again, past a rule that asks, once
			-- another grant covers the same access
			for key, approval in pairs(P.session_cache) do
				if approval.granted then
					P.session_cache[key] = nil
				end
			end
		end
		return {}
	end

	-- source -> remove what the entry stands for: the audit record's fields | nil, "gone" | nil, err
	local REVOKE = {
		file = function(entry)
			local rule = entry.ref
			local ok, err = shared.remove(rule)
			if not ok then
				return nil, err
			end
			local fields = type(rule) == "table" and rule or {}
			local argv = type(fields.argv) == "table" and lib.is_dense_list(fields.argv) and fields.argv or nil
			return {
				tool = fields.tool,
				command = argv and table.concat(argv, " "),
				scope = fields.scope,
				rule = rule,
			}
		end,
		session_rule = function(entry)
			for i, rule in ipairs(P.session_rules) do
				if rawequal(rule, entry.ref) then
					table.remove(P.session_rules, i)
					return { tool = rule.tool, rule = rule }
				end
			end
			return nil, "gone"
		end,
		session_call = function(entry)
			local found = false
			for key, approval in pairs(P.session_cache) do
				if rawequal(approval, entry.ref) then
					P.session_cache[key] = nil
					found = true
				end
			end
			if not found then
				return nil, "gone"
			end
			return { tool = entry.ref.tool, scope = entry.ref.scope }
		end,
		grant_session = function(entry)
			return revoke_right("session", entry.ref)
		end,
		grant_turn = function(entry)
			return revoke_right("turn", entry.ref)
		end,
	}

	--- revoke a removable entry. -> true | nil, "gone" (nothing changed) | nil, err (nothing changed)
	---@param entry permissions.Entry
	---@return true?, string?
	function M.revoke(entry)
		local record, err = REVOKE[entry.source](entry)
		if not record then
			return nil, err
		end
		D.bump_policy_revision()
		record.source, record.label, record.lifetime = entry.source, entry.label, entry.lifetime
		D.record("revoke", record)
		return true
	end

	return M
end
