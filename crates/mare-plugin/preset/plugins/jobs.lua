-- jobs: background tasks (SPEC §5.7, after dsh jobs/jobs + jobs/tool-jobs).
-- Processes and their output buffers live in Rust (mare.proc.start: bounded ring, absolute
-- offsets); this plugin owns ids, ownership, the job_* tools, completion notifications,
-- session records and the UI. Anything with the handle interface below can be tracked, so
-- sub-agents or terminals can register as jobs too:
--   handle:status() -> {state="running"|"exited", code, signal, elapsed_ms, unread}
--   handle:read{max_bytes} -> {text, dropped, done}     (consuming cursor)
--   handle:tail(n) -> string                            (non-consuming, live view)
--   handle:wait{timeout_ms, cancel} -> status           handle:kill(signal)
--
-- Events (emit): jobs/changed {job}

return {
	name = "jobs",
	inject = { "tools" },
	optional = { "agent", "session", "commands" },
	provide = { "jobs" },
	config = {
		buffer_bytes = 1024 * 1024, -- ring buffer per job
		max_running = 8, -- concurrent jobs per agent
		max_jobs = 64, -- jobs kept in total; finished ones beyond this are pruned, least recently used first (Codex)
		wait_timeout_ms = 30000, -- job_output wait default
		max_wait_ms = 600000, -- job_output wait cap
		read_max_bytes = 50 * 1024, -- job_output returns at most this much per call
		notify_inline_bytes = 2048, -- completion notices include output up to this size
		max_wakeups = nil, -- consecutive wake-ups of an idle agent without user input (nil = no limit)
		batch_ms = 50, -- jobs finishing within this window share one notification
		kill_grace_ms = 3000, -- SIGTERM, then SIGKILL after this long (dsh stopGraceMs; SPEC §3.6 part five)
		widget = true, -- running-jobs line above the input box
	},
	apply = function(ctx, cfg)
		local jobs = {} -- id -> job
		local order = {} -- ids in start order
		local pending = {} -- notification texts not yet delivered
		local flushing = false
		local wakeups = 0

		local function now()
			return mare.task.now()
		end

		local function owner_of(tctx)
			return (tctx and tctx.agent_id) or mare.agent_id or "main"
		end

		-- exiting with jobs running asks first (SPEC §8.1, Kimi 23921e9f2): the frontend sends a
		-- user's exit through `app/exit_requested` while the guard is on
		local guarded = false
		local function sync_exit_guard()
			local any = false
			for _, j in pairs(jobs) do
				if j.status == "running" then
					any = true
					break
				end
			end
			if any ~= guarded and ui.exit_guard then
				guarded = any
				pcall(ui.exit_guard, any)
			end
		end

		local function changed(job)
			sync_exit_guard()
			ctx:emit("jobs/changed", { job = job })
		end

		local function record(data)
			if ctx.session and ctx.session.record then
				pcall(ctx.session.record, ctx.session, "job", data)
			end
		end

		local function running_count(owner)
			local n = 0
			for _, j in pairs(jobs) do
				if j.status == "running" and j.owner == owner then
					n = n + 1
				end
			end
			return n
		end

		local function status_text(job)
			local s = job.status
			if job.stop_unconfirmed then
				-- couldn't confirm the process tree ended (SPEC §3.6 part five): say so
				return s .. ", stop_unconfirmed"
			end
			if job.code ~= nil and s ~= "running" then
				s = s .. (" (exit %d)"):format(job.code)
			elseif job.signal and s ~= "running" then
				s = s .. (" (signal %d)"):format(job.signal)
			end
			return s
		end

		local function elapsed(job)
			local ms = (job.ended or now()) - job.started
			if ms < 60000 then
				return ("%ds"):format(ms // 1000)
			end
			return ("%dm%02ds"):format(ms // 60000, (ms // 1000) % 60)
		end

		-- ---- notifications -------------------------------------------------------------------

		local function flush()
			flushing = false
			if #pending == 0 or not ctx.agent then
				return
			end
			local text = table.concat(pending, "\n\n")
			pending = {}
			local idle = not ctx.agent:busy()
			local wake = idle and (cfg.max_wakeups == nil or wakeups < cfg.max_wakeups)
			if wake then
				wakeups = wakeups + 1
			end
			ctx.agent:notify(text, { wake = wake })
		end

		local function notify(job)
			if job.notified or job.suppress or not job.background then
				return
			end
			job.notified = true
			local lines = {
				("[background job %s finished: %s — %s]"):format(
					job.id,
					status_text(job),
					job.description or job.kind
				),
			}
			local st = job.handle:status()
			local unread = st.unread or 0
			if unread > 0 and unread <= cfg.notify_inline_bytes then
				local r = job.handle:read({ max_bytes = cfg.notify_inline_bytes })
				lines[#lines + 1] = mare.text.sanitize(r.text or "")
			elseif unread > 0 then
				lines[#lines + 1] = ("%d bytes of unread output — read it with job_output(%q)."):format(
					unread,
					job.id
				)
			end
			pending[#pending + 1] = table.concat(lines, "\n")
			if not flushing then
				flushing = true
				ctx:spawn(function()
					mare.task.sleep(cfg.batch_ms)
					flush()
				end)
			end
		end

		-- a user prompt resets the wake-up counter
		ctx:on("agent/start", function(ev)
			if ev and ev.text then
				wakeups = 0
			end
		end)

		-- ---- lifecycle -----------------------------------------------------------------------

		local function finish(job, st)
			if job.status ~= "running" then
				return
			end
			job.ended = now()
			job.code = st.code
			job.signal = st.signal
			if job.kill_requested then
				job.status = "killed"
			elseif st.code == 0 then
				job.status = "completed"
			else
				job.status = "failed"
			end
			record({ event = "end", id = job.id, status = job.status, code = job.code })
			changed(job)
			notify(job)
		end

		-- keep at most cfg.max_jobs: drop finished jobs, least recently used first (running jobs are
		-- bounded by max_running and never pruned) — Codex unified_exec prune_processes_if_needed
		local function prune()
			local excess = #order - cfg.max_jobs
			if excess <= 0 then
				return
			end
			local finished = {}
			for _, id in ipairs(order) do
				local j = jobs[id]
				-- a stop that couldn't be confirmed stays listed (not reused, still visible)
				if j and j.status ~= "running" and not j.stop_unconfirmed then
					finished[#finished + 1] = j
				end
			end
			table.sort(finished, function(a, b)
				return (a.used or a.ended or a.started) < (b.used or b.ended or b.started)
			end)
			local drop = {}
			for i = 1, math.min(excess, #finished) do
				drop[finished[i].id] = true
				jobs[finished[i].id] = nil
			end
			local kept = {}
			for _, id in ipairs(order) do
				if not drop[id] then
					kept[#kept + 1] = id
				end
			end
			order = kept
		end

		local service = {}

		--- track(spec) -> job: register anything with the handle interface as a job.
		--- spec = {kind, description, handle, owner?, background?}
		function service.track(_, _, spec)
			local kind = spec.kind or "job"
			local job = {
				id = kind .. "-" .. mare.crypto.random_hex(8),
				kind = kind,
				description = spec.description,
				-- short human label for UIs and status reports (jobs/changed {job})
				label = spec.label or spec.description or kind,
				owner = spec.owner or owner_of(nil),
				handle = spec.handle,
				started = now(),
				status = "running",
				background = spec.background == true,
			}
			jobs[job.id] = job
			order[#order + 1] = job.id
			prune()
			record({ event = "start", id = job.id, kind = kind, description = job.description })
			changed(job)
			ctx:spawn(function()
				local ok, st = pcall(job.handle.wait, job.handle, {})
				finish(job, ok and st or { code = nil })
			end)
			return job
		end

		--- start(spec) -> job | nil, err: run a process as a job.
		--- spec = {kind="bash", description, cmd, args, input, cwd, env, spill, owner, background}
		function service.start(self, caller, spec)
			local owner = spec.owner or owner_of(nil)
			if running_count(owner) >= cfg.max_running then
				return nil,
					("too many background jobs running (%d); stop one with job_kill first"):format(cfg.max_running)
			end
			local ok, handle = pcall(mare.proc.start, {
				cmd = spec.cmd,
				args = spec.args,
				input = spec.input,
				cwd = spec.cwd,
				env = spec.env,
				env_include = spec.env_include,
				env_exclude = spec.env_exclude,
				sandbox = spec.sandbox,
				spill = spec.spill,
				buffer_bytes = cfg.buffer_bytes,
			})
			if not ok then
				return nil, tostring(handle)
			end
			return service.track(self, caller, {
				kind = spec.kind or "bash",
				description = spec.description,
				handle = handle,
				owner = owner,
				background = spec.background,
			})
		end

		--- get(id, owner?) -> job | nil (jobs of other agents are invisible)
		function service.get(_, _, id, owner)
			local j = jobs[id]
			if j and (owner == nil or j.owner == owner) then
				j.used = now() -- recency for pruning
				return j
			end
			return nil
		end

		--- list(owner?) -> jobs in start order
		function service.list(_, _, owner)
			local out = {}
			for _, id in ipairs(order) do
				local j = jobs[id]
				if j and (owner == nil or j.owner == owner) then
					out[#out + 1] = j
				end
			end
			return out
		end

		--- background(id): from now on, finishing sends a notification
		function service.background(_, _, id)
			local j = jobs[id]
			if j then
				j.background = true
				changed(j)
				if j.status ~= "running" then
					notify(j)
				end
			end
		end

		--- kill(id, reason?, opts?) — SIGTERM the process group, SIGKILL after kill_grace_ms.
		--- opts.silent: no completion notification (the model asked for it, or it is foreground).
		function service.kill(_, _, id, reason, opts)
			local j = jobs[id]
			if not j or j.status ~= "running" then
				return false
			end
			j.kill_requested = true
			j.kill_reason = reason
			if opts == nil or opts.silent ~= false then
				j.suppress = true
			end
			-- hard stop: TERM → grace → KILL → bounded reap; a tree that can't be confirmed gone is
			-- reported as stop_unconfirmed (SPEC §3.6 part five), never "cleaned up"
			ctx:spawn(function()
				local ok, r = pcall(j.handle.stop, j.handle, { grace_ms = cfg.kill_grace_ms })
				if ok and r and r.stop_unconfirmed then
					j.stop_unconfirmed = true
					changed(j)
				end
			end)
			changed(j)
			return true
		end

		--- read(id) -> text with [status: ...] footer: new output since the last read (consumed)
		function service.read(_, _, id)
			local j = jobs[id]
			if not j then
				return nil
			end
			local r = j.handle:read({ max_bytes = cfg.read_max_bytes })
			local parts = {}
			if (r.dropped or 0) > 0 then
				parts[#parts + 1] = ("[%d bytes of earlier output were dropped from the buffer]"):format(r.dropped)
			end
			local text = mare.text.sanitize(r.text or "")
			if text ~= "" then
				parts[#parts + 1] = (string.gsub(text, "\n$", ""))
			end
			if not r.done and j.status ~= "running" then
				parts[#parts + 1] = "[more output: call job_output again]"
			elseif j.status == "running" and (j.handle:status().unread or 0) > 0 then
				parts[#parts + 1] = "[more output: call job_output again]"
			end
			if r.done then
				-- the model saw the final state: no completion notice needed
				j.notified = true
			end
			parts[#parts + 1] = ("[status: %s]"):format(status_text(j))
			return table.concat(parts, "\n"), r
		end

		ctx:provide("jobs", service)

		-- the process group goes with the plugin (/reload, exit)
		ctx:on_dispose(function()
			if guarded then
				pcall(ui.exit_guard, false)
			end
			for _, j in pairs(jobs) do
				if j.status == "running" then
					pcall(j.handle.kill, j.handle, "KILL")
				end
			end
		end)

		-- a user's exit while jobs run: list them, leave only once confirmed. The jobs end with the
		-- process group at exit and stay open in the session, so a resume reports them (below).
		local asking = false
		ctx:on("app/exit_requested", function()
			if asking then
				return
			end
			local running = {}
			for _, id in ipairs(order) do
				local j = jobs[id]
				if j and j.status == "running" then
					running[#running + 1] = j
				end
			end
			if #running == 0 then
				ui.exit({ force = true })
				return
			end
			asking = true
			local lines = {}
			for i, j in ipairs(running) do
				if i > 8 then
					lines[#lines + 1] = ("  … and %d more"):format(#running - 8)
					break
				end
				lines[#lines + 1] = ("  %s  %s (%s)"):format(j.id, j.description or j.kind, elapsed(j))
			end
			local ok, yes = pcall(
				ui.confirm,
				("%d background job%s still running — exit and stop %s?\n%s"):format(
					#running,
					#running == 1 and " is" or "s are",
					#running == 1 and "it" or "them",
					table.concat(lines, "\n")
				),
				false
			)
			asking = false
			-- a confirmation that can't be shown must never trap the user
			if yes or not ok then
				ui.exit({ force = true })
			end
		end)

		-- resumed sessions: jobs that were running when the previous process ended are gone
		ctx:on("session/loaded", function()
			if not (ctx.session and ctx.session.records) then
				return
			end
			local open = {}
			for _, r in ipairs(ctx.session:records("job")) do
				if r.event == "start" then
					open[r.id] = r
				elseif r.event == "end" then
					open[r.id] = nil
				end
			end
			local lost = {}
			for id, r in pairs(open) do
				if not jobs[id] then
					lost[#lost + 1] = ("- %s: %s"):format(id, r.description or r.kind or "job")
					record({ event = "end", id = id, status = "interrupted" })
					jobs[id] = {
						id = id,
						kind = r.kind or "job",
						description = r.description,
						owner = owner_of(nil),
						status = "interrupted",
						started = now(),
						ended = now(),
						notified = true,
						handle = {
							status = function()
								return { state = "exited", unread = 0 }
							end,
							read = function()
								return { text = "", dropped = 0, done = true }
							end,
							tail = function()
								return ""
							end,
							kill = function() end,
						},
					}
					order[#order + 1] = id
				end
			end
			-- tell the model with its next request, so it doesn't wait on or read them (SPEC §8.1:
			-- "续接时告诉模型上次退出时这些任务被结束了")
			if #lost > 0 and ctx.agent then
				table.sort(lost)
				ctx.agent:notify(
					("[background jobs from the previous run were stopped when mare exited; their processes and any output not yet read are gone — start them again if still needed:\n%s]"):format(
						table.concat(lost, "\n")
					),
					{ wake = false }
				)
			end
		end)

		-- ---- tools ---------------------------------------------------------------------------

		local function lookup(id, tctx)
			local j = service.get(service, ctx, id, owner_of(tctx))
			if not j then
				return nil,
					{ content = ("No such job: %s (job_list shows your jobs)"):format(tostring(id)), is_error = true }
			end
			return j
		end

		ctx.tools:register("job_output", {
			snippet = "Read new output of a background job",
			description = "Return the output a background job produced since the last call, ending with a "
				.. "[status: ...] line. Non-blocking by default; wait = true blocks until the job ends, "
				.. ("timeout_ms passes (default %d, max %d) or the user sends a message — the job keeps running."):format(
					cfg.wait_timeout_ms,
					cfg.max_wait_ms
				),
			parameters = {
				type = "object",
				properties = {
					job_id = { type = "string", description = "Job id, e.g. bash-3f9c0a1b2c3d4e5f" },
					wait = { type = "boolean", description = "Block until the job finishes (default false)" },
					timeout_ms = { type = "integer", description = "Longest wait in milliseconds" },
				},
				required = { "job_id" },
			},
			readonly = true,
			timeout_ms = cfg.max_wait_ms + 60000,
			summary = function(a)
				return ("JobOutput(%s%s)"):format(a.job_id or "?", a.wait and ", wait" or "")
			end,
			execute = function(a, t)
				local j, err = lookup(a.job_id, t)
				if not j then
					return err
				end
				if a.wait and j.status == "running" then
					local ms = math.max(0, math.min(a.timeout_ms or cfg.wait_timeout_ms, cfg.max_wait_ms))
					-- the user interjecting ends the wait early (the job keeps running)
					local tok = t.cancel and t.cancel:child() or mare.task.token()
					local off = ctx:on("agent/steer", function()
						tok:cancel()
					end)
					pcall(j.handle.wait, j.handle, { timeout_ms = ms, cancel = tok })
					off()
				end
				local text = service.read(service, ctx, j.id)
				return { content = text }
			end,
		})

		ctx.tools:register("job_list", {
			snippet = "List background jobs",
			description = "List your background jobs, one per line: <id> [<kind>] <status> — <description>.",
			parameters = { type = "object", properties = {} },
			readonly = true,
			summary = function()
				return "JobList"
			end,
			execute = function(_, t)
				local lines = {}
				for _, j in ipairs(service.list(service, ctx, owner_of(t))) do
					lines[#lines + 1] = ("%s [%s] %s — %s"):format(j.id, j.kind, status_text(j), j.description or "")
				end
				return { content = #lines > 0 and table.concat(lines, "\n") or "No background jobs." }
			end,
		})

		ctx.tools:register("job_kill", {
			side_effect = "external",
			idempotent = true,
			snippet = "Stop a background job",
			description = "Request a background job to stop (its process group gets SIGTERM, then SIGKILL). "
				.. "The status becomes killed once the process has really stopped.",
			parameters = {
				type = "object",
				properties = {
					job_id = { type = "string", description = "Job id" },
					reason = { type = "string", description = "Why it is being stopped" },
				},
				required = { "job_id" },
			},
			summary = function(a)
				return ("JobKill(%s)"):format(a.job_id or "?")
			end,
			execute = function(a, t)
				local j, err = lookup(a.job_id, t)
				if not j then
					return err
				end
				if j.status ~= "running" then
					return { content = ("Job %s is not running [status: %s]"):format(j.id, status_text(j)) }
				end
				service.kill(service, ctx, j.id, a.reason or "requested by the model")
				return { content = ("Stop requested for %s."):format(j.id) }
			end,
		})

		-- ---- UI ------------------------------------------------------------------------------

		local function running_jobs()
			local out = {}
			for _, j in ipairs(service.list(service, ctx)) do
				if j.status == "running" and j.background then
					out[#out + 1] = j
				end
			end
			return out
		end

		local ui_svc = cfg.widget and ctx:service("ui")
		if ui_svc then
			ui_svc.widget(ui_svc, ctx, "jobs", {
				slot = "above-editor",
				order = -20,
				render = function(width)
					local list = running_jobs()
					if #list == 0 then
						return nil
					end
					local names = {}
					for _, j in ipairs(list) do
						names[#names + 1] = ("%s (%s)"):format(j.description or j.id, elapsed(j))
					end
					return ui.Line({
						ui.Span(("  ⏵ %d background job%s: "):format(#list, #list == 1 and "" or "s"))
							:hl("MareAccent"),
						ui.Span(mare.text.trunc_width(table.concat(names, " · "), math.max(10, width - 30)))
							:hl("MareMuted"),
						ui.Span("  /jobs"):hl("MareDim"),
					})
				end,
			})
			local ticking = false
			local function refresh()
				ui_svc.invalidate(ui_svc, ctx, "jobs")
				-- elapsed times tick only while something runs in the background
				if not ticking and #running_jobs() > 0 then
					ticking = true
					ctx:spawn(function()
						while #running_jobs() > 0 do
							mare.task.sleep(1000)
							ui_svc.invalidate(ui_svc, ctx, "jobs")
						end
						ticking = false
					end)
				end
			end
			ctx:on("jobs/changed", refresh)
		end

		if ctx.commands then
			ctx.commands:register("jobs", {
				description = "Background jobs: view output or stop one",
				run = function()
					local list = service.list(service, ctx)
					if #list == 0 then
						ui.notify("No background jobs")
						return
					end
					local items = {}
					for i, j in ipairs(list) do
						items[i] = {
							label = ("%s  %s"):format(j.description or j.kind, status_text(j)),
							detail = ("%s · %s"):format(j.id, elapsed(j)),
						}
					end
					local i = ui.select({ title = "Background jobs", items = items })
					if not i then
						return
					end
					local j = list[i]
					local actions = { "View output" }
					if j.status == "running" then
						actions[#actions + 1] = "Stop"
					end
					local a = ui.select({ title = j.id, items = actions })
					if a == 1 then
						local out = mare.text.sanitize(j.handle:tail(16 * 1024))
						ui.overlay(
							("%s — %s"):format(j.description or j.id, status_text(j)),
							ui.Paragraph(ui.Line({ ui.Span(out ~= "" and out or "(no output)"):hl("MareMuted") }))
						)
					elseif a == 2 then
						-- stopped by the user: the model hears about it ([stopped: ...] / notification)
						service.kill(service, ctx, j.id, "stopped by the user", { silent = false })
					end
				end,
			})
		end
	end,
}
