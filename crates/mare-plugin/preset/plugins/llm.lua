-- llm: provider registry, model catalog, effort levels, request retry.
--
-- Message format (provider-agnostic, pi-style):
--   user:        {role="user", content={ {type="text", text=...}, {type="image", data=, mime=} }}
--   assistant:   {role="assistant", content={ {type="thinking", text=, signature=}, {type="text", text=},
--                  {type="tool_call", id=, name=, arguments={...}} }, usage={input,output,cache_read,cache_write},
--                  stop_reason="stop"|"tool_use"|"length"|"error"|"aborted", error=, model=, provider=}
--   tool_result: {role="tool_result", tool_call_id=, tool_name=, content={ {type="text", text=} }, is_error=}
--
-- Provider contract: provider.stream(req, sink) -> assistant message
--   req  = {model, system, messages, tools, effort, cancel, session_id, max_tokens}
--   sink = function(ev) with ev.type in text_delta | thinking_delta | tool_call_start | tool_call_delta
--   errors: error({message=, retryable=bool, status=}) (a plain string is non-retryable)

local EFFORTS = { "off", "minimal", "low", "medium", "high", "xhigh" }
local EFFORT_INDEX = {}
for i, e in ipairs(EFFORTS) do
	EFFORT_INDEX[e] = i
end

