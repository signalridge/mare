-- compact: automatic + manual (/compact) context compaction, following pi
-- (docs/compaction.md, src/core/compaction/): structured summaries with a fixed format,
-- incremental updates against the previous summary, cumulative read/modified file lists and
-- split-turn handling. Old tool outputs are not rewritten per request (that would break the
-- prompt cache); they are only shrunk when a compaction rewrites history.

local SYSTEM = "You are a context summarization assistant. Your task is to read a conversation between a user "
	.. "and an AI assistant, then produce a structured summary following the exact format specified. "
	.. "Do NOT continue the conversation. Do NOT respond to any questions in the conversation. ONLY output the structured summary."

local FORMAT = [[## Goal
[What is the user trying to accomplish? Can be multiple items if the session covers different tasks.]

## Constraints & Preferences
- [Any constraints, preferences, or requirements mentioned by user]
- [Or "(none)" if none were mentioned]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Current work]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]**: [Brief rationale]

## Next Steps
1. [Ordered list of what should happen next]

## Critical Context
- [Any data, examples, or references needed to continue]
- [Or "(none)" if not applicable]

Keep each section concise. Preserve exact file paths, function names, and error messages.]]

local SUMMARIZE = "The messages above are a conversation to summarize. Create a structured context checkpoint "
	.. "summary that another LLM will use to continue the work.\n\nUse this EXACT format:\n\n"
	.. FORMAT

local UPDATE = [[The messages above are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.

Update the existing structured summary with new information. RULES:
- PRESERVE all existing information from the previous summary
- ADD new progress, decisions, and context from the new messages
- UPDATE the Progress section: move items from "In Progress" to "Done" when completed
- UPDATE "Next Steps" based on what was accomplished
- PRESERVE exact file paths, function names, and error messages
- If something is no longer relevant, you may remove it

Use this EXACT format:

]] .. FORMAT

local TURN_PREFIX =
	[[The messages above are earlier context from an ongoing conversation. Later messages are stored separately and do not need to be reconstructed.

Create a concise checkpoint of the user's request and the progress shown above. This checkpoint will be placed before the later messages so the conversation can continue with the necessary context.

## Original Request
[What did the user ask for?]

## Progress So Far
- [Key decisions and work completed in these messages]

## Context Needed to Continue
- [Information from these messages needed to understand the later work]

Only summarize information explicitly present above. Do not infer or recreate later messages.]]

local TOOL_RESULT_CHARS = 2000

