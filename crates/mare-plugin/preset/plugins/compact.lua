-- compact: staged context compaction (SPEC §5.5.1). Measure first, avoid model calls when
-- possible, never replace what wasn't summarized, the original always stays in the session log.
--
-- Translated from pi (packages/coding-agent/src/core/compaction, MIT; prompts verbatim), Codex
-- (core/src/compact.rs, compact_remote.rs, context_manager/history.rs; Apache-2.0), DeepSeek
-- Harness (packages/compaction/*, MIT) and Kimi Code (agent-core-v2 fullCompaction, MIT) — see
-- THIRD_PARTY_NOTICES.md.
--
-- Threshold (dsh compaction-basic config.ts): min(0.8 × window, window − output reserve −
-- headroom_tokens); a model whose message or pressure budget is ≤ 0 is a configuration error.
--
-- Stages (in `stages` order; re-measured after each, stop once below the threshold — dsh
-- prune-then-remeasure):
--   prune    old tool outputs → head + tail + where the original is (dsh tool-result-pruner,
--            oh-my-pi pruneToolOutputs); persisted on its own, never undone
--   offload  older images → attachment files referenced by path (Kimi mediaProjection, dsh
--            image-offload); persisted on its own, never undone
--   remote   provider-side compaction (OpenAI /responses/compact, Codex compact_remote.rs)
--   local    structured summary, incremental (pi): previous summary + newer messages merged
--            with the UPDATE prompt, so the input is bounded. A request that is still too long
--            drops the oldest protocol units (a tool call with its results, Codex history.rs);
--            the previous summary is never dropped; what was dropped is recorded and said.
-- A summary stage is one atomic replacement: summarized, checked, persisted, then swapped in —
-- otherwise nothing changes.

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

local REMOTE_PLACEHOLDER = "The earlier conversation was compacted by the model provider's server; its "
	.. "content is only readable by that provider's models."

return {
	name = "compact",
	inject = { "agent", "llm" },
	optional = { "session", "usage", "commands", "context", "tools", "todo" },
	provide = { "compact" },
	config = {
		auto = true,
		-- trigger (dsh compaction-basic): min(threshold_ratio × window, window − output reserve −
		-- headroom_tokens); or an explicit percent / token count, also per model:
		-- model_thresholds = { ["openai/gpt-6.1-terra"] = { percent = 80, headroom_tokens = 32768 } }
		threshold_ratio = 0.8,
		headroom_tokens = 65536,
		threshold_percent = nil,
		threshold_tokens = nil,
		model_thresholds = {},
		keep_recent_tokens = 20000, -- recent context kept verbatim after a summary (dsh retain)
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
		remote = true, -- the provider-side compaction stage (can also be removed from `stages`)
		summary_model = nil, -- e.g. a cheaper model ref for local summaries
		summary_max_tokens = nil, -- output cap of a summary request; default headroom (dsh)
		failure_backoff_ms = 30000,
		failure_backoff_max_ms = 600000,
	},
	apply = function(ctx, cfg)
		local busy = false
		local token = nil -- cancellation for the running stage (Esc / abort)
		local version = 0 -- context version: bumped whenever compaction changes the context
		local usage_version = -1 -- the version the provider-reported usage belongs to
		local warned_near = false

		-- one token estimate everywhere (SPEC §5.5.1): mare.text.tokens — bytes / 4 for text (Codex
		-- approx_token_count), a constant per inline image instead of its base64 (pi
		-- ESTIMATED_IMAGE_CHARS); /context's breakdown uses the same pieces
		local function tokens(s)
			return mare.text.tokens(s)
		end
		local function msg_tokens(m)
			if m.remote and m.remote.items then
				return tokens(m.remote.items)
			end
			return tokens(m.content or {})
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
			return mare.text.cut(s, n, { unit = "chars" })
		end
		local function cp_tail(s, n)
			return mare.text.cut(s, n, { keep = "tail", unit = "chars" })
		end
		local function id_of(m)
			return ctx.session and ctx.session:id_of(m) or nil
		end
		local function session_path()
			return ctx.session and ctx.session:info().path or nil
		end

		--- what every request carries besides the messages: the system prompt and the tool
		--- declarations (Codex history.rs estimate_token_count adds the base instructions). Cached
		--- per model, system prompt and tool list; MCP servers with many tools weigh a lot here.
		local overhead_cache = {}
		local function overhead(model)
			if not model then
				local okm, m = pcall(ctx.llm.current, ctx.llm)
				model = okm and m or nil
			end
			local system, defs = "", {}
			if ctx.context then
				local ok, sp = pcall(ctx.context.system_prompt, ctx.context, model)
				system = ok and type(sp) == "string" and sp or ""
			end
			if ctx.tools then
				local ok, d = pcall(ctx.tools.definitions, ctx.tools, model)
				defs = ok and type(d) == "table" and d or {}
			end
			local names = {}
			for i, d in ipairs(defs) do
				names[i] = tostring(d.name)
			end
			local key = (model and model.ref or "") .. "|" .. #system .. "|" .. table.concat(names, ",")
			if overhead_cache.key ~= key then
				overhead_cache = { key = key, system = tokens(system), tools = #defs > 0 and tokens(defs) or 0 }
			end
			return overhead_cache.system + overhead_cache.tools, overhead_cache
		end

		--- usage = the larger of the provider-reported usage (only while it belongs to the current
		--- context version) and the local estimate (oh-my-pi): messages plus system prompt and
		--- tool declarations — after a compaction the provider's number is void, and the estimate
		--- alone must not leave those out
		local function measure(msgs)
			local used = estimate(msgs or ctx.agent:messages()) + overhead()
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
				ctx.usage:set_context(estimate(new) + overhead())
			end
		end

		--- budgets(model) -> {limit, window, reserved, message, pressure} | nil, configuration error
		--- (dsh compaction-basic config.ts:172-190)
		local function budgets(model)
			model = model or ctx.llm:current()
			local window = model and model.context_window or 128000
			local name = model and (model.ref or model.id) or "the model"
			local per = model and cfg.model_thresholds and cfg.model_thresholds[model.ref or ""] or {}
			local headroom = per.headroom_tokens or cfg.headroom_tokens
			local reserved = model and model.max_output and math.min(model.max_output, 32000) or 0
			local message = window - reserved
			if message <= 0 then
				return nil,
					("compaction: %s reserves %d output tokens of its %d-token window, leaving no message budget; "):format(
						name,
						reserved,
						window
					) .. "configure a larger context_window or a smaller max_output for it"
			end
			local pressure = message - headroom
			if pressure <= 0 then
				return nil,
					("compaction: %s reserves %d output tokens and %d headroom tokens of its %d-token window, "):format(
						name,
						reserved,
						headroom,
						window
					) .. "leaving no pressure budget; lower compact.headroom_tokens (or the model's), or its max_output"
			end
			local limit
			if per.tokens or cfg.threshold_tokens then
				limit = per.tokens or cfg.threshold_tokens
			elseif per.percent or cfg.threshold_percent then
				limit = math.floor(window * (per.percent or cfg.threshold_percent) / 100)
			else
				limit = math.floor(math.min(window * (per.ratio or cfg.threshold_ratio), pressure))
			end
			if cfg.keep_recent_tokens >= limit then
				return nil,
					("compaction: keep_recent_tokens (%d) must be below the compaction threshold (%d) for %s"):format(
						cfg.keep_recent_tokens,
						limit,
						name
					)
			end
			return {
				limit = limit,
				window = window,
				reserved = reserved,
				message = message,
				pressure = pressure,
				headroom = headroom,
			}
		end
		local function threshold(model)
			local b, err = budgets(model)
			return b and b.limit or nil, err
		end

		-- a model whose budgets don't work is a configuration error the moment it is selected
		local function check_model(model)
			local _, err = budgets(model)
			if err then
				ctx:emit("agent/notice", { level = "error", text = err })
				if mare.ui.connected() then
					ui.notify(err, "error")
				end
			end
			return err
		end
		ctx:on("llm/model-changed", function(ev)
			check_model(ev and ev.model)
		end)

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
				return nil, "compaction cancelled", "cancelled"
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

		--- protocol units (Codex context_manager/history.rs `remove_first_item` +
		--- `remove_corresponding_for`): an assistant message with tool calls and the results of those
		--- calls form one unit — dropped together, never apart
		local function units_of(msgs)
			local units, i = {}, 1
			while i <= #msgs do
				local m = msgs[i]
				local u, j = { m }, i + 1
				if m.role == "assistant" then
					local ids = {}
					for _, b in ipairs(m.content or {}) do
						if b.type == "tool_call" and b.id then
							ids[b.id] = true
						end
					end
					while j <= #msgs and msgs[j].role == "tool_result" and ids[msgs[j].tool_call_id or ""] do
						u[#u + 1] = msgs[j]
						j = j + 1
					end
				end
				units[#units + 1] = u
				i = j
			end
			return units
		end
		--- flatten units into messages, checking call/result pairing first: a result whose call
		--- isn't in the request is removed (the API rejects it)
		local function flatten(units)
			local out, calls = {}, {}
			for _, u in ipairs(units) do
				for _, m in ipairs(u) do
					if m.role == "assistant" then
						for _, b in ipairs(m.content or {}) do
							if b.type == "tool_call" and b.id then
								calls[b.id] = true
							end
						end
						out[#out + 1] = m
					elseif m.role == "tool_result" then
						if calls[m.tool_call_id or ""] then
							out[#out + 1] = m
						end
					else
						out[#out + 1] = m
					end
				end
			end
			return out
		end

		-- pi utils.ts TOOL_RESULT_MAX_CHARS: a summary request that doesn't fit first cuts each tool
		-- result (in the request copy only) to this many characters, then drops oldest units
		local SUMMARY_TOOL_RESULT_CHARS = 2000
		local function trim_result(m)
			if m.role ~= "tool_result" then
				return m
			end
			local content, cut = {}, false
			for i, b in ipairs(m.content or {}) do
				if b.type == "text" and cp_len(b.text or "") > SUMMARY_TOOL_RESULT_CHARS then
					content[i] = {
						type = "text",
						text = cp_head(b.text, SUMMARY_TOOL_RESULT_CHARS)
							.. ("\n\n[... %d more characters truncated]"):format(
								cp_len(b.text) - SUMMARY_TOOL_RESULT_CHARS
							),
					}
					cut = true
				else
					content[i] = b
				end
			end
			if not cut then
				return m
			end
			local c = table.copy(m)
			c.content = content
			return c
		end

		--- Summarize `units` (pi incremental summary, dsh cache-friendly replay): the request replays
		--- the current system prompt, tool declarations and the protected prefix (earlier summary,
		--- preserved user messages) followed by the units, with the instruction as the last user
		--- message; tool_choice = none (once more without tools if the model still calls one). Too
		--- long → cut every tool result to 2000 characters (pi), then drop the oldest unit and retry
		--- (Codex compact.rs:310-316); `prefix` is never dropped. Returns summary, dropped (units) |
		--- nil, err, kind.
		local function summarize(prefix, units, instruction)
			local model = summary_model()
			local b = budgets(model)
			if not b then
				return nil, select(2, budgets(model))
			end
			local out_cap = math.min(cfg.summary_max_tokens or b.headroom, model.max_output or b.headroom)
			local input_budget = b.window - out_cap
			-- a single message larger than the window can't be summarized: fail, replace nothing
			for _, u in ipairs(units) do
				for _, m in ipairs(u) do
					local t = msg_tokens(trim_result(m))
					if t > input_budget then
						return nil,
							("message %s is %d tokens; the summary model's window allows %d — nothing replaced"):format(
								id_of(m) or ("(" .. m.role .. ")"),
								t,
								input_budget
							),
							"too_large"
					end
				end
			end
			local system = ctx.context and ctx.context:system_prompt(model) or SYSTEM
			local tools = ctx.tools and ctx.tools:definitions(model) or {}
			local instr = { role = "user", content = { { type = "text", text = instruction } } }
			local dropped, without_tools, trimmed = {}, false, false
			while true do
				local msgs = table.copy(prefix)
				for _, m in ipairs(flatten(units)) do
					msgs[#msgs + 1] = trimmed and trim_result(m) or m
				end
				msgs[#msgs + 1] = instr
				local extra = tokens(system or "") + (#tools > 0 and tokens(tools) or 0)
				local need = estimate(msgs) + extra
				local s, err, kind
				if need > input_budget then
					kind = "context_overflow"
					err = "the summary request is longer than the window"
				else
					s, err, kind = request({
						system = system,
						tools = tools,
						tool_choice = "none",
						max_tokens = out_cap,
						messages = msgs,
					}, need - extra)
				end
				if s then
					return s, dropped
				end
				local trimmable = false
				if kind == "context_overflow" and not trimmed then
					for _, m in ipairs(flatten(units)) do
						trimmable = trimmable or trim_result(m) ~= m
					end
				end
				if kind == "tool_call" and #tools > 0 and not without_tools then
					tools, without_tools = {}, true
				elseif trimmable then
					trimmed = true
				elseif kind == "context_overflow" and #units > 0 then
					dropped[#dropped + 1] = table.remove(units, 1)
				else
					local alt =
						ctx:waterfall("compact/summary-error", { error = err, kind = kind, messages = flatten(units) })
					if type(alt) == "table" and type(alt.summary) == "string" and alt.summary:find("%S") then
						return alt.summary, dropped
					end
					return nil, err, kind
				end
			end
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
		local PRUNE_MARK = "tool result middle pruned"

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
					offset = offset + msg_tokens(m)
					-- `m.pruned` only says the content was projected (prune or offload): a result whose
					-- images were offloaded still has prunable text; text already pruned carries the
					-- marker (dsh tool-result-pruner keeps the two apart)
					if not (skip_cached and offset <= cached) and m.role == "tool_result" then
						local content, gain = nil, 0
						-- block by block: only text shrinks; images and other blocks stay as they are
						-- (SPEC §5.5.1: images are never silently dropped)
						for bi, b in ipairs(m.content or {}) do
							local t = b.type == "text" and b.text or nil
							local len = t and cp_len(t) or 0
							if len > cfg.prune_tool_result_chars and not t:find(PRUNE_MARK, 1, true) then
								local id = id_of(m)
								local where = id
										and ("session log %s, entry %s"):format(session_path() or "(this session)", id)
									or "the session log"
								-- dsh PRUNE_MARKER, plus where the original is (SPEC §5.5.1)
								local note = ("\n\n[... %s (%d characters; the full output is in %s) ...]\n\n"):format(
									PRUNE_MARK,
									len - cfg.prune_head_chars - cfg.prune_tail_chars,
									where
								)
								local text = cp_head(t, cfg.prune_head_chars)
									.. note
									.. cp_tail(t, cfg.prune_tail_chars)
								content = content or table.copy(m.content)
								content[bi] = { type = "text", text = text }
								gain = gain + tokens(t) - tokens(text)
							end
						end
						if content then
							map[m] = content
							n = n + 1
							saved = saved + gain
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
			return new
		end

		--- the model's part of a stored summary: what mare appended (dropped-range note, file lists,
		--- todo list, recovery footer) and the compaction wrapper come off before it is reused as
		--- <previous-summary> — otherwise each compaction carries them into the next and mare
		--- appends them once more
		local function strip_summary(text)
			text = tostring(text or "")
			if text:find("^The conversation history before this point was compacted") then
				text = text:match("<summary>\n(.*)\n</summary>%s*$") or text
			end
			text = text:gsub("\n\n<recovery>\n.*$", "")
			text = text:gsub("\n\n## Current Todo List\n.*$", "")
			text = text:gsub("\n\n<modified%-files>\n.-\n</modified%-files>", "")
			text = text:gsub("\n\n<read%-files>\n.-\n</read%-files>", "")
			text = text:gsub("\n\n_Note: the earliest %d+ message%(s%).-/tree%._", "")
			return text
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
		--- context with the provider's compacted history. Falls back to local only on errors that
		--- allow it; a cancel or a policy refusal stops the compaction.
		function stage_impl.remote(st)
			if not cfg.remote or not ctx.llm.compact_remote then
				return false, "disabled"
			end
			-- the provider's compaction takes no instructions: /compact <focus> goes to the local
			-- summary, which does (pi compaction.ts customInstructions)
			if st.instructions and st.instructions:find("%S") then
				return false, "skipped: a focus needs the local summary"
			end
			local msgs = ctx.agent:messages()
			if #msgs < 2 then
				return false, "nothing to compact"
			end
			local model = ctx.llm:current()
			local res, err, kind = ctx.llm:compact_remote({
				model = model,
				system = ctx.context and ctx.context:system_prompt(model) or "",
				tools = ctx.tools and ctx.tools:definitions(model) or {},
				messages = msgs,
				session_id = ctx.session and ctx.session:info().id or nil,
				cancel = token,
			})
			if not res then
				if kind == "cancelled" or kind == "policy" or token:is_cancelled() then
					st.stop = err
				end
				return false, err
			end
			local size = tokens(res.items)
			if size > (threshold(model) or math.huge) then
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
				st.stop = cerr -- a persistence failure stops the compaction
				return false, cerr
			end
			st.summary = text
			return true
		end

		--- user messages kept verbatim, newest first (Codex compact.rs:641-665): while within
		--- `recent_user_tokens`; the one that doesn't fit is truncated to what is left, older ones
		--- live on in the summary only. Candidates are the user messages of the summarized range
		--- and those an earlier compaction kept (Codex compact.rs:526-545 collects every user
		--- message of the history), so a second compaction doesn't lose them.
		local function preserve_users(msgs, start, cut)
			local cands = {}
			for i = cut - 1, start, -1 do
				local m = msgs[i]
				if m.role == "user" and not m.compaction and not m.preserved then
					cands[#cands + 1] = m
				end
			end
			for i = start - 1, 1, -1 do
				if msgs[i].preserved and msgs[i].role == "user" then
					cands[#cands + 1] = msgs[i]
				end
			end
			local preserved, remaining = {}, cfg.recent_user_tokens
			for _, m in ipairs(cands) do
				if remaining <= 0 then
					break
				end
				do
					local t = msg_tokens(m)
					if t <= remaining then
						table.insert(preserved, 1, m)
						remaining = remaining - t
					else
						local text = text_of(m)
						local n = math.max(1, remaining * 3)
						local cut_text = cp_head(text, n)
						while #cut_text > 1 and tokens(cut_text) > remaining do
							n = n * 3 // 4
							cut_text = cp_head(text, n)
						end
						local c = table.copy(m)
						c.content = {
							{ type = "text", text = cut_text .. "\n[... truncated to fit the compacted context ...]" },
						}
						table.insert(preserved, 1, c)
						break
					end
				end
			end
			return preserved
		end

		--- local: incremental structured summary of everything before the cut point
		function stage_impl.local_(st)
			local msgs = ctx.agent:messages()
			if #msgs < 3 then
				return false, "nothing to compact"
			end
			local cut = cut_point(msgs, cfg.keep_recent_tokens)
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
			-- nothing new since the last summary (e.g. /compact twice): no model call, and the kept
			-- user messages stay as they are (pi compaction.ts:901)
			if cut <= start then
				return false, "nothing to compact"
			end
			local split = msgs[cut].role ~= "user"
			local history_end, turn = cut - 1, nil
			if split then
				local ts = turn_start(msgs, cut)
				if ts and ts >= start then
					history_end = ts - 1
					turn = {}
					for i = ts, cut - 1 do
						turn[#turn + 1] = msgs[i]
					end
				end
			end
			local history = {}
			for i = start, history_end do
				history[#history + 1] = msgs[i]
			end
			if #history == 0 and not turn then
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
			-- the protected prefix: preserved user messages — replayed as is (prompt cache) and never
			-- dropped. The earlier summary goes in once, as <previous-summary> in the instruction (pi),
			-- not also as the compaction message; a provider-side (remote) one is only readable as
			-- that message, so it stays in the prefix and the request is a fresh summary
			local prefix = {}
			for i = 1, start - 1 do
				if not msgs[i].compaction or msgs[i].remote then
					prefix[#prefix + 1] = msgs[i]
				end
			end
			ctx:emit("compact/start", { messages = cut - 1 })
			local prev_text = prev and not prev.remote and strip_summary(prev.summary or text_of(prev)) or nil
			local instruction = SYSTEM
				.. "\n\n"
				.. (prev_text and ("<previous-summary>\n" .. prev_text .. "\n</previous-summary>\n\n" .. UPDATE) or SUMMARIZE)
				.. focus
			local units = units_of(history)
			local total_units = #units
			local summary, dropped, kind
			if #units > 0 or (prev and prev.remote) then
				summary, dropped, kind = summarize(prefix, units, instruction)
				if not summary then
					if kind == "cancelled" then
						st.stop = dropped
					end
					return false, dropped
				end
			elseif prev_text then
				summary = prev_text -- only a split turn is new: the previous summary carries over as is
			end
			if turn then
				-- the /compact focus applies to the turn prefix too (pi compaction.ts:1079)
				local p, e, k = summarize({}, units_of(turn), SYSTEM .. "\n\n" .. TURN_PREFIX .. focus)
				if not p then
					if k == "cancelled" then
						st.stop = e
					end
					return false, e
				end
				summary = (summary and (summary .. "\n\n---\n\n") or "") .. "**Turn context (split turn):**\n\n" .. p
			end
			if not summary then
				return false, "summarization failed"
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
			-- lossy degradation (SPEC §5.5.1 part three): say which oldest messages were left out
			local dropped_range
			if dropped and #dropped > 0 then
				local first, last = dropped[1][1], dropped[#dropped][#dropped[#dropped]]
				local n = 0
				for _, u in ipairs(dropped) do
					n = n + #u
				end
				dropped_range =
					{ from = id_of(first), to = id_of(last), messages = n, units = #dropped, of = total_units }
				full = full
					.. ("\n\n_Note: the earliest %d message(s)%s did not fit in the summary request and are not in this summary; the originals are in the session log — read them back with `read` or /tree._"):format(
						n,
						(dropped_range.from and dropped_range.to)
								and (" (entries %s … %s)"):format(dropped_range.from, dropped_range.to)
							or ""
					)
				if mare.ui.connected() then
					ui.notify(
						("Compaction: the earliest %d message(s) didn't fit and were left out of the summary (still in the session log)"):format(
							n
						),
						"warning"
					)
				end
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

			-- user messages of the summarized range kept verbatim (Codex order: before the summary)
			local preserved = preserve_users(msgs, start, cut)
			local kept = {}
			for i = cut, #msgs do
				kept[#kept + 1] = msgs[i]
			end
			local tokens_before = estimate(msgs)
			local details = files
			details.dropped = dropped_range
			local new, cerr = commit(full, kept, tokens_before, details, {
				method = "local",
				range = { summarized[1], summarized[#summarized] },
				preserved = preserved,
				dropped = dropped_range,
			})
			if not new then
				st.stop = cerr -- a persistence failure stops the compaction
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
		--- the context split by source (SPEC §5.2 /context), with the same estimator and the same
		--- pieces as measure() (system prompt and tools from `overhead`, an image =
		--- mare.text.image_tokens), so /context's total and the compaction trigger agree:
		--- {system, instructions, skills, tools, messages, tool_results, images, total}
		local function breakdown()
			local out =
				{ system = 0, instructions = 0, skills = 0, tools = 0, messages = 0, tool_results = 0, images = 0 }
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

		--- measure(opts?) -> tokens the current context uses (provider-reported or estimated);
		--- measure({ by_source = true }) -> the per-source breakdown (see `breakdown`)
		function compact.measure(_, _, opts)
			if type(opts) == "table" and opts.by_source then
				return breakdown()
			end
			return measure()
		end

		--- abort(): cancel a running compaction
		function compact.abort(_, _)
			if token then
				token:cancel()
			end
		end

		--- run(instructions?, opts?) → true | nil, reason
		--- opts: {cancel, reason = "auto"|"overflow"|"manual" (default manual)}
		--- auto stops as soon as the context is below the threshold; manual / overflow continue
		--- until a summary stage succeeds (an overflow means the estimate can't be trusted). A
		--- cancel, a policy refusal or a persistence failure stops at once.
		function compact.run(_, _, instructions, opts)
			opts = opts or {}
			if busy then
				return nil, "already compacting"
			end
			-- summarize given messages without touching the context (/tree branch summaries, SPEC
			-- §5.5.1 part four): the same budget and oldest-first protocol-unit dropping as the
			-- local stage → summary, {dropped = n} | nil, err
			if opts.summarize_only then
				local units = units_of(opts.messages or {})
				if #units == 0 then
					return nil, "nothing to summarize"
				end
				busy = true
				local ok, summary, dropped, kind = pcall(summarize, {}, units, instructions or "")
				busy = false
				if not ok then
					return nil, tostring(summary)
				end
				if not summary then
					return nil, dropped, kind
				end
				return summary, { dropped = #(dropped or {}) }
			end
			local reason = opts.reason or "manual"
			local model = ctx.llm:current()
			local limit, cerr = threshold(model)
			if not limit then
				return nil, cerr
			end
			local before = measure()
			local handled = ctx:bail("compact/before", { reason = reason, tokens = before, threshold = limit })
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
				force_prune = reason == "overflow",
			}
			local did, summarized, errs = false, false, {}
			local ok, perr = pcall(function()
				for _, name in ipairs(cfg.stages) do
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
						if st.stop then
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
			-- Esc / Ctrl+C (SPEC §6.8.1 row 9): the session stays as it was and nothing is reported
			-- as an error
			local cancelled = token:is_cancelled()
			token = nil
			if not ok then
				errs[#errs + 1] = tostring(perr)
			end
			local after = measure()
			local success
			if reason == "auto" then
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
				cancelled = cancelled or nil,
			})
			ctx:emit("compact/after", {
				reason = reason,
				ok = success,
				error = err,
				cancelled = cancelled or nil,
				tokens_before = before,
				tokens_after = after,
			})
			if success then
				warned_near = false
			end
			if not success then
				return nil, err, cancelled and "cancelled" or nil
			end
			return true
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
				if limit and used > limit and mare.task.clock() >= retry_at then
					local ok = compact.run(compact, ctx, nil, { reason = "auto" })
					if ok then
						fail_backoff, retry_at = nil, 0
						msgs = table.copy(ctx.agent:messages())
					else
						fail_backoff =
							math.min((fail_backoff or cfg.failure_backoff_ms / 2) * 2, cfg.failure_backoff_max_ms)
						retry_at = mare.task.clock() + fail_backoff
					end
				elseif limit and used > limit * 0.9 and not warned_near then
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
			warned_near = false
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
			if ev.cancelled then
				-- the user's own cancel: a quiet line, never an error popup (SPEC §6.8.1 row 9)
				ui.notify("Compaction cancelled", "info")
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

		-- Esc / Ctrl+C stop a running compaction (SPEC §6.8.1 row 9; Kimi cancelCompaction). The
		-- press is taken (`handled`): it doesn't also interrupt the agent or count toward the
		-- double-Esc /undo picker. Before the ui plugin's handler (priority -100).
		ctx:on("key/interrupt", function(ev)
			if token and not token:is_cancelled() then
				compact.abort(compact, ctx)
				if type(ev) == "table" then
					ev.handled = true
				end
			end
		end, { priority = 10 })

		if ctx.commands then
			-- /context (SPEC §5.2): where the context's tokens go, by source (local estimates)
			ctx.commands:register("context", {
				description = "Show what the context is made of (tokens by source)",
				run = function()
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
				end,
			})
			ctx.commands:register("compact", {
				description = "Compact the conversation (/compact [focus])",
				run = function(args)
					if ctx.agent:busy() then
						ui.notify("Wait for the current run to finish", "warning")
						return
					end
					ctx:spawn(function()
						local ok, err, kind = compact.run(compact, ctx, args)
						if not ok and kind ~= "cancelled" then
							ui.notify("Compaction skipped: " .. tostring(err), "warning")
						end
						mare.ui.working(nil)
					end)
				end,
			})
		end
		-- the configured model at startup: a budget that doesn't work is reported right away
		ctx:spawn(function()
			local okm, m = pcall(ctx.llm.current, ctx.llm)
			if okm and m then
				check_model(m)
			end
		end)
	end,
}
