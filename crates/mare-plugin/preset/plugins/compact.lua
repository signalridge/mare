-- compact: staged context compaction (SPEC §5.5.1). Measure first, avoid model calls when
-- possible, never replace what wasn't covered, the original always stays in the session log.
--
-- Translated from pi (packages/coding-agent/src/core/compaction, MIT; prompts verbatim), Codex
-- (core/src/compact.rs, compact_remote.rs, codex-api endpoint/compact.rs; Apache-2.0), DeepSeek
-- Harness (packages/compaction/*, MIT) and Kimi Code (agent-core-v2 fullCompaction, MIT) — see
-- THIRD_PARTY_NOTICES.md.
--
-- Stages (in `stages` order; re-measured after each, stop once below the threshold — dsh
-- prune-then-remeasure):
--   prune    old tool outputs → head + tail + where the original is (dsh tool-result-pruner,
--            oh-my-pi pruneToolOutputs); persisted on its own, never undone
--   offload  older images → attachment files referenced by path (Kimi mediaProjection, dsh
--            image-offload); persisted on its own, never undone
--   remote   provider-side compaction (OpenAI /responses/compact, Codex compact_remote.rs)
--   local    structured summary (pi format) with windowed folding (oh-my-pi): the range is cut
--            into windows, each folded into the running summary; large messages are chunked,
--            never cut out of the middle; anything not covered → no replacement
-- The summary stages are one atomic replacement each: covered fully, checked, persisted, then
-- swapped in — otherwise nothing changes.

-- pi compaction.ts: system prompt and the three prompts below (verbatim / near-verbatim)
local SYSTEM = "You are a context summarization assistant. Your task is to read a conversation between a user "
	.. "and an AI assistant, then produce a structured summary following the exact format specified. "
	.. "Do NOT continue the conversation. Do NOT respond to any questions in the conversation. Do NOT call tools. "
	.. "ONLY output the structured summary."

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

## Open Questions
- [User questions not yet answered, or "(none)"]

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

Merge them into ONE updated structured summary (do not just append). RULES:
- PRESERVE all existing information from the previous summary that is still relevant
- ADD new progress, decisions, and context from the new messages
- UPDATE the Progress section: move items from "In Progress" to "Done" when completed
- UPDATE "Next Steps" based on what was accomplished
- PRESERVE exact file paths, function names, and error messages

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

local REPLAY = "Summarize the conversation above (it may begin with an earlier summary: merge it into ONE new "
	.. "summary). Do not call tools. Use this EXACT format:\n\n"
	.. FORMAT

local REMOTE_PLACEHOLDER = "The earlier conversation was compacted by the model provider's server; its "
	.. "content is only readable by that provider's models."

return {
	name = "compact",
	inject = { "agent", "llm" },
	optional = { "session", "usage", "commands", "context", "tools", "todo" },
	provide = { "compact" },
	config = {
		auto = true,
		-- trigger: min(0.9 × window, window − reserve − min(max output, 32000)) (Codex 0.9 cap +
		-- pi reserve); or an explicit percent / token count, also per model (oh-my-pi
		-- modelThresholds: { ["openai/gpt-6.1-terra"] = { percent = 80 } })
		reserve_tokens = 16384,
		threshold_percent = nil,
		threshold_tokens = nil,
		model_thresholds = {},
		-- after a summary the context should land at or below this share of the window
		-- (oh-my-pi hysteresis band), so it doesn't trigger again right away
		target_percent = 50,
		keep_recent_tokens = 20000, -- recent context kept verbatim after a summary
		recent_user_tokens = 20000, -- older user messages kept verbatim (Codex / Kimi)
		stages = { "prune", "offload", "remote", "local" },
		-- prune: protect the most recent tokens; only worth it when it saves at least this much
		prune_protect_tokens = 40000,
		prune_min_saving_tokens = 20000,
		-- dsh compaction-tool-result-pruner defaults (code points): outputs over 8192 keep the
		-- first 4096 and the last 1024
		prune_tool_result_chars = 8192,
		prune_head_chars = 4096,
		prune_tail_chars = 1024,
		offload_keep_images = 2, -- the most recent images stay inline
		remote = true, -- use provider-side compaction when the provider has it
		summary_model = nil, -- e.g. a cheaper model ref for local summaries
		summary_overhead_tokens = 6000, -- system prompt + instructions room in a summary request
		summary_retries = 4, -- window halvings on a context overflow
		min_window_tokens = 1000,
		allow_lossy = false, -- content that can't be split (binary attachments) blocks replacement
		max_overflow_compactions = 3, -- consecutive overflow → compact → retry rounds (Kimi)
		failure_backoff_ms = 30000,
		failure_backoff_max_ms = 600000,
		warn_after_compactions = 3, -- Codex: long sessions lose accuracy
	},
	apply = function(ctx, cfg)
		local busy = false
		local token = nil -- cancellation for the running stage (Esc / abort)
		local version = 0 -- context version: bumped whenever compaction changes the context
		local usage_version = -1 -- the version the provider-reported usage belongs to
		local compactions = 0 -- in this session (long-session hint)
		local warned_long, warned_near = false, false

		local function tokens(s)
			return mare.text.tokens(s)
		end
		local function msg_tokens(m)
			if m.remote and m.remote.items then
				return tokens(mare.json.encode(m.remote.items))
			end
			return tokens(mare.json.encode(m.content or {}))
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
		--- first / last `n` code points of `s` (never splits a UTF-8 sequence; bytes when invalid)
		local function cp_len(s)
			return utf8.len(s) or #s
		end
		local function cp_head(s, n)
			if not utf8.len(s) then
				return s:sub(1, n)
			end
			local stop = utf8.offset(s, n + 1)
			return stop and s:sub(1, stop - 1) or s
		end
		local function cp_tail(s, n)
			local len = utf8.len(s)
			if not len then
				return s:sub(-n)
			end
			if n >= len then
				return s
			end
			return s:sub(utf8.offset(s, len - n + 1))
		end
		local function id_of(m)
			return ctx.session and ctx.session:id_of(m) or nil
		end
		local function session_path()
			return ctx.session and ctx.session:info().path or nil
		end

		--- usage = the larger of the provider-reported usage (only while it belongs to the current
		--- context version) and the local estimate (oh-my-pi)
		local function measure(msgs)
			local used = estimate(msgs or ctx.agent:messages())
			if ctx.usage and usage_version == version then
				used = math.max(used, ctx.usage:context_tokens() or 0)
			end
			return used
		end
		ctx:on("agent/message", function(ev)
			if ev.message and ev.message.role == "assistant" and ev.message.usage then
				usage_version = version
			end
		end)
		ctx:on("session/loaded", function()
			usage_version = version
		end)
		local function changed(new)
			version = version + 1 -- older usage is void until a request reports on this context
			if ctx.usage then
				ctx.usage:set_context(estimate(new))
			end
		end

		local function threshold(model)
			model = model or ctx.llm:current()
			local window = model and model.context_window or 128000
			local per = model and cfg.model_thresholds and cfg.model_thresholds[model.ref or ""] or {}
			if per.tokens or cfg.threshold_tokens then
				return per.tokens or cfg.threshold_tokens
			end
			if per.percent or cfg.threshold_percent then
				return math.floor(window * (per.percent or cfg.threshold_percent) / 100)
			end
			local out = model and model.max_output and math.min(model.max_output, 32000) or 0
			return math.min(math.floor(0.9 * window), window - cfg.reserve_tokens - out)
		end
		local function target(model)
			model = model or ctx.llm:current()
			local window = model and model.context_window or 128000
			return math.min(threshold(model), math.floor(window * cfg.target_percent / 100))
		end

		-- ---- serialization (pi serializeConversation) -------------------------------------------

		local function fmt_args(args)
			local parts = {}
			for k, v in pairs(args or {}) do
				local s = type(v) == "string" and v or mare.json.encode(v)
				parts[#parts + 1] = ("%s=%s"):format(k, s)
			end
			table.sort(parts)
			return table.concat(parts, ", ")
		end

		--- message → text for a summary request, plus whether part of it can't be represented
		--- (binary content: lossy). Nothing is truncated here — windows chunk instead.
		local function serialize_one(m)
			local lossy = false
			local out = {}
			local function blocks(tag)
				for _, b in ipairs(m.content or {}) do
					if b.type == "text" then
						out[#out + 1] = tag .. b.text
					elseif b.type == "image" then
						-- offload runs before summaries; an inline image here couldn't be written
						out[#out + 1] = tag .. "[image attachment (not readable by the summarizer)]"
						lossy = true
					elseif b.type == "tool_call" then
						out[#out + 1] = ("[Assistant tool call]: %s(%s)"):format(b.name, fmt_args(b.arguments))
					elseif b.type ~= "thinking" then
						out[#out + 1] = tag .. ("[%s attachment (not readable by the summarizer)]"):format(b.type)
						lossy = true
					end
				end
			end
			if m.role == "user" then
				if m.compaction then
					out[#out + 1] = "[Earlier summary]: " .. (m.summary or text_of(m))
				else
					blocks("[User]: ")
				end
			elseif m.role == "assistant" then
				blocks("[Assistant]: ")
			elseif m.role == "tool_result" then
				blocks("[Tool result]: ")
			end
			return table.concat(out, "\n"), lossy
		end

		--- split text into pieces of at most `max` tokens on line boundaries (a single over-long
		--- line is split on UTF-8 character boundaries): every byte lands in some piece
		local function chunk_text(text, max)
			if tokens(text) <= max then
				return { text }
			end
			local pieces, cur, cur_t = {}, {}, 0
			local function flush()
				if #cur > 0 then
					pieces[#pieces + 1] = table.concat(cur, "\n")
					cur, cur_t = {}, 0
				end
			end
			for line in (text .. "\n"):gmatch("(.-)\n") do
				local lt = tokens(line)
				if lt > max then
					flush()
					-- ~3 bytes per token is conservative for the estimator; walk char boundaries
					local step = math.max(1, max * 3)
					local i, n = 1, #line
					while i <= n do
						local j = math.min(n, i + step - 1)
						while j < n and (line:byte(j + 1) or 0) >= 0x80 and (line:byte(j + 1) or 0) < 0xC0 do
							j = j - 1
						end
						if j < i then
							j = math.min(n, i + step - 1)
						end
						pieces[#pieces + 1] = line:sub(i, j)
						i = j + 1
					end
				else
					if cur_t + lt > max then
						flush()
					end
					cur[#cur + 1] = line
					cur_t = cur_t + lt
				end
			end
			flush()
			return pieces
		end

		--- messages → units {text, tokens, lossy}, each at most `max` tokens
		local function units_of(msgs, max)
			local units = {}
			for _, m in ipairs(msgs) do
				local t, lossy = serialize_one(m)
				if t ~= "" then
					for _, piece in ipairs(chunk_text(t, max)) do
						units[#units + 1] = { text = piece, tokens = tokens(piece), lossy = lossy }
					end
				end
			end
			return units
		end
		local function resplit(units, from, max)
			local out = {}
			for i = 1, from - 1 do
				out[#out + 1] = units[i]
			end
			for i = from, #units do
				local u = units[i]
				if u.tokens > max then
					for _, piece in ipairs(chunk_text(u.text, max)) do
						out[#out + 1] = { text = piece, tokens = tokens(piece), lossy = u.lossy }
					end
				else
					out[#out + 1] = u
				end
			end
			return out
		end

		-- ---- summary requests ---------------------------------------------------------------

		local function summary_model()
			return cfg.summary_model and ctx.llm:resolve(cfg.summary_model) or ctx.llm:current()
		end

		--- one summary request; checks the result (empty / truncated / longer than its input, dsh)
		local function request(req, input_tokens)
			req.model = req.model or summary_model()
			req.cancel = token
			req.cache = "read" -- reuse the prompt cache, don't write it (pi)
			req.session_id = ctx.session and ctx.session:info().id or nil
			local res = ctx.llm:complete(req)
			if res.stop_reason == "aborted" then
				return nil, "compaction cancelled"
			end
			if res.stop_reason == "error" then
				return nil, res.error or "summarization failed", res.error_kind
			end
			if res.stop_reason == "length" then
				return nil, "summary hit the token cap and is incomplete"
			end
			for _, b in ipairs(res.content or {}) do
				if b.type == "tool_call" then
					return nil, "the summarizer called a tool", "tool_call"
				end
			end
			local text = ctx.llm:text_of(res)
			if not text or not text:find("%S") then
				return nil, "summary came back empty"
			end
			if input_tokens and input_tokens >= 2000 and tokens(text) > input_tokens then
				return nil, "summary is longer than what it summarizes"
			end
			return text
		end

		local function window_budget(model, extra)
			local window = model and model.context_window or 128000
			local out = model and model.max_output and math.min(model.max_output, 32000) or 0
			return math.max(window - cfg.reserve_tokens - out - cfg.summary_overhead_tokens - (extra or 0), 0)
		end

		--- Windowed folding (oh-my-pi): fold `msgs` into a summary window by window, each window
		--- updating the previous result. On a context overflow the window budget halves and the
		--- rest is re-planned (large messages keep being chunked). Returns the summary only when
		--- every unit was read by some window. opts: {prompt, update?, previous?, system?}
		local function fold(msgs, opts)
			local model = summary_model()
			local base = window_budget(model)
			if base < cfg.min_window_tokens then
				return nil, "the model's window is too small for a summary request"
			end
			local units = units_of(msgs, base)
			local lossy = 0
			for _, u in ipairs(units) do
				if u.lossy then
					lossy = lossy + 1
				end
			end
			if lossy > 0 and not cfg.allow_lossy and not opts.allow_lossy then
				return nil,
					("%d part(s) can't be represented in a summary (binary content); nothing replaced"):format(lossy),
					"lossy"
			end
			local summary = opts.previous
			local budget, halvings, i, windows = base, 0, 1, 0
			while i <= #units do
				local avail = budget - (summary and tokens(summary) or 0)
				if avail < cfg.min_window_tokens then
					return nil, "the running summary leaves no room for the next window"
				end
				if units[i].tokens > avail then
					units = resplit(units, i, avail)
				end
				local parts, used, j = {}, 0, i
				while j <= #units and used + units[j].tokens <= avail do
					parts[#parts + 1] = units[j].text
					used = used + units[j].tokens
					j = j + 1
				end
				local text = "<conversation>\n" .. table.concat(parts, "\n\n") .. "\n</conversation>\n\n"
				if summary then
					text = text .. "<previous-summary>\n" .. summary .. "\n</previous-summary>\n\n"
				end
				local prompt = summary and (opts.update or UPDATE) or opts.prompt
				local s, err, kind = request({
					system = opts.system or SYSTEM,
					messages = { { role = "user", content = { { type = "text", text = text .. prompt } } } },
					tools = {},
				}, used)
				if not s then
					if kind == "context_overflow" and halvings < cfg.summary_retries then
						halvings = halvings + 1
						budget = budget // 2
						if budget < cfg.min_window_tokens then
							return nil, "summary windows can't get small enough for the model"
						end
					else
						local alt = ctx:waterfall(
							"compact/summary-error",
							{ error = err, kind = kind, window = windows + 1, messages = msgs }
						)
						if type(alt) == "table" and type(alt.summary) == "string" and alt.summary:find("%S") then
							return alt.summary, nil, nil, { windows = windows, lossy = lossy, substituted = true }
						end
						return nil, err, kind
					end
				else
					summary = s
					windows = windows + 1
					i = j
				end
			end
			if not summary then
				return nil, "nothing to summarize"
			end
			return summary, nil, nil, { windows = windows, lossy = lossy }
		end

		--- Prefix replay (dsh): the summary request reuses the system prompt, tool declarations and
		--- the messages still in the context, with the instruction appended as the last user
		--- message, so the request prefix hits the prompt cache. Only when everything fits.
		local function replay(msgs, focus)
			local model = summary_model()
			local cur = ctx.llm:current()
			if not (model and cur and model.ref == cur.ref) then
				return nil, "summary model differs (no shared prefix)"
			end
			local system = ctx.context and ctx.context:system_prompt(model) or nil
			local tools = ctx.tools and ctx.tools:definitions(model) or {}
			local extra = tokens((system or "") .. mare.json.encode(tools))
			local need = estimate(msgs)
			if need > window_budget(model, extra) then
				return nil, "too large for one request"
			end
			for _, m in ipairs(msgs) do
				for _, b in ipairs(m.content or {}) do
					if b.type ~= "text" and b.type ~= "tool_call" and b.type ~= "thinking" and b.type ~= "image" then
						return nil, "content that can't be replayed"
					end
				end
			end
			local messages = table.copy(msgs)
			messages[#messages + 1] = { role = "user", content = { { type = "text", text = REPLAY .. focus } } }
			return request({ system = system, tools = tools, messages = messages }, need)
		end

		-- ---- cut points ----------------------------------------------------------------------

		--- first kept index: keep about `keep` tokens verbatim; cut only at a user message (clean)
		--- or an assistant message (split turn), never at a tool result (it would orphan its call)
		local function cut_point(msgs, keep)
			local acc, cut = 0, nil
			for i = #msgs, 1, -1 do
				acc = acc + msg_tokens(msgs[i])
				local role = msgs[i].role
				if (role == "user" and not msgs[i].compaction and not msgs[i].preserved) or role == "assistant" then
					cut = i
				end
				if acc >= keep and cut then
					break
				end
			end
			return cut
		end
		local function turn_start(msgs, idx)
			for i = idx, 1, -1 do
				if msgs[i].role == "user" and not msgs[i].compaction and not msgs[i].preserved then
					return i
				end
			end
			return nil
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
			return { read_files = list(read, modified), modified_files = list(modified) }
		end

		-- ---- stages --------------------------------------------------------------------------

		local function persist_projection(map, n, method, msgs)
			local before = estimate(msgs)
			local new
			if ctx.session and ctx.session.append_prune then
				local err
				new, err = ctx.session:append_prune(map, { method = method, tokens_before = before })
				if not new then
					return nil, err
				end
			else
				new = {}
				for _, m in ipairs(msgs) do
					if map[m] then
						local c = table.copy(m)
						c.content, c.pruned = map[m], true
						new[#new + 1] = c
					else
						new[#new + 1] = m
					end
				end
			end
			ctx.agent:set_messages(new)
			changed(new)
			return new, before, estimate(new)
		end

		local stage_impl = {}

		--- prune: old tool outputs above the size limit → head + tail + where the original is.
		--- The most recent `prune_protect_tokens` stay; only done when it saves enough (it changes
		--- the request prefix once). Messages after the prompt-cache boundary go first (oh-my-pi);
		--- the cached prefix is touched only when that isn't enough and the context is over the
		--- threshold anyway (a summary would break the cache entirely).
		function stage_impl.prune(st)
			local msgs = ctx.agent:messages()
			local acc, protect_from = 0, #msgs + 1
			for i = #msgs, 1, -1 do
				acc = acc + msg_tokens(msgs[i])
				if acc > cfg.prune_protect_tokens then
					break
				end
				protect_from = i
			end
			local cached = 0
			if ctx.usage and usage_version == version then
				cached = (ctx.usage:totals() or {}).last_cache_read or 0
			end
			local function plan(skip_cached)
				local map, n, saved, offset = {}, 0, 0, 0
				for i = 1, protect_from - 1 do
					local m = msgs[i]
					local mt = msg_tokens(m)
					offset = offset + mt
					if not (skip_cached and offset <= cached) and m.role == "tool_result" and not m.pruned then
						local t = text_of(m)
						local len = cp_len(t)
						if len > cfg.prune_tool_result_chars then
							local id = id_of(m)
							local where = id
									and ("session log %s, entry %s"):format(session_path() or "(this session)", id)
								or "the session log"
							-- dsh PRUNE_MARKER, plus where the original is (SPEC §5.5.1)
							local note = ("\n\n[... tool result middle pruned (%d characters; the full output is in %s) ...]\n\n"):format(
								len - cfg.prune_head_chars - cfg.prune_tail_chars,
								where
							)
							local repl = {
								{
									type = "text",
									text = cp_head(t, cfg.prune_head_chars) .. note .. cp_tail(t, cfg.prune_tail_chars),
								},
							}
							map[m] = repl
							n = n + 1
							saved = saved + mt - tokens(repl[1].text)
						end
					end
				end
				return map, n, saved
			end
			local map, n, saved = plan(cached > 0)
			if saved < cfg.prune_min_saving_tokens and cached > 0 and st.over then
				map, n, saved = plan(false)
			end
			if n == 0 or (saved < cfg.prune_min_saving_tokens and not st.force_prune) then
				return false, n == 0 and "no old tool output to prune" or "pruning would save too little"
			end
			local new, before, after = persist_projection(map, n, "prune", msgs)
			if not new then
				return false, before
			end
			ctx:emit("compact/pruned", { count = n, tokens_before = before, tokens_after = after })
			return true
		end

		local function attachment_dir()
			local p = session_path()
			if p then
				return (p:gsub("%.jsonl$", "")) .. ".attachments"
			end
			return mare.paths.state .. "/attachments/" .. (ctx.session and ctx.session:info().id or "unsaved")
		end
		local EXT = { ["image/png"] = "png", ["image/jpeg"] = "jpg", ["image/gif"] = "gif", ["image/webp"] = "webp" }

		--- write one image block to a file; returns the path or nil
		local function write_image(b, stem)
			local ok, bytes = pcall(mare.crypto.base64_decode, b.data or "")
			if not ok or not bytes or bytes == "" then
				return nil
			end
			local dir = attachment_dir()
			mare.fs.mkdir(dir)
			local path = ("%s/%s.%s"):format(dir, stem, EXT[b.mime or ""] or "bin")
			if mare.fs.exists(path) or mare.fs.write(path, bytes, { atomic = true }) then
				return path
			end
			return nil
		end

		--- images of `msgs` (except the most recent `keep`, or all when keep = 0) → file references.
		--- Returns the replacement map and how many images were offloaded / couldn't be.
		local function offload_plan(msgs, keep, from, to)
			local seen, map, n, failed = 0, {}, 0, 0
			for i = #msgs, 1, -1 do
				local m = msgs[i]
				-- dsh: only input messages (user / tool results); assistant output is never touched
				local inside = i >= (from or 1) and i <= (to or #msgs) and m.role ~= "assistant"
				local content, touched = nil, false
				for bi = #(m.content or {}), 1, -1 do
					local b = m.content[bi]
					if b.type == "image" then
						seen = seen + 1
						if seen > keep and inside then
							local stem = (id_of(m) or ("m" .. i)) .. "-" .. bi
							local path = write_image(b, stem)
							if path then
								content = content or table.copy(m.content)
								content[bi] = {
									type = "text",
									-- Kimi mediaProjection wording, with the file it was written to
									text = ("[Attachment: %s (read-only image offloaded to save context; re-read the file to view it)]"):format(
										path
									),
								}
								touched = true
								n = n + 1
							else
								failed = failed + 1
							end
						end
					end
				end
				if touched then
					map[m] = content
				end
			end
			return map, n, failed
		end

		--- offload: images older than the most recent `offload_keep_images` → attachment files
		function stage_impl.offload(_)
			local msgs = ctx.agent:messages()
			local map, n = offload_plan(msgs, cfg.offload_keep_images)
			if n == 0 then
				return false, "no older images to offload"
			end
			local new, before, after = persist_projection(map, n, "offload", msgs)
			if not new then
				return false, before
			end
			ctx:emit("compact/offloaded", { count = n, tokens_before = before, tokens_after = after })
			return true
		end

		--- commit a summary stage's result atomically: persisted first, then swapped in
		local function commit(summary_text, kept, tokens_before, details, extra)
			local new
			if ctx.session then
				local err
				new, err = ctx.session:append_compaction(summary_text, kept[1], tokens_before, details, extra)
				if not new then
					return nil, err
				end
			else
				new = {}
				for _, pm in ipairs(extra.preserved or {}) do
					local m = table.copy(pm)
					m.preserved = true
					new[#new + 1] = m
				end
				new[#new + 1] = {
					role = "user",
					compaction = true,
					summary = summary_text,
					details = details,
					method = extra.method,
					remote = extra.remote,
					content = {
						{
							type = "text",
							text = "The conversation history before this point was compacted into the following summary:\n\n<summary>\n"
								.. summary_text
								.. "\n</summary>",
						},
					},
				}
				for _, m in ipairs(kept) do
					new[#new + 1] = m
				end
			end
			ctx.agent:set_messages(new)
			changed(new)
			compactions = compactions + 1
			return new
		end

		--- Kimi context-recovery-footer.md (MIT), adapted to mare's session log
		local function recovery_footer(first, last)
			local a, b = first and id_of(first), last and id_of(last)
			local where = session_path()
			if not (a and b and where) then
				return "\n\n<recovery>\nThe compacted messages are kept in this session's log (not saved to disk in this session). "
					.. "Ask the user if you need their exact wording.\n</recovery>"
			end
			return (
				"\n\n<recovery>\n## Context Recovery\nEverything before this note is still on disk in this session's log "
				.. "(read-only, append-only):\n  %s\n  summarized: entries %s … %s\n"
				.. "If you need exact command output, file contents, error text, or the wording of an earlier request, "
				.. "look it up there instead of guessing. Format: one JSON entry per line with `id` and `parent`; the "
				.. 'conversation is in `type = "message"` entries; `compaction` and `prune` entries mark earlier '
				.. "compaction (older lines stay in the file). Lines can be long: grep for a keyword or an id, then read "
				.. "only that line.\n</recovery>"
			):format(where, a, b)
		end

		--- remote: provider-side compaction (OpenAI /responses/compact). Replaces the whole
		--- context with the provider's compacted history; falls back to local on any failure.
		function stage_impl.remote(st)
			if not cfg.remote or not ctx.llm.compact_remote then
				return false, "disabled"
			end
			local msgs = ctx.agent:messages()
			if #msgs < 2 then
				return false, "nothing to compact"
			end
			local model = ctx.llm:current()
			local res, err = ctx.llm:compact_remote({
				model = model,
				system = ctx.context and ctx.context:system_prompt(model) or "",
				tools = ctx.tools and ctx.tools:definitions(model) or {},
				messages = msgs,
				session_id = ctx.session and ctx.session:info().id or nil,
				cancel = token,
			})
			if not res then
				return false, err
			end
			local size = tokens(mare.json.encode(res.items))
			if size > threshold(model) then
				return false, "the provider's compacted history is still too large"
			end
			local tokens_before = estimate(msgs)
			local prev_details
			for _, m in ipairs(msgs) do
				if m.compaction then
					prev_details = m.details
				elseif not m.preserved then
					break
				end
			end
			local files = track_files(msgs, prev_details)
			local text = REMOTE_PLACEHOLDER .. recovery_footer(msgs[1], msgs[#msgs])
			local new, cerr = commit(text, {}, tokens_before, files, {
				method = "remote",
				range = { msgs[1], msgs[#msgs] },
				tokens_after = size,
				remote = { provider = res.provider, model = res.model, items = res.items },
			})
			if not new then
				return false, cerr
			end
			st.summary = text
			return true
		end

		--- local: windowed structured summary of everything before the cut point
		function stage_impl.local_(st)
			local msgs = ctx.agent:messages()
			if #msgs < 3 then
				return false, "nothing to compact"
			end
			local model = ctx.llm:current()
			-- keep enough recent context, but land in the hysteresis band
			local keep = math.max(1, math.min(cfg.keep_recent_tokens, target(model) // 2))
			local cut = cut_point(msgs, keep)
			if not cut or cut <= 1 then
				return false, "nothing to compact"
			end
			local prev, start = nil, 1
			while start <= #msgs and (msgs[start].compaction or msgs[start].preserved) do
				if msgs[start].compaction then
					prev = msgs[start]
				end
				start = start + 1
			end
			if cut <= start and not prev then
				return false, "nothing to compact"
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
				return false, "nothing to compact"
			end
			-- images inside the summarized range are written out first (never silently dropped)
			local omap, on = offload_plan(msgs, 0, start, cut - 1)
			if on > 0 then
				local new = persist_projection(omap, on, "offload", msgs)
				if new then
					return stage_impl.local_(st) -- recompute on the offloaded context
				end
			end

			local snapshot_len, snapshot_last = #msgs, msgs[#msgs]
			local focus = (st.instructions and st.instructions ~= "") and ("\n\nAdditional focus: " .. st.instructions)
				or ""
			ctx:emit("compact/start", { messages = cut - 1 })
			local summary, err, info
			-- single request with the cached prefix when there's no split turn and it all fits
			if not prefix then
				local range = {}
				for i = 1, cut - 1 do
					range[#range + 1] = msgs[i]
				end
				summary = replay(range, focus)
			end
			if not summary then
				local e
				if #history > 0 or prev then
					summary, e, _, info = fold(history, {
						prompt = SUMMARIZE .. focus,
						update = UPDATE .. focus,
						previous = prev and (prev.summary or text_of(prev)) or nil,
						allow_lossy = st.allow_lossy,
					})
					if not summary then
						return false, e
					end
				end
				if prefix then
					local p
					p, e = fold(prefix, { prompt = TURN_PREFIX, update = UPDATE, allow_lossy = st.allow_lossy })
					if not p then
						return false, e
					end
					summary = (summary and (summary .. "\n\n---\n\n") or "")
						.. "**Turn context (split turn):**\n\n"
						.. p
				end
			end
			if not summary then
				return false, err or "summarization failed"
			end
			-- Kimi: the history changed while summarizing (e.g. the user stepped in) → discard
			local now = ctx.agent:messages()
			if #now ~= snapshot_len or now[#now] ~= snapshot_last then
				return false, "the conversation changed during compaction; result discarded"
			end

			local summarized = {}
			for i = start, cut - 1 do
				summarized[#summarized + 1] = msgs[i]
			end
			local files = track_files(summarized, prev and prev.details)
			local full = summary
			if info and info.lossy and info.lossy > 0 then
				full = full
					.. ("\n\n_Note: %d part(s) of the compacted history (binary content) could not be read; this summary is lossy there._"):format(
						info.lossy
					)
			end
			if #files.read_files > 0 then
				full = full .. "\n\n<read-files>\n" .. table.concat(files.read_files, "\n") .. "\n</read-files>"
			end
			if #files.modified_files > 0 then
				full = full
					.. "\n\n<modified-files>\n"
					.. table.concat(files.modified_files, "\n")
					.. "\n</modified-files>"
			end
			-- Kimi: the live todo list, not the model's paraphrase of it
			if ctx.todo and ctx.todo.render then
				local ok, t = pcall(ctx.todo.render, ctx.todo)
				if ok and type(t) == "string" and t:find("%S") then
					full = full .. "\n\n## Current Todo List\n" .. t
				end
			end
			full = full .. recovery_footer(summarized[1], summarized[#summarized])

			-- user messages of the summarized range kept verbatim, newest first (Codex / Kimi): the
			-- most recent one always (never truncated), older ones while within the budget
			local preserved, budget = {}, cfg.recent_user_tokens
			local last_user_kept = false
			for i = #msgs, cut, -1 do
				if msgs[i].role == "user" and not msgs[i].compaction and not msgs[i].preserved then
					last_user_kept = true -- the newest user message is in the kept tail
					break
				end
			end
			for i = cut - 1, start, -1 do
				local m = msgs[i]
				if m.role == "user" and not m.compaction and not m.preserved then
					local t = msg_tokens(m)
					if not last_user_kept then
						table.insert(preserved, 1, m)
						budget = budget - t
						last_user_kept = true
					elseif t <= budget then
						table.insert(preserved, 1, m)
						budget = budget - t
					else
						break -- this and older ones live on in the summary only
					end
				end
			end
			local kept = {}
			for i = cut, #msgs do
				kept[#kept + 1] = msgs[i]
			end
			local tokens_before = estimate(msgs)
			local new, cerr = commit(full, kept, tokens_before, files, {
				method = "local",
				range = { summarized[1], summarized[#summarized] },
				preserved = preserved,
			})
			if not new then
				return false, cerr
			end
			st.summary, st.split = full, split
			return true
		end

		-- registry: name → fn(state) -> changed, reason (plugins add or replace stages)
		local stages = {
			prune = stage_impl.prune,
			offload = stage_impl.offload,
			remote = stage_impl.remote,
			["local"] = stage_impl.local_,
		}
		local SUMMARY_STAGES = { remote = true, ["local"] = true }

		local compact = {}

		--- register_stage(name, fn, opts?) → plugins add a stage or replace a built-in one;
		--- opts.summary = true makes it count as a summary stage. Order comes from cfg.stages.
		function compact.register_stage(_, caller, name, fn, opts)
			local prevfn = stages[name]
			stages[name] = fn
			if opts and opts.summary then
				SUMMARY_STAGES[name] = true
			end
			if caller and caller.on_dispose then
				caller:on_dispose(function()
					stages[name] = prevfn
				end)
			end
		end
		function compact.stages(_, _)
			return table.copy(cfg.stages)
		end
		function compact.measure(_, _)
			return measure()
		end
		function compact.threshold(_, _, model)
			return threshold(model)
		end
		function compact.context_version(_, _)
			return version
		end
		--- consecutive overflow → compact → retry rounds the agent allows (Kimi: 3)
		function compact.overflow_limit(_, _)
			return cfg.max_overflow_compactions
		end
		--- fold(msgs, opts) → summary | nil, err: windowed summary with the compaction budget
		--- (branch summaries use it, SPEC §5.5.1 part four). opts: {prompt, system?, update?}
		function compact.fold(_, _, msgs, opts)
			opts = opts or {}
			token = token or mare.task.token()
			local s, err = fold(msgs, {
				prompt = opts.prompt or SUMMARIZE,
				update = opts.update,
				system = opts.system,
				previous = opts.previous,
				allow_lossy = opts.allow_lossy,
			})
			token = nil
			return s, err
		end

		--- abort(): cancel a running compaction
		function compact.abort(_, _)
			if token then
				token:cancel()
			end
		end

		--- run(instructions?, opts?) → true | nil, reason
		--- opts: {cancel, reason = "auto"|"overflow"|"manual" (default manual), only = stage name,
		---        allow_lossy}
		--- auto stops as soon as the context is below the threshold; manual / overflow continue
		--- until a summary stage succeeds (an overflow means the estimate can't be trusted).
		function compact.run(_, _, instructions, opts)
			opts = opts or {}
			if busy then
				return nil, "already compacting"
			end
			local reason = opts.reason or "manual"
			local model = ctx.llm:current()
			local limit = threshold(model)
			local before = measure()
			local handled =
				ctx:bail("compact/before", { reason = reason, tokens = before, threshold = limit, only = opts.only })
			if handled == false then
				return nil, "compaction cancelled by a plugin"
			elseif handled ~= nil then
				return true
			end
			busy = true
			token = opts.cancel or mare.task.token()
			local st = {
				reason = reason,
				instructions = instructions,
				over = before > limit,
				force_prune = opts.only == "prune" or reason == "overflow",
				allow_lossy = opts.allow_lossy,
			}
			local order = opts.only and { opts.only } or cfg.stages
			local did, summarized, errs = false, false, {}
			local ok, perr = pcall(function()
				for _, name in ipairs(order) do
					local fn = stages[name]
					if fn then
						local tb = measure()
						ctx:emit("compact/stage", { stage = name, phase = "before", tokens = tb })
						local good, why = fn(st)
						local ta = measure()
						ctx:emit("compact/stage", {
							stage = name,
							phase = "after",
							changed = good == true,
							reason = why,
							tokens_before = tb,
							tokens_after = ta,
						})
						if good then
							did = true
							if SUMMARY_STAGES[name] then
								summarized = true
							end
						elseif why then
							errs[#errs + 1] = name .. ": " .. tostring(why)
						end
						if token:is_cancelled() then
							errs[#errs + 1] = "cancelled"
							break
						end
						if opts.only then
							break
						end
						if reason == "auto" and ta <= limit then
							break
						end
						if reason ~= "auto" and summarized then
							break
						end
					end
				end
			end)
			busy = false
			token = nil
			if not ok then
				errs[#errs + 1] = tostring(perr)
			end
			local after = measure()
			local success
			if opts.only then
				success = did
			elseif reason == "auto" then
				-- below the threshold, or a summary was written (what's left is the kept tail)
				success = after <= limit or summarized
			else
				success = summarized
			end
			local err = not success and (#errs > 0 and table.concat(errs, "; ") or "nothing to compact") or nil
			ctx:emit("compact/end", {
				summary = st.summary,
				tokens_before = before,
				tokens_after = after,
				split = st.split,
				error = err,
				changed = did,
			})
			ctx:emit(
				"compact/after",
				{ reason = reason, ok = success, error = err, tokens_before = before, tokens_after = after }
			)
			if success then
				warned_near = false
			end
			if success and compactions > cfg.warn_after_compactions and not warned_long and mare.ui.connected() then
				warned_long = true
				ui.notify(
					"Long sessions with many compactions lose accuracy — consider starting a new session",
					"info"
				)
			end
			if not success then
				return nil, err
			end
			return true
		end

		--- prune(threshold?) → true when pruning brought the context under `threshold`
		function compact.prune(self, caller, limit)
			local ok = compact.run(self, caller, nil, { only = "prune" })
			if not ok then
				return false
			end
			return limit == nil or measure() <= limit
		end
		ctx:provide("compact", compact)

		-- after a failed auto-compaction, wait before trying again (doubling backoff)
		local fail_backoff, retry_at = nil, 0

		-- before each request (and so after each batch of tool results): compact when over the
		-- threshold; a status hint when within 10% of it (Kimi contextBudgetReminder)
		ctx:on("context/transform", function(msgs, model)
			if cfg.auto and model and model.context_window then
				local limit = threshold(model)
				local used = measure(msgs)
				if used > limit and mare.task.clock() >= retry_at then
					local ok = compact.run(compact, ctx, nil, { reason = "auto" })
					if ok then
						fail_backoff, retry_at = nil, 0
						msgs = table.copy(ctx.agent:messages())
					else
						fail_backoff =
							math.min((fail_backoff or cfg.failure_backoff_ms / 2) * 2, cfg.failure_backoff_max_ms)
						retry_at = mare.task.clock() + fail_backoff
					end
				elseif used > limit * 0.9 and not warned_near then
					warned_near = true
					ctx:emit("compact/approaching", { tokens = used, threshold = limit })
					if mare.ui.connected() then
						ui.notify("Context is nearly full — it will be compacted soon", "info")
					end
				end
			end
			-- Old tool outputs are NOT rewritten per request: that would change the request prefix
			-- and defeat prompt caching (SPEC §5.5); they shrink only in a compaction stage.
			return msgs
		end, { priority = 10 })

		ctx:on("session/new", function()
			compactions, warned_long, warned_near = 0, false, false
			version = version + 1
		end)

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
				if ev.changed then
					ui.notify("Compaction incomplete: " .. ev.error, "warning")
				else
					ui.notify("Compaction failed: " .. ev.error, "error")
				end
				return
			end
			local id = mare.ui.push("info", {
				node = ui.Line({
					ui.Span("◆ "):hl("MareMark"),
					ui.Span(
						("Compacted conversation (%dk → %dk tokens)"):format(
							ev.tokens_before // 1000,
							ev.tokens_after // 1000
						)
					):hl("MareMuted"),
				}),
				expanded = ev.summary and ui.Markdown(ev.summary) or nil,
			})
			mare.ui.finish(id)
		end)

		-- Esc stops a running /compact
		ctx:on("key/interrupt", function()
			compact.abort(compact, ctx)
		end)

		if ctx.commands then
			local ONLY = { prune = "prune", offload = "offload", ["local"] = "local", remote = "remote" }
			ctx.commands:register("compact", {
				description = "Compact the conversation (/compact [focus] | prune | offload | local | remote)",
				run = function(args)
					if ctx.agent:busy() then
						ui.notify("Wait for the current run to finish", "warning")
						return
					end
					local word, rest = (args or ""):match("^%s*(%S*)%s*(.-)%s*$")
					local only = ONLY[word]
					local focus = only and rest or args
					ctx:spawn(function()
						local ok, err = compact.run(compact, ctx, focus, { only = only })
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
