-- permissions.manage: the permission rules in effect as one list of entries, and the revoke of a
-- remembered one; part of the `permissions` plugin (plugins/permissions.lua), loaded the first
-- time `/permission rules` opens. Rendering and questions are in permissions.manage_ui.

---@class permissions.Entry
---@field id string "<source>:<n>", stable within one listing
---@field source "file"|"config"|"plugin"
---@field label string one sanitized line
---@field lifetime string where it applies, or where to change it when it can't be revoked here
---@field removable boolean
---@field ref any what revoke acts on: the rule

local LABEL_CHARS = 200

return function(D)
	local lib, shared = D.lib, D.shared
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
		if rule.cwd then
			text = text .. " · cwd " .. mare.ui.display_path(rule.cwd)
		end
		return line(text)
	end

	--- how long and where a remembered rule applies
	function M.rule_lifetime(rule)
		return type(rule) == "table" and rule.cwd and "every session, this cwd only" or "every session, every project"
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

	--- the rules in effect now, and why the rules file can't be read (nil when it can)
	---@return permissions.Entry[], string?
	function M.list()
		shared.refresh()
		---@type permissions.Entry[]
		local out = {}
		local function add(source, rules, lifetime)
			for _, rule in ipairs(rules) do
				out[#out + 1] = {
					id = source .. ":" .. (#out + 1),
					source = source,
					label = M.rule_label(rule),
					lifetime = lifetime or M.rule_lifetime(rule),
					removable = source == "file",
					ref = rule,
				}
			end
		end
		add("file", shared.list())
		add("config", D.cfg.rules or {}, "set in your configuration; edit it there")
		for _, rules in ipairs(D.plugin_rules) do
			local owner = lib.sanitize_label(D.plugin_rule_owner[rules] or "unknown")
			add("plugin", rules, ("added by plugin `%s`; disable the plugin to remove it"):format(owner))
		end
		return out, shared.error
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
		record.source = entry.source
		D.record("revoke", record)
		return true
	end

	return M
end
