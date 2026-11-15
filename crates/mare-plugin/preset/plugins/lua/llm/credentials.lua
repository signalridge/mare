-- llm.credentials: credential sources, login hints, login status and status lines;
-- part of the `llm` plugin (plugins/llm.lua), loaded at the start of its apply (SPEC §3.2.1).
local lib = require("mare_lib")

return function(D)
	local providers, state, llm = D.providers, D.state, D.llm
	local read_auth = D.auth_store.read_auth
	local provider_cfg, is_env_name, known_envs = D.api_keys.provider_cfg, D.api_keys.is_env_name, D.api_keys.known_envs

	---------------------------------------------------------------------------
	-- login, logout and credential status (SPEC §3.3.2)
	---------------------------------------------------------------------------
	--- an account or key shown masked: "ab***@example.com", "sk-…1234"
	local function mask(s)
		s = tostring(s or "")
		local u, d = s:match("^([^@]*)@(.+)$")
		if u then
			return u:sub(1, 2) .. "***@" .. d
		end
		if #s <= 8 then
			return "****"
		end
		return s:sub(1, 3) .. "…" .. s:sub(-4)
	end
	--- auth.json keys a provider owns (`auth_keys`; default its own name): logging out of
	--- `openai` removes the API key and the ChatGPT login (`openai-codex`)
	local function auth_keys(name)
		local p = providers[name]
		return (p and p.auth_keys) or { name }
	end
	--- credential_sources(provider) -> every credential present for it, the one in use first:
	--- { source, kind = "oauth"|"api_key"|"command", account?, expires?, key?, active }.
	--- Never runs a key command. Stored logins beat environment variables (SPEC §3.3.1); the
	--- rest are listed as overridden so `/status` and `mare doctor` can say so.
	function llm.credential_sources(_, _, name)
		local p = providers[name]
		local auth = read_auth() or {}
		local out = {}
		local function add(e)
			e.active = #out == 0
			out[#out + 1] = e
		end
		-- an OAuth login the provider prefers over any key (ChatGPT for openai)
		local ok_key = p and p.oauth_key
		local o = ok_key and auth[ok_key]
		if type(o) == "table" and (o.access or o.refresh) then
			add({
				source = "auth.json (" .. ok_key .. ")",
				kind = "oauth",
				key = ok_key,
				account = (o.email and mask(o.email)) or (o.account_id and mask(o.account_id)) or nil,
				expires = tonumber(o.expires),
			})
		end
		local k = provider_cfg(name).api_key
		if type(k) == "table" and k.cmd then
			add({ source = "init.lua command (" .. tostring(k.cmd[1] or "?") .. ")", kind = "command" })
		elseif is_env_name(k) then
			local v = mare.env(k)
			if v and v ~= "" then
				add({ source = "env " .. k .. " (init.lua)", kind = "api_key", account = mask(v) })
			end
		elseif type(k) == "string" and k ~= "" then
			add({ source = "init.lua", kind = "api_key", account = mask(k) })
		end
		for _, key in ipairs(auth_keys(name)) do
			local a = auth[key]
			if key ~= ok_key and type(a) == "table" and (a.key or a.access or a.refresh) then
				add({
					source = key == name and "auth.json" or ("auth.json (" .. key .. ")"),
					kind = a.key and "api_key" or "oauth",
					key = key,
					account = (a.key and mask(a.key)) or (a.email and mask(a.email)) or nil,
					expires = tonumber(a.expires),
				})
			end
		end
		for _, e in ipairs(known_envs[name] or {}) do
			local v = mare.env(e)
			if v and v ~= "" then
				add({ source = "env " .. e, kind = "api_key", account = mask(v) })
			end
		end
		return out
	end

	local function how_to_login(name)
		local hint = provider_cfg(name).login_hint
		if type(hint) == "string" and hint ~= "" then
			return hint
		end
		local envs = known_envs[name] or {}
		local login = mare.mode == "tui" and ("/login " .. name) or ("`mare login " .. name .. "`")
		if #envs > 0 then
			return ("run %s or set %s"):format(login, table.concat(envs, " / "))
		end
		return "run " .. login
	end
	-- shared by the llm modules; not part of the service
	D.how_to_login = how_to_login

	--- login_status() -> one row per provider: { provider, label, logged_in, method, account,
	--- expires, source, overridden = { source, ... }, hint }
	local function login_status(caller)
		local rows = {}
		for _, p in ipairs(llm.providers(llm, caller)) do
			-- asking the provider first registers its default variable names
			local configured = p.is_configured and p.is_configured()
			local srcs = llm.credential_sources(llm, caller, p.name)
			local a = srcs[1]
			local row = {
				provider = p.name,
				label = p.label or p.name,
				logged_in = a ~= nil or (p.no_key == true),
				no_key = p.no_key == true or nil,
				overridden = {},
			}
			if a then
				row.method = a.kind == "oauth" and (p.oauth_label or "OAuth")
					or (a.kind == "command" and "key command" or "API key")
				row.account = a.account
				row.expires = a.expires
				row.source = a.source
				for i = 2, #srcs do
					row.overridden[#row.overridden + 1] = srcs[i].source
				end
			elseif not p.no_key and configured then
				-- configured some other way (the provider's own options): say so, don't guess
				row.logged_in, row.method = true, "configured"
			end
			if not row.logged_in then
				row.hint = how_to_login(p.name)
			end
			rows[#rows + 1] = row
		end
		return rows
	end
	--- status_lines() -> human-readable login status, one line per provider (/status, `mare
	--- login status`, doctor), plus a warning line for every overridden source
	function llm.status_lines(_, caller)
		local out = {}
		for _, r in ipairs(login_status(caller)) do
			local line
			if r.no_key then
				line = ("%s: no key needed"):format(r.provider)
			elseif r.logged_in then
				local bits = {}
				if r.account then
					bits[#bits + 1] = r.account
				end
				if r.source then
					bits[#bits + 1] = r.source
				end
				if r.expires then
					local left = r.expires - mare.task.now()
					bits[#bits + 1] = left > 0 and ("expires " .. os.date("%Y-%m-%d %H:%M", r.expires // 1000))
						or "expired (refreshed on the next request)"
				end
				line = ("%s: %s%s"):format(
					r.provider,
					r.method,
					#bits > 0 and (" (" .. table.concat(bits, ", ") .. ")") or ""
				)
			else
				line = ("%s: not logged in — %s"):format(r.provider, r.hint)
			end
			out[#out + 1] = { text = line, provider = r.provider, logged_in = r.logged_in }
			if #r.overridden > 0 then
				out[#out + 1] = {
					text = ("  ⚠ %s also has %s — not used while %s is set (stored logins win; /logout %s to use it)"):format(
						r.provider,
						table.concat(r.overridden, ", "),
						r.source or "the first",
						r.provider
					),
					provider = r.provider,
					warning = true,
				}
			end
		end
		return out
	end

	--- has_credentials() -> true when some provider can be used: a credential (key, login,
	--- key command), or the current model's provider is keyless or has no login of its own
	--- (onboarding trigger)
	function llm.has_credentials(_, caller)
		for _, p in ipairs(llm.providers(llm, caller)) do
			if not p.no_key and (not p.is_configured or p.is_configured()) then
				return true
			end
		end
		-- the current model's provider needs no key, or can't be logged into from mare
		-- (plugin-defined providers): the guide couldn't help
		local cur = state.model and llm.resolve(llm, caller, state.model)
		local p = cur and providers[cur.provider]
		return p ~= nil and (p.no_key == true or not p.login)
	end

	--- auth_status(provider?) -> JSON-safe masked credential status without secrets
	function llm.auth_status(self, caller, provider_name)
		if provider_name ~= nil and (type(provider_name) ~= "string" or provider_name == "") then
			lib.fail("invalid_arguments", "provider must be a non-empty string")
		end
		local rows = {}
		local matched = false
		for _, r in ipairs(login_status(caller)) do
			if provider_name == nil or r.provider == provider_name then
				matched = true
				local overridden = {}
				for _, s in ipairs(r.overridden or {}) do
					overridden[#overridden + 1] = s
				end
				rows[#rows + 1] = {
					provider = r.provider,
					label = r.label,
					logged_in = r.logged_in == true,
					no_key = r.no_key,
					method = r.method,
					account = r.account,
					expires = r.expires,
					source = r.source,
					overridden = mare.json.array(overridden),
					hint = r.hint,
				}
			end
		end
		if provider_name ~= nil and not matched then
			lib.fail("llm.unknown_provider", "unknown provider: " .. provider_name)
		end
		return {
			providers = mare.json.array(rows),
			has_credentials = self:has_credentials(caller) == true,
		}
	end

	--- list_providers() -> {data = masked login status per provider}
	function llm.list_providers(self, caller)
		return { data = self:auth_status(caller).providers }
	end

	return { auth_keys = auth_keys }
end
