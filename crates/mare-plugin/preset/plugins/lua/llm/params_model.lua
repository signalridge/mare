-- llm.params_model: the model layer of the parameters engine (llm/params) — the parameters a
-- model's own metadata defines, as rules; part of the `llm` plugin (plugins/llm.lua).
-- `E` is the engine's side: { normalize, unknown_route(rule) -> problem | nil, problems }.
return function(E)
	-- what the catalogue says (reasoning, efforts, effort_map, verbosity), then
	-- `mare.model{ params = }` (definitions, or plain values = that model's defaults)
	return function(model)
		local derived =
			{ derived = true, layer = "model", where = "model " .. tostring(model.ref), spec = 4, seq = 0, define = {} }
		if not model.reasoning then
			derived.remove = { "effort" }
		else
			local effort_opts
			if type(model.efforts) == "table" then
				effort_opts = {}
				for _, v in ipairs(model.efforts) do
					effort_opts[#effort_opts + 1] = { value = v }
				end
			end
			derived.define.effort = {
				only = model.efforts,
				options = effort_opts,
				default = model.default_effort,
				aliases = model.effort_map,
			}
		end
		if model.verbosity then
			derived.define.verbosity = {
				name = "Verbosity",
				type = "enum",
				tooltip = "How long and detailed the answers are",
				default = model.verbosity,
				on_unsupported = "as_is",
				options = { { value = "low" }, { value = "medium" }, { value = "high" } },
			}
		end
		local out = { derived }
		if type(model.params) == "table" then
			local define = {}
			for k, v in pairs(model.params) do
				define[k] = type(v) == "table" and v or { default = v }
			end
			local r, err = E.normalize({ define = define }, "model", "mare.model " .. tostring(model.ref))
			if r then
				r.spec, r.seq = 4, 0.5
				out[#out + 1] = r
				local bad = E.unknown_route(r)
				E.problems["model:" .. tostring(model.ref)] = bad and ("mare.model %s: %s"):format(model.ref, bad)
					or nil
			else
				E.problems["model:" .. tostring(model.ref)] = ("mare.model %s: %s"):format(model.ref, err)
			end
		end
		return out
	end
end
