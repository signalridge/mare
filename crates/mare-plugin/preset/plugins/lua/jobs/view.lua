-- jobs.view: the running-jobs widget and the /jobs output view; part of the `jobs` plugin (plugins/jobs.lua), loaded at the start of its apply.
local T = mare.i18n.bind("jobs")
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local status_text, elapsed = D.format.status_text, D.format.elapsed
	local service = D.registry.service

	local function display_status(job)
		local s = job.status
		local word = s
		if s == "running" then
			word = T("running")
		elseif s == "completed" then
			word = T("completed")
		elseif s == "failed" then
			word = T("failed")
		elseif s == "cancelled" then
			word = T("cancelled")
		elseif s == "stopped" then
			word = T("stopped")
		end
		if job.stop_unconfirmed then
			return T("{status}, stop_unconfirmed", { status = word })
		end
		if job.exit_code ~= nil and s ~= "running" then
			return T("{status} (exit {code})", { status = word, code = job.exit_code })
		elseif job.exit_signal and s ~= "running" then
			return T("{status} (signal {signal})", { status = word, signal = job.exit_signal })
		end
		return word
	end

	-- ---- UI ------------------------------------------------------------------------------

	local function running_jobs()
		local out = {}
		for _, j in ipairs(D.registry.raw_list()) do
			if j.status == "running" and j.background then
				out[#out + 1] = j
			end
		end
		return out
	end

	local view_job -- (job) live output view (/jobs)
	-- the widget lives while the ui service is up (a child fiber on the cordis tree)
	if cfg.widget then
		ctx:inject({ "ui" }, function(c)
			local ui_svc = c.ui
			ui_svc:widget("jobs", {
				slot = "above-editor",
				order = -20,
				render = function(width)
					local list = running_jobs()
					if #list == 0 then
						return nil
					end
					local names = {}
					for _, j in ipairs(list) do
						names[#names + 1] = ("%s (%s)"):format(j.description or j.job_id, elapsed(j))
					end
					local prefix = #list == 1 and T("  ⏵ {count} background job: ", { count = #list })
						or T("  ⏵ {count} background jobs: ", { count = #list })
					local reserve = (mare.i18n.locale() == "en") and 30 or math.max(30, mare.text.width(prefix) + 7)
					return ui.Line({
						ui.Span(prefix):hl("MareAccent"),
						ui.Span(mare.text.trunc_width(table.concat(names, " · "), math.max(10, width - reserve)))
							:hl("MareMuted"),
						ui.Span("  /jobs"):hl("MareDim"),
					})
				end,
			})
			local ticking = false
			local function refresh()
				ui_svc:invalidate("jobs")
				-- elapsed times tick only while something runs in the background
				if not ticking and #running_jobs() > 0 then
					ticking = true
					ctx:spawn(function()
						while #running_jobs() > 0 do
							mare.task.sleep(1000)
							ui_svc:invalidate("jobs")
						end
						ticking = false
					end)
				end
			end
			c:on("jobs/changed", refresh)
			c:on("locale/changed", function()
				ui_svc:invalidate("jobs")
			end)
		end)
	end

	--- live view of one job's output (non-consuming tail): the transcript view refreshes in
	local VIEW_TAIL_BYTES = 64 * 1024
	local VIEW_REFRESH_MS = 500

	--- place while it stays open, with the status, elapsed time and kill reason on top
	function view_job(j)
		local title = T("Job {id}", { id = j.job_id })
		local function node()
			local head = ("%s — %s · %s"):format(j.description or j.kind, display_status(j), elapsed(j))
			---@type mare.Node[]
			local lines = { ui.Line({ ui.Span(head):hl("MareAccent") }) }
			if j.kill_reason then
				lines[#lines + 1] = ui.Line({
					ui.Span(T("stopped: {reason}", { reason = j.kill_reason })):hl("MareWarning"),
				})
			end
			local out = mare.text.sanitize(j.handle:tail(VIEW_TAIL_BYTES) or "")
			lines[#lines + 1] =
				ui.Paragraph(ui.Line({ ui.Span(out ~= "" and out or T("(no output)")):hl("MareMuted") }))
			return ui.Lines(lines)
		end
		ui.transcript(title, node())
		ctx:spawn(function()
			local last
			while true do
				mare.task.sleep(VIEW_REFRESH_MS)
				if not (ui.transcript_title and ui.transcript_title() == title) then
					return
				end
				-- redraw only on change: new output, a status change, or the elapsed time
				local key = table.concat({ status_text(j), elapsed(j), tostring(j.handle:status().bytes or 0) }, "|")
				if key ~= last then
					last = key
					ui.transcript(title, node())
				end
			end
		end)
	end

	-- registered while the optional `commands` service is up (a child fiber on the cordis tree)
	ctx:inject({ "commands" }, function(ctx)
		ctx.commands:register("jobs", {
			acp_args = false,
			description = "Background jobs: view output or stop one",
			run = function()
				local list = D.registry.raw_list()
				if #list == 0 then
					ui.notify(T("No background jobs"))
					return
				end
				---@type mare.SelectItem[]
				local items = {}
				for i, j in ipairs(list) do
					items[i] = {
						label = ("%s  %s"):format(j.description or j.kind, display_status(j)),
						detail = ("%s · %s%s"):format(
							j.job_id,
							elapsed(j),
							j.kill_reason and (" · " .. T("stopped: {reason}", { reason = j.kill_reason })) or ""
						),
					}
				end
				local i = ui.select({ title = T("Background jobs"), items = items })
				if not i then
					return
				end
				local j = list[i]
				---@type mare.SelectItem[]
				local actions = { T("View output") }
				if j.status == "running" then
					actions[#actions + 1] = T("Stop")
				end
				local a = ui.select({ title = j.job_id, items = actions })
				if a == 1 then
					view_job(j)
				elseif a == 2 then
					-- stopped by the user: the model hears about it ([stopped: ...] / notification)
					service.cancel(service, ctx, j.job_id, "stopped by the user", { silent = false })
				end
			end,
		})
	end)
end
