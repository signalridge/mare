-- /context (SPEC §5.2) and measure({ by_source = true }): the context split by source, for the
-- `compact` plugin (the entry layer, plugins/compact.lua); loaded on first use (SPEC §3.2.1).
-- `D` carries the measuring helpers it shares with the entry (the same estimator as the
-- compaction trigger).
return function(D)
	local ctx = D.ctx
	local tokens = D.tokens
	local msg_tokens = D.msg_tokens
	local overhead = D.overhead

	--- the context split by source (SPEC §5.2 /context), with the same estimator and the same
	--- pieces as measure() (system prompt and tools from `overhead`, an image =
	--- mare.text.image_tokens), so /context's total and the compaction trigger agree:
	--- {system, instructions, skills, tools, messages, tool_results, images, total}
	local function breakdown()
		local out = { system = 0, instructions = 0, skills = 0, tools = 0, messages = 0, tool_results = 0, images = 0 }
		local okm, model = pcall(ctx.llm.current, ctx.llm)
		model = okm and model or nil
		local _, oh = overhead(model)
		out.tools = oh.tools
		if ctx.context then
			local sys = oh.system
			local okf, files = pcall(ctx.context.files, ctx.context)
			for _, f in ipairs(okf and files or {}) do
				out.instructions = out.instructions + tokens(f.content or "")
			end
			local oks, skills = pcall(ctx.context.skills, ctx.context)
			for _, sk in ipairs(oks and skills or {}) do
				out.skills = out.skills + tokens((sk.name or "") .. ": " .. (sk.description or ""))
			end
			out.system = math.max(0, sys - out.instructions - out.skills)
		end
		for _, m in ipairs(ctx.agent:messages()) do
			local imgs = 0
			for _, b in ipairs(m.content or {}) do
				if b.type == "image" then
					imgs = imgs + 1
				end
			end
			-- exactly msg_tokens(m), split into its images and the rest
			local all = msg_tokens(m)
			local img = math.min(all, imgs * mare.text.image_tokens)
			out.images = out.images + img
			local n = all - img
			if m.role == "tool_result" then
				out.tool_results = out.tool_results + n
			else
				out.messages = out.messages + n
			end
		end
		out.total = out.system
			+ out.instructions
			+ out.skills
			+ out.tools
			+ out.messages
			+ out.tool_results
			+ out.images
		return out
	end

	--- /context: print the breakdown with percentages; emits context/report
	local function report()
		local b = breakdown()
		local okm, model = pcall(ctx.llm.current, ctx.llm)
		local window = okm and model and model.context_window or nil
		local rows = {
			{ "System prompt", b.system },
			{ "Instructions (AGENTS.md)", b.instructions },
			{ "Skills", b.skills },
			{ "Tool definitions", b.tools },
			{ "Messages", b.messages },
			{ "Tool results", b.tool_results },
			{ "Images (estimated)", b.images },
		}
		local lines = {}
		for _, row in ipairs(rows) do
			local pct = b.total > 0 and math.floor(row[2] * 100 / b.total + 0.5) or 0
			lines[#lines + 1] = ("%-26s %8d  %3d%%"):format(row[1], row[2], pct)
		end
		local total = ("%-26s %8d"):format("Total", b.total)
		if window then
			total = total .. ("  of %d (%d%%)"):format(window, math.floor(b.total * 100 / window + 0.5))
		end
		lines[#lines + 1] = total
		local text = table.concat(lines, "\n")
		ctx:emit("context/report", b)
		if mare.ui.connected() then
			ui.notify(text, "info")
		else
			print(text)
		end
		return b
	end

	return { breakdown = breakdown, report = report }
end