return {
	name = "llm",
	config_api = {
		--- mare.model { provider = "openai", id = "my-model", context_window = ..., cost = {...} }
		model = function(C, def)
			assert(type(def) == "table" and def.provider and def.id, "mare.model needs provider and id")
			C.models = C.models or {}
			local ref = def.provider .. "/" .. def.id
			C.models[ref] = C.models[ref] or {}
			for k, v in pairs(def) do
				if k ~= "provider" and k ~= "id" then
					C.models[ref][k] = v
				end
			end
		end,
		--- mare.provider(name, { base_url = ..., api_key = "ENV_NAME" | { cmd = {...} } | "literal" })
		provider = function(C, name, opts)
			C.providers = C.providers or {}
			C.providers[name] = C.providers[name] or {}
			for k, v in pairs(opts or {}) do
				C.providers[name][k] = v
			end
		end,
	},
	provide = { "llm" },
	config = { retries = 5, retry_base_ms = 1000, retry_max_ms = 60000 },
	apply = function(ctx, cfg)
		local providers = {}
		local models = {}
		local overrides = (mare.config.models or {})
		local state = {
			model = mare.config.model,
			effort = mare.config.effort or "medium",
		}

		local llm = {}
		llm.EFFORTS = EFFORTS

		--- runtime choices persist to state.json (never written back to init.lua; SPEC §9)
		local state_path = mare.paths.state .. "/state.json"
		local function save_state(key, value)
			if mare.mode == "child" then
				return
			end
			local cur = mare.json.decode(mare.fs.read(state_path) or "") or {}
			cur[key] = value
			mare.fs.write(state_path, mare.json.encode(cur, { pretty = true }))
		end

		local function apply_overrides(m)
			local o = overrides[m.ref]
			if o then
				for k, v in pairs(o) do
					m[k] = v
				end
			end
			return m
		end

		function llm.register_provider(_, caller, p)
			providers[p.name] = p
			for _, m in ipairs(p.models or {}) do
				m.provider = p.name
				m.ref = p.name .. "/" .. m.id
				models[m.ref] = apply_overrides(m)
			end
			-- user-defined models for this provider: [models."provider/id"]
			for ref, o in pairs(overrides) do
				local prov, id = string.match(ref, "^([^/]+)/(.+)$")
				if prov == p.name and not models[ref] then
					local m = {
						id = id,
						name = o.name or id,
						provider = prov,
						ref = ref,
						context_window = 128000,
						max_output = 16384,
					}
					models[ref] = apply_overrides(m)
				end
			end
			caller:on_dispose(function()
				providers[p.name] = nil
				for ref, m in pairs(models) do
					if m.provider == p.name then
						models[ref] = nil
					end
				end
			end)
			ctx:emit("llm/providers-changed")
		end

		function llm.provider(_, _, name)
			return providers[name]
		end
		function llm.providers(_, _)
			local out = {}
			for _, p in pairs(providers) do
				out[#out + 1] = p
			end
			table.sort(out, function(a, b)
				return a.name < b.name
			end)
			return out
		end

		function llm.models(_, _)
			local out = {}
			for _, m in pairs(models) do
				if not m.hidden then
					out[#out + 1] = m
				end
			end
			table.sort(out, function(a, b)
				return a.ref < b.ref
			end)
			return out
		end

		function llm.resolve(_, _, ref)
			if not ref or ref == "" then
				return nil
			end
			if models[ref] then
				return models[ref]
			end
			-- bare id: first match across providers
			for _, m in pairs(models) do
				if m.id == ref then
					return m
				end
			end
			local prov, id = string.match(ref, "^([^/]+)/(.+)$")
			if prov and providers[prov] then
				local p = providers[prov]
				local m = {
					id = id,
					name = id,
					provider = prov,
					ref = ref,
					context_window = p.default_context or 128000,
					max_output = p.default_max_output or 16384,
					reasoning = p.default_reasoning,
				}
				return apply_overrides(m)
			end
			return nil
		end

		function llm.current(self, caller)
			local m = self:resolve(caller, state.model)
			if not m then
				-- fall back to the first provider that reports being configured
				for _, p in ipairs(self:providers(caller)) do
					if p.default_model and (not p.is_configured or p.is_configured()) then
						m = self:resolve(caller, p.name .. "/" .. p.default_model)
						if m then
							break
						end
					end
				end
			end
			return m
		end

		--- set_model(ref, opts?) — opts.save = false: this session only (restored on resume), the
		--- default in state.json stays as it is
		function llm.set_model(self, caller, ref, opts)
			local m = self:resolve(caller, ref)
			if not m then
				error("unknown model: " .. tostring(ref))
			end
			state.model = m.ref
			if not (opts and opts.save == false) then
				save_state("model", m.ref)
			end
			ctx:emit("llm/model-changed", { model = m, effort = self:effort(caller) })
			-- user-facing event for per-model settings: mare.on("model/changed", fn) (SPEC §9.1)
			ctx:emit("model/changed", { model = m, ref = m.ref, provider = m.provider, id = m.id })
			return m
		end

		function llm.clamp_effort(_, _, model, effort)
			effort = effort or state.effort
			if not model or not model.reasoning then
				return nil
			end
			local avail = model.efforts or { "low", "medium", "high" }
			local want = EFFORT_INDEX[effort] or EFFORT_INDEX.medium
			local best, bestd = nil, math.huge
			for _, e in ipairs(avail) do
				local d = math.abs((EFFORT_INDEX[e] or 4) - want)
				-- prefer the lower level on ties
				if d < bestd or (d == bestd and (EFFORT_INDEX[e] or 0) < (EFFORT_INDEX[best] or 0)) then
					best, bestd = e, d
				end
			end
			return best
		end

		function llm.effort(self, caller)
			return self:clamp_effort(caller, self:current(caller), state.effort) or state.effort
		end
		function llm.raw_effort(_, _)
			return state.effort
		end
		function llm.set_effort(self, caller, e, opts)
			if not EFFORT_INDEX[e] then
				error("unknown effort: " .. tostring(e))
			end
			state.effort = e
			if not (opts and opts.save == false) then
				save_state("effort", e)
			end
			ctx:emit("llm/model-changed", { model = self:current(caller), effort = self:effort(caller) })
		end

		local function is_retryable(err)
			return type(err) == "table" and err.retryable
		end
		local function err_text(err)
			if type(err) == "table" then
				return err.message or mare.json.encode(err)
			end
			return tostring(err)
		end

		--- Stream a completion with retries (only before any content arrived).
		function llm.stream(self, caller, req, sink)
			local model = req.model or self:current(caller)
			if not model then
				error("no model configured — use /login and /model")
			end
			local p = providers[model.provider]
			if not p then
				error("provider not available: " .. tostring(model.provider))
			end
			req.model = model
			if req.effort == nil then
				req.effort = self:clamp_effort(caller, model, state.effort)
			end
			-- text streamed so far in the current attempt: an aborted / failed response keeps it,
			-- marked interrupted (dsh interruptedBlocks). Thinking and partial tool calls are not
			-- kept (unsigned thinking / cut-off arguments can't be replayed).
			local partial = {}
			local function partial_content()
				local out = {}
				for _, b in ipairs(partial) do
					if b.text ~= "" then
						out[#out + 1] = { type = "text", text = b.text }
					end
				end
				return out
			end
			local function failed(res, kind)
				local content = partial_content()
				return {
					role = "assistant",
					content = content,
					interrupted = #content > 0 or nil,
					stop_reason = "error",
					error = err_text(res),
					error_kind = kind or (type(res) == "table" and res.kind) or nil,
					model = model.id,
					provider = model.provider,
				}
			end
			local function aborted()
				local content = partial_content()
				return {
					role = "assistant",
					content = content,
					interrupted = #content > 0 or nil,
					stop_reason = "aborted",
					model = model.id,
					provider = model.provider,
				}
			end
			local attempt = 0
			while true do
				-- Codex/dsh: a dropped stream is retried from scratch as long as no tool call was
				-- emitted yet; the partial text is discarded (listeners get llm/retry {reset=true}).
				local emitted, tool_emitted = false, false
				partial = {}
				local function wrapped(ev)
					emitted = true
					if ev.type == "text_delta" then
						local last = partial[#partial]
						if not last or last.id ~= ev.id then
							last = { id = ev.id, text = "" }
							partial[#partial + 1] = last
						end
						last.text = last.text .. (ev.delta or "")
					end
					if ev.type == "tool_call_start" or ev.type == "tool_call_delta" then
						tool_emitted = true
					end
					if sink then
						sink(ev)
					end
				end
				local ok, res = pcall(p.stream, req, wrapped)
				if ok and res and #(res.content or {}) == 0 and res.stop_reason ~= "aborted" then
					-- an empty response is a transient failure (dsh)
					ok, res = false, { message = "empty response from model", retryable = true }
				end
				if ok then
					if res.stop_reason == "aborted" and #(res.content or {}) == 0 then
						res.content = partial_content()
						res.interrupted = #res.content > 0 or nil
					end
					res.model = res.model or model.id
					res.provider = res.provider or model.provider
					return res
				end
				if req.cancel and req.cancel:is_cancelled() then
					return aborted()
				end
				attempt = attempt + 1
				if tool_emitted or not is_retryable(res) or attempt > cfg.retries then
					return failed(res)
				end
				local base = cfg.retry_base_ms * 2 ^ (attempt - 1)
				local delay = math.min(res.retry_after_ms or base, cfg.retry_max_ms)
				delay = delay + math.random() * math.min(delay * 0.25, 2000) -- jitter
				ctx:emit("llm/retry", { attempt = attempt, delay_ms = delay, error = err_text(res), reset = emitted })
				if not mare.task.sleep(delay, req.cancel) then
					return aborted()
				end
			end
		end

		--- Provider-side compaction (SPEC §5.5.1: OpenAI /responses/compact). Returns
		--- {items, model, provider} | nil, err ("unsupported" when the provider has none).
		function llm.compact_remote(self, caller, req)
			local model = req.model or self:current(caller)
			local p = model and providers[model.provider]
			if not (p and p.compact) or model.remote_compact == false then
				return nil, "unsupported"
			end
			req.model = model
			if req.effort == nil then
				req.effort = self:clamp_effort(caller, model, state.effort)
			end
			local ok, res, err = pcall(p.compact, req)
			if not ok then
				return nil, type(res) == "table" and (res.message or mare.json.encode(res)) or tostring(res)
			end
			if not res then
				return nil, err or "remote compaction failed"
			end
			res.provider = model.provider
			res.model = res.model or model.id
			return res
		end

		--- Non-streaming convenience: returns assistant message.
		function llm.complete(self, caller, req)
			return self:stream(caller, req, nil)
		end

		--- Plain text of an assistant message.
		function llm.text_of(_, _, msg)
			local out = {}
			for _, b in ipairs(msg and msg.content or {}) do
				if b.type == "text" then
					out[#out + 1] = b.text
				end
			end
			return table.concat(out)
		end

		--- auth.json helpers shared by providers (pi-style, mode 0600).
		function llm.auth_get(_, _, key)
			local s = mare.fs.read(mare.paths.auth)
			if not s then
				return nil
			end
			local t = mare.json.decode(s) or {}
			return t[key]
		end
		function llm.auth_set(_, _, key, value)
			local s = mare.fs.read(mare.paths.auth)
			local t = s and mare.json.decode(s) or {}
			t[key] = value
			assert(
				mare.fs.write(mare.paths.auth, mare.json.encode(t, { pretty = true }), { mode = 384, atomic = true })
			)
		end

		--- provider settings from init.lua: mare.provider(name, { base_url =, api_key = })
		local function provider_cfg(name)
			return (mare.config.providers or {})[name] or {}
		end
		function llm.base_url(_, _, name, default)
			return provider_cfg(name).base_url or default
		end

		local key_cache = {}
		local function is_env_name(s)
			return type(s) == "string" and string.match(s, "^[A-Z][A-Z0-9_]*$") ~= nil
		end

		--- api_key(provider, default_env_names) -> key | nil
		--- order: init.lua api_key (ENV_NAME | {cmd = {...}} | literal) → env defaults → auth.json
		function llm.api_key(_, _, name, envs)
			local k = provider_cfg(name).api_key
			if type(k) == "table" and k.cmd then
				if key_cache[name] == nil then
					local cmd = k.cmd
					local r = mare.proc.run({ cmd = cmd[1], args = { table.unpack(cmd, 2) }, timeout_ms = 30000 })
					local out = r.success and string.match(r.stdout or "", "^%s*(.-)%s*$") or ""
					key_cache[name] = out ~= "" and out or false
					if out == "" then
						ctx:log("warn", ("api_key command for %s failed: %s"):format(name, r.stderr or ""))
					end
				end
				if key_cache[name] then
					return key_cache[name]
				end
			elseif is_env_name(k) then
				local v = mare.env(k)
				if v and v ~= "" then
					return v
				end
			elseif type(k) == "string" and k ~= "" then
				return k
			end
			for _, e in ipairs(envs or {}) do
				local v = mare.env(e)
				if v and v ~= "" then
					return v
				end
			end
			local a = llm.auth_get(llm, nil, name)
			return a and a.key or nil
		end

		--- like api_key but never runs a command (for cheap "is configured" checks)
		function llm.has_api_key(_, _, name, envs)
			local k = provider_cfg(name).api_key
			if type(k) == "table" and k.cmd then
				return key_cache[name] ~= false
			end
			if is_env_name(k) then
				if mare.env(k) then
					return true
				end
			elseif type(k) == "string" and k ~= "" then
				return true
			end
			for _, e in ipairs(envs or {}) do
				if mare.env(e) then
					return true
				end
			end
			return llm.auth_get(llm, nil, name) ~= nil
		end

		-- ui/ready: warm the current provider's connection (DNS + TLS into the shared pool) so the
		-- first request saves a round trip; never on the startup path (SPEC §3.2.1, §6.7)
		ctx:on("ui/ready", function()
			local m = llm.current(llm, ctx)
			local p = m and providers[m.provider]
			local url = p and p.warm_url and p.warm_url()
			if url then
				pcall(mare.http.request, { method = "HEAD", url = url, timeout_ms = 5000 })
			end
		end)

		-- mare.o.model / mare.o.effort = ... take effect immediately (SPEC §9.1)
		ctx:on("option/changed", function(ev)
			if ev.name == "model" and type(ev.value) == "string" and ev.value ~= state.model then
				local ok, err = pcall(llm.set_model, llm, ctx, ev.value)
				if not ok then
					ctx:log("warn", "mare.o.model: " .. tostring(err))
				end
			elseif ev.name == "effort" and type(ev.value) == "string" and ev.value ~= state.effort then
				local ok, err = pcall(llm.set_effort, llm, ctx, ev.value)
				if not ok then
					ctx:log("warn", "mare.o.effort: " .. tostring(err))
				end
			end
		end)

		ctx:provide("llm", llm)
	end,
}
