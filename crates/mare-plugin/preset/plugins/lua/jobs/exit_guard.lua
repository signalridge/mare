-- jobs.exit_guard: a user's exit while background work runs asks first. The guard
-- (`ui.exit_guard`) is on while a job of this session runs or the optional `tasks` service has
-- a running top-level task (a background subagent or workflow run); the frontend then sends the
-- user's exit through `app/exit-requested`. Part of the `jobs` plugin (plugins/jobs.lua).
---@param running_jobs fun(): table[] the running jobs, in start order
return function(D, running_jobs)
	local ctx = D.ctx
	local elapsed = D.format.elapsed
	local tasks_svc = nil
	local guarded = false

	local function is_terminal(st)
		return st == "completed" or st == "failed" or st == "cancelled" or st == "interrupted"
	end

	-- the tasks store holds only the current session's tasks; child tasks belong to a top-level one
	local function running_tasks()
		if not tasks_svc then
			return {}
		end
		local ok, res = pcall(tasks_svc.list, tasks_svc, { include_finished = false })
		local list = ok and type(res) == "table" and (type(res.data) == "table" and res.data or res) or {}
		local out = {}
		for _, t in ipairs(list) do
			if type(t) == "table" and t.parent_id == nil and not is_terminal(t.status) then
				out[#out + 1] = t
			end
		end
		return out
	end

	local function sync()
		local any = #running_tasks() > 0
		if not any then
			for _, j in ipairs(running_jobs()) do
				if D.belongs_to_current(j) then
					any = true
					break
				end
			end
		end
		if any ~= guarded and ui.exit_guard then
			guarded = any
			pcall(ui.exit_guard, any)
		end
	end

	ctx:inject({ "tasks" }, function(c)
		tasks_svc = c.tasks
		sync()
		c:on("tasks/changed", sync)
		return function()
			tasks_svc = nil
			sync()
		end
	end)
	ctx:effect(function()
		return function()
			if guarded then
				pcall(ui.exit_guard, false)
			end
		end
	end, "exit guard")

	local function task_line(t)
		local since = type(t.started_at_ms) == "number" and t.started_at_ms <= D.format.now()
		return ("  %s  %s (%s%s)"):format(
			t.task_id,
			t.label or t.description or t.kind,
			t.kind,
			since and (", " .. elapsed(t)) or ""
		)
	end

	local function question(jobs, tasks)
		local n = #jobs + #tasks
		if #tasks == 0 then
			return ("%d background job%s still running — exit and stop %s?"):format(
				n,
				n == 1 and " is" or "s are",
				n == 1 and "it" or "them"
			)
		end
		local what = n == 1 and "task is" or (#jobs > 0 and "jobs and tasks are" or "tasks are")
		return ("%d background %s still running — exit and stop %s?"):format(n, what, n == 1 and "it" or "them")
	end

	-- a user's exit while background work runs: list it, leave only once confirmed. Jobs end with
	-- the process group at exit and stay open in the session, so a resume reports them (registry);
	-- subagents come back interrupted.
	local asking = false
	ctx:on("app/exit-requested", function()
		if asking then
			return
		end
		local jobs, tasks = running_jobs(), running_tasks()
		if #jobs + #tasks == 0 then
			ui.exit({ force = true })
			return
		end
		asking = true
		local _asking_guard <close> = require("mare_lib").guard(function()
			asking = false
		end)
		local lines = {}
		for _, j in ipairs(jobs) do
			lines[#lines + 1] = ("  %s  %s (%s)"):format(j.job_id, j.description or j.kind, elapsed(j))
		end
		for _, t in ipairs(tasks) do
			lines[#lines + 1] = task_line(t)
		end
		if #lines > 8 then
			local more = #lines - 8
			for i = #lines, 9, -1 do
				lines[i] = nil
			end
			lines[9] = ("  … and %d more"):format(more)
		end
		local ok, yes = pcall(ui.confirm, question(jobs, tasks) .. "\n" .. table.concat(lines, "\n"), false)
		_asking_guard:release()
		-- a confirmation that can't be shown must never trap the user
		if yes or not ok then
			ui.exit({ force = true })
		end
	end)

	return { sync = sync }
end