return {
	name = "compact",
	inject = { "agent", "llm" },
	optional = { "session", "usage", "commands" },
	provide = { "compact" },
	config = {
		auto = true,
		reserve_tokens = 16384, -- headroom kept free for the next response
		keep_recent_tokens = 20000, -- recent context kept verbatim
	},
	apply = function(ctx, cfg)
		local busy = false
		local token = nil -- cancellation for the running summary request (Esc / abort)

		local function msg_tokens(m)
			return mare.text.tokens(mare.json.encode(m.content or {}))
		end
		local function estimate(msgs)
			local n = 0
			for _, m in ipairs(msgs) do
				n = n + msg_tokens(m)
			end
			return n
		end

		local function text_of(m)
			local parts = {}
			for _, b in ipairs(m.content or {}) do
				if b.type == "text" then
					parts[#parts + 1] = b.text
				end
			end
			return table.concat(parts, "\n")
		end

		local function fmt_args(args)
			local parts = {}
			for k, v in pairs(args or {}) do
				local s = type(v) == "string" and v or mare.json.encode(v)
				if #s > 80 then
					s = string.sub(s, 1, 80) .. "…"
				end
				parts[#parts + 1] = ("%s=%q"):format(k, s)
			end
			table.sort(parts)
			return table.concat(parts, ", ")
		end

		--- pi serializeConversation: role-tagged text, thinking omitted, tool results capped
		local function serialize(msgs)
			local out = {}
			for _, m in ipairs(msgs) do
				if m.role == "user" then
					if m.compaction then
						out[#out + 1] = "[Earlier summary]: " .. (m.summary or text_of(m))
					else
						out[#out + 1] = "[User]: " .. text_of(m)
					end
				elseif m.role == "assistant" then
					local t = text_of(m)
					if t ~= "" then
						out[#out + 1] = "[Assistant]: " .. t
					end
					local calls = {}
					for _, b in ipairs(m.content or {}) do
						if b.type == "tool_call" then
							calls[#calls + 1] = ("%s(%s)"):format(b.name, fmt_args(b.arguments))
						end
					end
					if #calls > 0 then
						out[#out + 1] = "[Assistant tool calls]: " .. table.concat(calls, "; ")
					end
				elseif m.role == "tool_result" then
					local t = text_of(m)
					if #t > TOOL_RESULT_CHARS then
						t = string.sub(t, 1, TOOL_RESULT_CHARS)
							.. ("\n[… %d more characters truncated]"):format(#t - TOOL_RESULT_CHARS)
					end
					out[#out + 1] = "[Tool result]: " .. t
				end
			end
			return table.concat(out, "\n\n")
		end

		--- cumulative file tracking from tool calls (+ lists carried by the previous summary)
		local function track_files(msgs, prev)
			local read, modified = {}, {}
			for _, p in ipairs(prev and prev.read_files or {}) do
				read[p] = true
			end
			for _, p in ipairs(prev and prev.modified_files or {}) do
				modified[p] = true
			end
			for _, m in ipairs(msgs) do
				if m.role == "assistant" then
					for _, b in ipairs(m.content or {}) do
						if b.type == "tool_call" then
							local a = b.arguments or {}
							if b.name == "read" and a.path then
								read[a.path] = true
							elseif (b.name == "write" or b.name == "edit") and a.path then
								modified[a.path] = true
							elseif b.name == "apply_patch" and a.input then
								for _, path in string.gmatch(a.input, "%*%*%* (%a+) File: ([^\r\n]-)%s*\r?\n") do
									modified[path] = true
								end
								for path in string.gmatch(a.input, "%*%*%* Move to: ([^\r\n]-)%s*\r?\n") do
									modified[path] = true
								end
							end
						end
					end
				end
			end
			local function list(t, exclude)
				local out = {}
				for p in pairs(t) do
					if not (exclude and exclude[p]) then
						out[#out + 1] = p
					end
				end
				table.sort(out)
				return out
			end
			-- files that were modified are listed only under modified-files
			return { read_files = list(read, modified), modified_files = list(modified) }
		end

		--- Choose the first kept index. Valid cut points: a user message (clean) or an assistant
		--- message (split turn). Never cut at a tool result (it would orphan its tool call).
		local function cut_point(msgs)
			local acc, cut = 0, nil
			for i = #msgs, 1, -1 do
				acc = acc + msg_tokens(msgs[i])
				local role = msgs[i].role
				if (role == "user" and not msgs[i].compaction) or role == "assistant" then
					cut = i
				end
				if acc >= cfg.keep_recent_tokens and cut then
					break
				end
			end
			return cut
		end

		local function turn_start(msgs, idx)
			for i = idx, 1, -1 do
				if msgs[i].role == "user" and not msgs[i].compaction then
					return i
				end
			end
			return nil
		end

		local function summarize(conversation, prompt, previous)
			local text = "<conversation>\n" .. conversation .. "\n</conversation>\n\n"
			if previous then
				text = text .. "<previous-summary>\n" .. previous .. "\n</previous-summary>\n\n"
			end
			local res = ctx.llm:complete({
				system = SYSTEM,
				messages = {
					{
						role = "user",
						content = {
							{
								type = "text",
								text = text .. prompt,
							},
						},
					},
				},
				tools = {},
				cache = false, -- summary requests must not write the prompt cache (SPEC §5.5)
				cancel = token,
			})
			if res.stop_reason == "aborted" then
				return nil, "compaction cancelled"
			end
			if res.stop_reason == "error" then
				return nil, res.error or "summarization failed"
			end
			if res.stop_reason == "length" then
				return nil, "summary hit the token cap and is incomplete"
			end
			local text = ctx.llm:text_of(res)
			-- pi/dsh: an empty summary must never replace the history
			if not text or not string.find(text, "%S") then
				return nil, "summary came back empty"
			end
			return text
		end

		local compact = {}

		--- abort(): cancel a running compaction
		function compact.abort(_, _)
			if token then
				token:cancel()
			end
		end

		--- run(instructions?) -> true | nil, reason
		--- opts: { cancel = token } (e.g. the agent's run token, so Esc stops it)
		function compact.run(_, _, instructions, opts)
			opts = opts or {}
			if busy then
				return nil, "already compacting"
			end
			local msgs = ctx.agent:messages()
			if #msgs < 3 then
				return nil, "nothing to compact"
			end
			local cut = cut_point(msgs)
			if not cut or cut <= 1 then
				return nil, "nothing to compact"
			end
			-- previous summary (incremental update) and history to fold in
			local prev, start = nil, 1
			if msgs[1].compaction then
				prev = msgs[1]
				start = 2
			end
			local split = msgs[cut].role ~= "user"
			local history_end, prefix = cut - 1, nil
			if split then
				local ts = turn_start(msgs, cut)
				if ts and ts >= start then
					history_end = ts - 1
					prefix = {}
					for i = ts, cut - 1 do
						prefix[#prefix + 1] = msgs[i]
					end
				end
			end
			local history = {}
			for i = start, history_end do
				history[#history + 1] = msgs[i]
			end
			if #history == 0 and not prefix then
				return nil, "nothing to compact"
			end

			busy = true
			token = opts.cancel or mare.task.token()
			ctx:emit("compact/start", { messages = cut - 1 })
			local ok, summary, err = pcall(function()
				local focus = (instructions and instructions ~= "") and ("\n\nAdditional focus: " .. instructions) or ""
				local s
				if #history > 0 or prev then
					local conv = serialize(history)
					if prev then
						local e
						s, e = summarize(conv, UPDATE .. focus, prev.summary or text_of(prev))
						if not s then
							return nil, e
						end
					else
						local e
						s, e = summarize(conv, SUMMARIZE .. focus)
						if not s then
							return nil, e
						end
					end
				end
				if prefix then
					local p, e = summarize(serialize(prefix), TURN_PREFIX)
					if not p then
						return nil, e
					end
					s = (s and (s .. "\n\n---\n\n") or "") .. "**Turn context (split turn):**\n\n" .. p
				end
				return s
			end)
			busy = false
			token = nil
			if not ok then
				err, summary = tostring(summary), nil
			end
			if type(summary) == "string" and not string.find(summary, "%S") then
				err, summary = "summary came back empty", nil
			end
			if not summary then
				ctx:emit("compact/end", { error = err or "summarization failed" })
				return nil, err
			end
			local summarized = {}
			for i = start, cut - 1 do
				summarized[#summarized + 1] = msgs[i]
			end
			local files = track_files(summarized, prev and prev.details)
			local full = summary
			if #files.read_files > 0 then
				full = full .. "\n\n<read-files>\n" .. table.concat(files.read_files, "\n") .. "\n</read-files>"
			end
			if #files.modified_files > 0 then
				full = full
					.. "\n\n<modified-files>\n"
					.. table.concat(files.modified_files, "\n")
					.. "\n</modified-files>"
			end

			local tokens_before = estimate(msgs)
			local kept = {}
			for i = cut, #msgs do
				kept[#kept + 1] = msgs[i]
			end
			local new
			if ctx.session then
				local werr
				new, werr = ctx.session:append_compaction(full, kept[1], tokens_before, files)
				if not new then
					-- not persisted: keep the current context, report the failure
					ctx:emit("compact/end", { error = werr })
					return nil, werr
				end
			else
				new = {
					{
						role = "user",
						compaction = true,
						summary = full,
						details = files,
						content = {
							{
								type = "text",
								text = "The conversation history before this point was compacted into the following summary:\n\n<summary>\n"
									.. full
									.. "\n</summary>",
							},
						},
					},
				}
				for _, m in ipairs(kept) do
					new[#new + 1] = m
				end
			end
			ctx.agent:set_messages(new)
			if ctx.usage then
				ctx.usage:set_context(estimate(new))
			end
			ctx:emit(
				"compact/end",
				{ summary = full, tokens_before = tokens_before, tokens_after = estimate(new), split = split }
			)
			return true
		end
		ctx:provide("compact", compact)

		-- auto-compact before a request would overflow the window
		ctx:on("context/transform", function(msgs, model)
			if cfg.auto and model and model.context_window then
				local used = math.max(estimate(msgs), ctx.usage and ctx.usage:context_tokens() or 0)
				if
					used
					> model.context_window
						- cfg.reserve_tokens
						- (model.max_output and math.min(model.max_output, 32000) or 0)
				then
					local ok = compact.run(compact, ctx)
					if ok then
						msgs = table.copy(ctx.agent:messages())
					end
				end
			end
			-- Old tool outputs are NOT rewritten per request: that would change the request prefix
			-- and defeat prompt caching (SPEC §5.5). Large outputs are bounded at execution time
			-- (2000 lines / 50KB) and shrunk only when a compaction rewrites history.
			return msgs
		end, { priority = 10 })

		ctx:on("compact/start", function()
			if mare.ui.connected() then
				mare.ui.working("Compacting conversation")
			end
		end)
		ctx:on("compact/end", function(ev)
			if not mare.ui.connected() then
				return
			end
			if ev.error then
				ui.notify("Compaction failed: " .. ev.error, "error")
				return
			end
			local id = mare.ui.push("info", {
				node = ui.Line({
					ui.Span("✻ "):hl("MareAccent"),
					ui.Span(
						("Compacted conversation (%dk → %dk tokens)"):format(
							ev.tokens_before // 1000,
							ev.tokens_after // 1000
						)
					):hl("MareMuted"),
				}),
				expanded = ui.Markdown(ev.summary or ""),
			})
			mare.ui.finish(id)
		end)

		-- Esc stops a running /compact
		ctx:on("key/interrupt", function()
			compact.abort(compact, ctx)
		end)

		if ctx.commands then
			ctx.commands:register("compact", {
				description = "Compact the conversation (/compact [focus instructions])",
				run = function(args)
					if ctx.agent:busy() then
						ui.notify("Wait for the current run to finish", "warning")
						return
					end
					ctx:spawn(function()
						local ok, err = compact.run(compact, ctx, args)
						if not ok then
							ui.notify("Compaction skipped: " .. tostring(err), "warning")
						end
						mare.ui.working(nil)
					end)
				end,
			})
		end
	end,
}
