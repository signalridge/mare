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
	inject = { "agent", "llm" },
	optional = { "session", "usage", "commands", "context", "tools", "todo" },
	provide = { "compact" },
	config_types = {
		threshold_percent = "number",
		threshold_tokens = "number",
		summary_model = "string",
		summary_max_tokens = "number",
	},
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
		-- dsh scales the retained tail with the model's message budget
		retain_ratio = 0.16,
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
		-- Every path that clears `busy` calls this: work deferred while compacting (the agent's
		-- woken notifications) waits on `compact/idle`, not on a result event some paths skip.
		-- Spawned: callers include `<close>` handlers, which must not yield.
		function S.released()
			ctx:spawn(function()
				if not S.busy then
					ctx:emit_local("compact/idle", {})
				end
			end)
		end
		local metrics = require("compact.measure").create(ctx, cfg, S)

		ctx:on("agent/message", function(ev)
			if ev.message and ev.message.role == "assistant" and ev.message.usage then
				S.usage_version = S.version
			end
		end)
		ctx:on("session/loaded", function(ev)
			-- A CLI override may already have compacted the loaded history. Its old provider
			-- usage must not become current again when session restoration completes.
			S.usage_version = ev and ev.compacted and -1 or S.version
		end)
		ctx:on_local("llm/model-changed", function(ev)
			if not (ev and ev.params_only) then
				metrics.check_model(ev and ev.model)
			end
		end)

		local compact = require("compact.service").create(ctx, cfg, S, metrics)
		require("compact.hooks").setup(ctx, cfg, S, metrics, compact)
	end,
}
