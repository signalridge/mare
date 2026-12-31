local t = require("mare.test")
local describe = t.describe
local it = t.it
local expect = t.expect

-- Ports of Codex codex-rs/tui/src/app/tests/background_exit_tests.rs:
--   :438 daemon_ctrl_c_shows_background_exit_menu_and_escape_dismisses_it
--   :499 run_in_background_detaches_without_interrupting_main_or_side_threads
--   :772 non_daemon_ctrl_c_keeps_interrupt_behavior

local function with_ui_stubs(stubs, fn)
	local saved = {}
	for k, v in pairs(stubs) do
		saved[k] = mare.ui[k]
		mare.ui[k] = v
	end
	local ok, err = pcall(fn)
	for k in pairs(stubs) do
		mare.ui[k] = saved[k]
	end
	if not ok then
		error(err, 0)
	end
end

local function noop() end

local function stub_methods(names, overrides)
	local t_impl = {}
	for _, k in ipairs(names) do
		t_impl[k] = noop
	end
	for k, v in pairs(overrides) do
		t_impl[k] = v
	end
	return t_impl
end

local function make_host(opts)
	opts = opts or {}
	local state = {
		user_exit_events = 0,
		cancelled_jobs = {},
		cancelled_subagents = {},
		jobs = opts.jobs or {},
		tasks = opts.tasks or {},
		status = opts.status or { state = "idle" },
		agent = opts.agent or { busy = false, queued = 0 },
		compact_busy = opts.compact_busy == true,
	}
	local host = t.host({
		builtins = { "exit", "commands" },
	})
	host:provide(
		"jobs",
		stub_methods({ "read", "background", "start", "track", "get", "write" }, {
			list = function()
				return { data = state.jobs }
			end,
			cancel = function(_, id, reason)
				state.cancelled_jobs[#state.cancelled_jobs + 1] = { id = id, reason = reason }
				return {}
			end,
		})
	)
	host:provide(
		"tasks",
		stub_methods({
			"get",
			"register",
			"update",
			"finish",
			"active_approval",
			"approval_queue",
			"sync_approvals",
			"by_subagent",
			"has_workflow_parent",
			"all",
			"on_redraw",
			"current_view",
			"close_view",
			"dock_focused",
			"open_task",
			"open_subagent",
		}, {
			list = function()
				return { data = state.tasks }
			end,
			counts = function()
				local running, waiting, wf = 0, 0, nil
				for _, tk in ipairs(state.tasks) do
					if
						tk.status ~= "completed"
						and tk.status ~= "failed"
						and tk.status ~= "cancelled"
						and tk.status ~= "interrupted"
					then
						if tk.kind == "workflow" then
							wf = wf or tk
						end
						if tk.waiting then
							waiting = waiting + 1
						elseif tk.kind == "subagent" then
							running = running + 1
						end
					end
				end
				return running, waiting, wf
			end,
		})
	)
	host:provide("status", {
		get = function()
			return state.status
		end,
	})
	host:provide(
		"agent",
		stub_methods({
			"prompt",
			"steer",
			"cancel",
			"continue",
			"wait",
			"list_queue",
			"update_queued",
			"delete_queued",
			"list_messages",
			"messages",
			"prepare_commit",
			"activity",
			"register_activity",
			"set_messages",
			"adopt_session",
			"session_revision",
			"check_session_revision",
			"set_tool_states",
			"set_pending_request",
			"pending_request",
			"append",
			"persist_error",
			"notify",
			"interrupted",
			"set_session_id",
			"set_queued",
			"baseline_cut",
		}, {
			get = function()
				return state.agent
			end,
		})
	)
	host:provide(
		"subagent",
		stub_methods({
			"start",
			"register_type",
			"list_types",
			"drain",
			"list",
			"get",
			"get_transcript",
			"wait",
			"steer",
			"resume",
		}, {
			cancel = function(_, id)
				state.cancelled_subagents[#state.cancelled_subagents + 1] = id
				return {}
			end,
		})
	)
	host:provide(
		"compact",
		stub_methods({ "run", "register_stage", "measure", "cancel" }, {
			busy = function()
				return state.compact_busy
			end,
		})
	)
	host:load({
		name = "user-exit-listener",
		inject = { "bus" },
		apply = function(ctx)
			ctx:on("app/exit-requested", function()
				state.user_exit_events = state.user_exit_events + 1
			end)
		end,
	})
	expect.settled(host)
	return host, state
end

local function emit(host, name, data)
	local bus = assert(host:get("bus"))
	bus:emit(name, data or {})
end

describe("exit plugin and /detach", function()
	it("exits immediately when idle in both modes and notifies user listeners", function()
		local guards = {}
		local exits = 0
		with_ui_stubs({
			detachable = function()
				return nil
			end,
			exit_guard = function(on)
				guards[#guards + 1] = on
			end,
			exit = function(opts)
				if opts and opts.force then
					exits = exits + 1
				end
			end,
			select = function()
				error("must not open select when idle")
			end,
			confirm = function()
				error("must not open confirm when idle")
			end,
		}, function()
			local host, state = make_host()
			expect.eq(guards[#guards], true)
			emit(host, "app/exit-requested")
			expect.eq(exits, 1)
			expect.eq(state.user_exit_events, 1)
			-- Reload keeps the guard active
			local ok_reload = host:reload("exit")
			expect.truthy(ok_reload)
			expect.eq(guards[#guards], true)
		end)

		local det_exits = 0
		with_ui_stubs({
			detachable = function()
				return "proj-1234"
			end,
			attach_command = function()
				return "mare bg attach proj-1234"
			end,
			exit_guard = function() end,
			exit = function(opts)
				if opts and opts.force then
					det_exits = det_exits + 1
				end
			end,
			select = function()
				error("must not open select when idle")
			end,
		}, function()
			local host = make_host()
			emit(host, "app/exit-requested")
			expect.eq(det_exits, 1)
		end)
	end)

	it("detachable shows three-choice menu with quoted command and Esc dismisses (Codex :438)", function()
		---@type mare.UiSelectOpts|nil
		local captured = nil
		local exits = 0
		local detaches = 0
		with_ui_stubs({
			detachable = function()
				return "-my 'proj'"
			end,
			attach_command = function()
				return "mare bg attach -- '-my '\\''proj'\\'''"
			end,
			detach_terminal = function()
				detaches = detaches + 1
				return true
			end,
			exit_guard = function() end,
			exit = function(opts)
				if opts and opts.force then
					exits = exits + 1
				end
			end,
			width = function()
				return 60
			end,
			select = function(opts)
				captured = opts
				return nil, "cancelled"
			end,
		}, function()
			local host, state = make_host({
				jobs = {
					{
						job_id = "bash-1",
						kind = "bash",
						owner = "main",
						description = "sleep 30",
						status = "running",
						started_at_ms = math.floor(mare.task.now()),
					},
				},
				tasks = {
					{
						task_id = "t-1",
						subagent_id = "sub-1",
						kind = "subagent",
						label = "subagent one",
						status = "running",
						started_at_ms = math.floor(mare.task.now()),
					},
					{
						task_id = "t-2",
						subagent_id = "sub-2",
						kind = "subagent",
						label = "subagent two",
						status = "running",
						started_at_ms = math.floor(mare.task.now()),
					},
				},
				agent = { busy = true, queued = 1 },
				status = { state = "working" },
			})
			emit(host, "app/exit-requested")
			local sel = assert(captured)
			local items = assert(sel.items)
			expect.eq(sel.selected, 1)
			expect.eq(#items, 3)
			expect.eq(items[1].item_id, "background")
			expect.eq(items[1].detail, "Reattach with mare bg attach -- '-my '\\''proj'\\'''")
			expect.eq(items[2].item_id, "stop")
			expect.match(items[2].detail, "1 job, 2 subagents and the current turn")
			expect.match(items[2].detail, "drops 1 queued prompt")
			expect.eq(items[3].item_id, "stay")
			expect.eq(exits, 0)
			expect.eq(detaches, 0)
			expect.eq(#state.cancelled_jobs, 0)
			expect.eq(#state.cancelled_subagents, 0)
			for _, item in ipairs(items) do
				expect.truthy(type(item.lines) == "table" and #item.lines >= 1)
			end
		end)
	end)

	it("Keep running detaches without cancelling work (Codex :499)", function()
		local detaches = 0
		local exits = 0
		with_ui_stubs({
			detachable = function()
				return "work-1a2b"
			end,
			attach_command = function()
				return "mare bg attach work-1a2b"
			end,
			detach_terminal = function()
				detaches = detaches + 1
				return true
			end,
			exit_guard = function() end,
			exit = function()
				exits = exits + 1
			end,
			select = function()
				return 1, 1, nil, "", "background"
			end,
		}, function()
			local host, state = make_host({
				jobs = {
					{
						job_id = "bash-1",
						kind = "bash",
						owner = "main",
						status = "running",
						started_at_ms = math.floor(mare.task.now()),
					},
				},
				tasks = {
					{
						task_id = "t-1",
						subagent_id = "sub-1",
						kind = "subagent",
						label = "subagent one",
						status = "running",
						started_at_ms = math.floor(mare.task.now()),
					},
				},
			})
			emit(host, "app/exit-requested")
			expect.eq(detaches, 1)
			expect.eq(exits, 0)
			expect.eq(#state.cancelled_jobs, 0)
			expect.eq(#state.cancelled_subagents, 0)
		end)
	end)

	it("Stop and quit cancels running jobs and subagents then force-exits", function()
		local exits = 0
		local detaches = 0
		with_ui_stubs({
			detachable = function()
				return "work-1a2b"
			end,
			attach_command = function()
				return "mare bg attach work-1a2b"
			end,
			detach_terminal = function()
				detaches = detaches + 1
				return true
			end,
			exit_guard = function() end,
			exit = function(opts)
				if opts and opts.force then
					exits = exits + 1
				end
			end,
			select = function()
				return 2, 1, nil, "", "stop"
			end,
		}, function()
			local host, state = make_host({
				jobs = {
					{
						job_id = "bash-9",
						kind = "bash",
						owner = "main",
						status = "running",
						started_at_ms = math.floor(mare.task.now()),
					},
				},
				tasks = {
					{
						task_id = "t-9",
						subagent_id = "sub-9",
						kind = "subagent",
						label = "subagent nine",
						status = "running",
						started_at_ms = math.floor(mare.task.now()),
					},
				},
			})
			emit(host, "app/exit-requested")
			expect.eq(detaches, 0)
			expect.eq(exits, 1)
			expect.eq(#state.cancelled_jobs, 1)
			expect.eq(state.cancelled_jobs[1].id, "bash-9")
			expect.eq(#state.cancelled_subagents, 1)
			expect.eq(state.cancelled_subagents[1], "sub-9")
		end)
	end)

	it("non-detachable keeps jobs confirmation text and force-exits on confirm (Codex :772)", function()
		local prompt_seen = ""
		local exits = 0
		with_ui_stubs({
			detachable = function()
				return nil
			end,
			exit_guard = function() end,
			exit = function(opts)
				if opts and opts.force then
					exits = exits + 1
				end
			end,
			confirm = function(msg)
				prompt_seen = msg
				return true
			end,
		}, function()
			local host = make_host({
				jobs = {
					{
						job_id = "bash-1",
						kind = "bash",
						owner = "main",
						description = "long job",
						status = "running",
						started_at_ms = math.floor(mare.task.now()),
					},
				},
			})
			emit(host, "app/exit-requested")
			expect.match(prompt_seen, "^1 background job is still running — exit and stop it%?")
			expect.match(prompt_seen, "bash%-1")
			expect.eq(exits, 1)
		end)
	end)

	it("force-exits when select errors, is unavailable, or is interrupted by Ctrl+C", function()
		for _, mode in ipairs({ "error", "unavailable", "interrupted" }) do
			local exits = 0
			with_ui_stubs({
				detachable = function()
					return "work-1a2b"
				end,
				attach_command = function()
					return "mare bg attach work-1a2b"
				end,
				exit_guard = function() end,
				exit = function(opts)
					if opts and opts.force then
						exits = exits + 1
					end
				end,
				select = function()
					if mode == "error" then
						error("dialog boom")
					end
					return nil, mode
				end,
			}, function()
				local host = make_host({
					agent = { busy = true, queued = 0 },
					status = { state = "working" },
				})
				emit(host, "app/exit-requested")
				expect.eq(exits, 1)
			end)
		end
	end)

	it("cancels stale quit dialog on agent/settled even when status stays blocked", function()
		local cancel_seen = nil
		local exits = 0
		local detaches = 0
		with_ui_stubs({
			detachable = function()
				return "work-1a2b"
			end,
			attach_command = function()
				return "mare bg attach work-1a2b"
			end,
			detach_terminal = function()
				detaches = detaches + 1
				return true
			end,
			exit_guard = function() end,
			exit = function()
				exits = exits + 1
			end,
			select = function()
				return nil, "cancelled"
			end,
		}, function()
			local host, state = make_host({
				agent = { busy = true, queued = 0 },
				status = { state = "working" },
			})
			mare.ui.select = function(opts)
				cancel_seen = opts.cancel
				-- Simulate a real session where status stays "blocked" because of the open dialog
				-- and no status/changed event fires when the turn ends.
				state.status.state = "blocked"
				state.agent.busy = false
				emit(host, "agent/settled", { turn_id = "t-1", busy = false })
				return nil, "cancelled"
			end
			emit(host, "app/exit-requested")
			expect.truthy(cancel_seen ~= nil and cancel_seen:is_cancelled())
			expect.eq(exits, 0)
			expect.eq(detaches, 0)
		end)
	end)

	it("names job-only and compaction truthfully and refreshes open dialog on partial finish", function()
		---@type mare.UiSelectOpts|nil
		local captured = nil
		---@type mare.SelectItem[]|nil
		local updated = nil
		with_ui_stubs({
			detachable = function()
				return "work-1a2b"
			end,
			attach_command = function()
				return "mare bg attach work-1a2b"
			end,
			exit_guard = function() end,
			select = function(opts)
				captured = opts
				return nil, "cancelled"
			end,
		}, function()
			-- Unified status is "working" for a job too, but agent.busy is false: must NOT say "turn".
			local host = make_host({
				jobs = {
					{
						job_id = "bash-job",
						kind = "bash",
						owner = "main",
						status = "running",
						started_at_ms = math.floor(mare.task.now()),
					},
				},
				agent = { busy = false, queued = 0 },
				status = { state = "working" },
			})
			emit(host, "app/exit-requested")
			local sel = assert(captured)
			local items = assert(sel.items)
			expect.eq(items[2].detail, "Stops 1 job")
		end)

		captured = nil
		with_ui_stubs({
			detachable = function()
				return "work-1a2b"
			end,
			attach_command = function()
				return "mare bg attach work-1a2b"
			end,
			exit_guard = function() end,
			select = function(opts)
				captured = opts
				return nil, "cancelled"
			end,
		}, function()
			local host = make_host({
				agent = { busy = false, queued = 0 },
				status = { state = "working" },
				compact_busy = true,
			})
			emit(host, "app/exit-requested")
			local sel = assert(captured)
			local items = assert(sel.items)
			expect.eq(items[2].detail, "Stops the running compaction")
		end)

		captured = nil
		updated = nil
		with_ui_stubs({
			detachable = function()
				return "work-1a2b"
			end,
			attach_command = function()
				return "mare bg attach work-1a2b"
			end,
			exit_guard = function() end,
			select = function()
				return nil, "cancelled"
			end,
		}, function()
			local host, state = make_host({
				jobs = {
					{
						job_id = "bash-job",
						kind = "bash",
						owner = "main",
						status = "running",
						started_at_ms = math.floor(mare.task.now()),
					},
				},
				agent = { busy = true, queued = 0 },
				status = { state = "working" },
			})
			mare.ui.select = function(opts)
				captured = opts
				if opts.on_open then
					opts.on_open({
						update = function(_, next_items)
							updated = next_items
							return true
						end,
						is_open = function()
							return true
						end,
					})
				end
				state.agent.busy = false
				state.status.state = "blocked"
				emit(host, "agent/settled", { turn_id = "t-2", busy = false })
				return nil, "cancelled"
			end
			emit(host, "app/exit-requested")
			local sel = assert(captured)
			expect.eq(assert(sel.items)[2].detail, "Stops 1 job and the current turn")
			local upd = assert(updated)
			expect.eq(upd[2].detail, "Stops 1 job")
			expect.falsy(sel.cancel ~= nil and sel.cancel:is_cancelled())
		end)
	end)

	it("registers /detach only when mare.ui.detachable() is non-nil", function()
		with_ui_stubs({
			detachable = function()
				return nil
			end,
			exit_guard = function() end,
		}, function()
			local host = make_host()
			local cmds = assert(host:get("commands"))
			local found = false
			for _, d in ipairs(cmds:list().data) do
				if d.name == "detach" then
					found = true
				end
			end
			expect.eq(found, false)
		end)

		with_ui_stubs({
			detachable = function()
				return "work-1a2b"
			end,
			exit_guard = function() end,
		}, function()
			local host = make_host()
			local cmds = assert(host:get("commands"))
			local found = false
			for _, d in ipairs(cmds:list().data) do
				if d.name == "detach" then
					found = true
				end
			end
			expect.eq(found, true)
		end)
	end)
end)
