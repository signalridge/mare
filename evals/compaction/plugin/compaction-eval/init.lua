-- compaction-eval: eval-only user plugin for `evals/compaction_eval.py` (never part of a preset).
-- `/compaction-eval <case.json>` appends each segment of a case to the session and compacts it
-- with a manual `ctx.compact:run()`, so the production compact plugin runs its whole chain
-- (cut → summarize → validate → commit, production prompts). It returns the raw summary of every
-- compaction; a second segment exercises the UPDATE path against the first raw summary.
local function latest_raw_summary(messages)
	for i = #messages, 1, -1 do
		local m = messages[i]
		if m.compaction then
			local details = m.details
			if type(details) == "table" and type(details.raw_summary) == "string" and details.raw_summary ~= "" then
				return details.raw_summary
			end
			return nil
		end
	end
	return nil
end

return {
	name = "compaction-eval",
	inject = { "agent", "compact", "commands" },
	apply = function(ctx)
		local function run_case(path)
			local summaries, statuses = {}, {}
			local function failed(why)
				return { summaries = summaries, statuses = statuses, failure = why }
			end
			local raw, read_err = mare.fs.read(path)
			if not raw then
				return failed("cannot read case: " .. tostring(read_err))
			end
			local case = mare.json.decode(raw)
			for index, segment in ipairs(case.segments) do
				for _, msg in ipairs(segment) do
					local ok, err = ctx.agent:append(msg)
					if not ok then
						return failed(("segment %d: append failed: %s"):format(index, tostring(err)))
					end
				end
				local ok, res = pcall(ctx.compact.run, ctx.compact)
				if not ok then
					local why = type(res) == "table" and (res.message or res.code) or res
					return failed(("segment %d: %s"):format(index, tostring(why)))
				end
				statuses[index] = res.status
				if res.status ~= "compacted" then
					return failed(("segment %d: compaction status %s"):format(index, tostring(res.status)))
				end
				local summary = latest_raw_summary(ctx.agent:messages())
				if not summary then
					return failed(("segment %d: the compaction entry has no raw summary"):format(index))
				end
				summaries[index] = summary
			end
			return { summaries = summaries, statuses = statuses }
		end

		ctx.commands:register("compaction-eval", {
			description = "Eval only: append a case's segments and compact after each",
			args = "<case.json>",
			acp_args = false,
			run = function(args)
				return run_case((tostring(args or ""):gsub("^%s+", ""):gsub("%s+$", "")))
			end,
		})
	end,
}
