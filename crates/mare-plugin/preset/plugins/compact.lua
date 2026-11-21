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
-- The prepared budget includes the request and its one parameter mapping. A later
-- provider/request listener can still change the wire cap, outside that budget.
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
--
-- Reject non-converging summaries before persistence and stop after three failed candidates.
--
-- Two layers (SPEC §3.2.1): this file registers the service, hooks, commands and config and
-- keeps the cheap per-request measuring; the stages, summary requests and the run loop
-- (lua/compact/stages.lua, with prune / offload and their persistence in
-- lua/compact/projection.lua) and the per-source breakdown (lua/compact/context.lua) load on
-- first use.

return {
	name = "compact",
	inject = { "agent", "llm", "bus", "task" },
	provide = { "compact" },
	config_schema = {
		auto = { type = "boolean", default = true, desc = "Compact automatically when the threshold is reached." },
		-- trigger (dsh compaction-basic): min(threshold_ratio × window, window − output reserve −
		-- headroom_tokens); or an explicit percent / token count, also per model:
		-- model_thresholds = { ["openai/gpt-6.1-terra"] = { percent = 80, headroom_tokens = 32768 } }
		threshold_ratio = {
			type = "number",
			default = 0.8,
			desc = "Share of the context window that triggers compaction.",
		},
		headroom_tokens = {
			type = "integer",
			default = 32768,
			desc = "Tokens kept free of the window besides the output reserve.",
		},
		threshold_percent = { type = "number", desc = "Explicit trigger as a percent of the window." },
		threshold_tokens = { type = "number", desc = "Explicit trigger as a token count." },
		model_thresholds = { type = "map", default = {}, desc = "Per-model trigger overrides by model ref." },
		keep_recent_tokens = {
			type = "integer",
			default = 20000,
			desc = "Recent context kept verbatim after a summary (dsh retain).",
		},
		recent_user_tokens = {
			type = "integer",
			default = 20000,
			desc = "Older user messages kept verbatim (Codex / Kimi).",
		},
		stages = {
			type = "list",
			items = { type = "string" },
			default = { "prune", "offload", "remote", "local" },
			desc = "Compaction stages, in order.",
		},
		-- prune: protect the most recent tokens; only worth it when it saves at least this much
		prune_protect_tokens = {
			type = "integer",
			default = 40000,
			desc = "Prune stage: most recent tokens left untouched.",
		},
		prune_min_saving_tokens = {
			type = "integer",
			default = 20000,
			desc = "Prune stage: least saving that makes it worth running.",
		},
		-- dsh compaction-tool-result-pruner defaults (code points): outputs over 8192 keep the
		-- first 4096 and the last 1024
		prune_tool_result_chars = {
			type = "integer",
			default = 8192,
			desc = "Tool results longer than this are pruned.",
		},
		prune_head_chars = {
			type = "integer",
			default = 4096,
			desc = "Characters kept from the head of a pruned result.",
		},
		prune_tail_chars = {
			type = "integer",
			default = 1024,
			desc = "Characters kept from the tail of a pruned result.",
		},
		offload_keep_images = { type = "integer", default = 2, desc = "The most recent images stay inline." },
		remote = {
			type = "boolean",
			default = true,
			desc = "Run the provider-side compaction stage (can also be removed from `stages`).",
		},
		summary_model = { type = "string", desc = "Model ref for local summaries, e.g. a cheaper one." },
		summary_max_tokens = { type = "number", desc = "Output cap of a summary request; default headroom (dsh)." },
		failure_backoff_ms = { type = "integer", default = 30000, desc = "Initial backoff after a failed compaction." },
		failure_backoff_max_ms = {
			type = "integer",
			default = 600000,
			desc = "Largest backoff after repeated failures.",
		},
		-- dsh scales the retained tail with the model's message budget
		retain_ratio = {
			type = "number",
			default = 0.16,
			desc = "Share of the message budget retained after a summary.",
		},
	},
	apply = function(ctx, cfg)
		-- mutable state shared with the implementation modules (lua/compact/*)
		local S = {
			busy = false,
			---@type mare.Token|nil
			token = nil, -- cancellation for the running stage (Esc / abort)
			version = 0, -- context version: bumped whenever compaction changes the context
			usage_version = -1, -- the version the provider-reported usage belongs to
			warned_near = false,
			last_compacted = nil, -- suppress another auto run until the context grows
			stalled = false, -- circuit open until the context has room or is reset
		}
		-- the optional services, read on each call (ck2-interface §14.4): S.svc.<name> is the
		-- service while it is up, nil otherwise (each held by a follower fiber)
		S.svc = require("mare_lib").followers(ctx, { "session", "usage", "context", "tools", "todo" })
		-- Every path that clears `busy` calls this: work deferred while compacting (the agent's
		-- woken notifications) waits on `compact/idle`, not on a result event some paths skip.
		-- Spawned: callers include `<close>` handlers, which must not yield.
		function S.released()
			ctx:spawn(function()
				if not S.busy then
					ctx.bus:emit("compact/idle", {})
				end
			end)
		end
		local metrics = require("compact.measure").create(ctx, cfg, S)
		local valid, config_error = metrics.validate_config()
		if not valid then
			error(config_error, 0)
		end

		ctx:on("turn/started", function(ev)
			S.active_turn_id = type(ev) == "table" and ev.turn_id or nil
		end)
		ctx:on("turn/completed", function()
			S.active_turn_id = nil
		end)
		ctx:on("item/completed", function(ev)
			local m = ev and ev.item and ev.item.message
			if m and m.role == "assistant" and m.usage then
				S.usage_version = S.version
				S.usage_model = type(m.provider) == "string"
						and type(m.model) == "string"
						and (m.provider .. "/" .. m.model)
					or nil
			end
		end)
		ctx:on("session/loaded", function(ev)
			-- A CLI override or a compaction/projection in the session log after the last
			-- assistant usage invalidates old provider usage so it must not become current again
			-- when session restoration completes.
			S.usage_model = nil
			if require("mare_lib").session_usage_stale(S.svc.session, ev) then
				S.usage_version = -1
				if S.svc.usage then
					local ag = ctx.agent --[[@as mare.AgentSpi]]
					local msgs = (ev and ev.messages) or ag:messages()
					local ok, oh = pcall(metrics.overhead)
					S.svc.usage:set_context(metrics.estimate(msgs) + (ok and oh or 0))
				end
			else
				S.usage_version = S.version
				local msgs = (ev and ev.messages) or (ctx.agent --[[@as mare.AgentSpi]]):messages()
				for i = #msgs, 1, -1 do
					local m = msgs[i] --[[@as table<string, any>]]
					if m.role == "assistant" and m.usage then
						if type(m.provider) == "string" and type(m.model) == "string" then
							S.usage_model = m.provider .. "/" .. m.model
						end
						break
					end
				end
			end
		end)
		ctx:on("llm/model-changed", function(ev)
			if not (ev and ev.params_only) then
				metrics.check_model(ev and ev.model)
			end
		end)

		local compact, run_compact = require("compact.service").create(ctx, cfg, S, metrics)
		require("compact.hooks").setup(ctx, cfg, S, metrics, compact, run_compact)
		require("mare_lib").service(ctx, "compact", compact)
	end,
}
