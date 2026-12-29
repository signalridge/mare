-- llm.auxiliary: what the reserved refs `primary` and `auxiliary` resolve to, part of the `llm`
-- plugin (plugins/llm.lua), loaded when one is first used. They name the model of a side task (a
-- summary, an approval review, a fallback), never the conversation model itself.
return function(D, resolve)
	local ctx, cfg = D.ctx, D.cfg
	local M = {}

	--- primary: the caller's current model.
	--- auxiliary: the `auxiliary_model` option as if it were written in the caller's place (nil when
	--- it doesn't resolve: each caller treats it as any unknown ref), or primary when it is unset.
	function M.resolve(self, caller, ref)
		if ref == "auxiliary" and cfg.auxiliary_model then
			return resolve(self, caller, cfg.auxiliary_model)
		end
		return self:current(caller)
	end

	-- `mare doctor` / `/doctor`; only called while `auxiliary_model` is set
	function M.on_doctor(checks)
		local ref = cfg.auxiliary_model
		local m = resolve(D.llm, ctx, ref)
		checks[#checks + 1] = {
			name = "auxiliary model",
			ok = m ~= nil,
			warn = m == nil,
			detail = m and m.ref
				or ("auxiliary_model %s does not resolve; side tasks set to `auxiliary` will fail or use the conversation model"):format(
					ref
				),
		}
	end

	return M
end
