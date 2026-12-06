local t = require("mare.test")
local describe = t.describe
local it = t.it
local expect = t.expect

describe("permissions M1 regressions", function()
	it(
		"denies rm -rf across newly added wrappers, GNU abbreviations, bundled flags, and env -S escapes (#810)",
		function()
			local host = t.host({
				builtins = { "permissions", "tools", "approvals" },
				config = {
					permissions = {
						preset = "full-access",
						rules = {
							{ argv = { "rm", "-rf" }, decision = "forbidden" },
							{ argv = { "rm" }, decision = "allow", scope = "all" },
						},
					},
				},
			})
			expect.settled(host)
			---@type mare.ToolsService
			local tools = assert(host:get("tools"))

			for _, cmd in ipairs({
				"setsid rm -rf victim",
				"flock -nx /tmp/lk rm -rf victim",
				"flock -c 'rm -rf victim' /tmp/lk",
				"ionice -tc3 rm -rf victim",
				"taskset -c 0 rm -rf victim",
				"chrt -b 0 rm -rf victim",
				"watch -n 1 'rm -rf victim'",
				"unshare -r rm -rf victim",
				"systemd-run --user rm -rf victim",
				"parallel rm -rf ::: victim",
				"script -q -c 'rm -rf victim' /dev/null",
				"script -q /dev/null -c 'rm -rf victim'",
				"stdbuf --out 0 rm -rf victim",
				"unshare --map-u 1000 rm -rf victim",
				"xargs --max-a 1 rm -rf victim",
				"sudo --us root rm -rf victim",
				"watch --int 1 -x rm -rf victim",
				"bash --rcfile /dev/null -c 'rm -rf victim'",
				"/usr/bin/time -f '%E' rm -rf victim",
				"su -c 'rm -rf victim' nobody",
				"su root -- -c 'rm -rf victim'",
				"su -- root -c 'rm -rf victim'",
				"parallel -N2 rm '{1}' '{2}' ::: -rf victim",
				"sudo -iu root rm -rf victim",
				"rm --rec --forc victim",
				"env -S 'rm\\_-rf\\_victim'",
			}) do
				local res = tools:execute({
					id = "perm-810-" .. cmd,
					name = "bash",
					arguments = { command = cmd },
				}, {
					on_state = function()
						return true
					end,
					approve = function()
						return { decision = "allow", source = "user" }
					end,
				})
				expect.truthy(res.is_error, "expected forbidden refusal for: " .. cmd)
				expect.truthy(res.refused, "expected refused = true for: " .. cmd)
				expect.falsy(tostring(res.content):find("on_state", 1, true), tostring(res.content))
			end

			host:dispose()
		end
	)

	it("catches PowerShell Unicode dashes and nested pwsh/powershell -Command invocations (#812)", function()
		for _, cmd in ipairs({
			"Remove-Item –Force victim",
			"Remove-Item —Recurse –Force victim",
			"Remove-Item ―Force victim",
			"pwsh –NoProfile —Command 'Remove-Item –Force victim'",
			"powershell ―c \"powershell –c 'Remove-Item —Recurse —Force victim'\"",
		}) do
			local d = mare.text.dangerous(cmd, { shell = "powershell" })
			expect.eq(d, "windows_force_delete", "expected windows_force_delete for: " .. cmd)
		end

		local parsed = mare.text.shell_parse("pwsh –NoProfile —Command 'git status'", { shell = "powershell" })
		expect.truthy(parsed.analyzable)
		expect.eq(parsed.segments[1].argv, { "git", "status" })

		local nested = mare.text.shell_parse("pwsh –c \"pwsh —Command 'git status'\"", { shell = "powershell" })
		expect.falsy(nested.analyzable)
		expect.eq(nested.reason, "nested shell")

		-- L2: mare.text.dangerous returns unwrapped cmds for powershell strings, argv arrays, and bash pwsh -c.
		local ps_rule, ps_cmds =
			mare.text.dangerous("pwsh -NoProfile -Command 'git push --force'", { shell = "powershell" })
		expect.eq(ps_rule, "destructive_git")
		local found_ps_git = false
		for _, c in ipairs(ps_cmds or {}) do
			if c[1] == "git" and c[2] == "push" and c[3] == "--force" then
				found_ps_git = true
			end
		end
		expect.truthy(found_ps_git, "expected unwrapped git push --force in powershell cmds")

		local argv_rule, argv_cmds = mare.text.dangerous({ "sudo", "--us", "root", "rm", "-rf", "victim" })
		expect.eq(argv_rule, "forced_rm")
		local found_argv_rm = false
		for _, c in ipairs(argv_cmds or {}) do
			if c[1] == "rm" and c[2] == "-rf" then
				found_argv_rm = true
			end
		end
		expect.truthy(found_argv_rm, "expected unwrapped rm -rf in argv cmds")

		local _, bash_pwsh_cmds = mare.text.dangerous("pwsh -c 'git push --force'", { shell = "bash" })
		local found_bash_pwsh = false
		for _, c in ipairs(bash_pwsh_cmds or {}) do
			if c[1] == "git" and c[2] == "push" and c[3] == "--force" then
				found_bash_pwsh = true
			end
		end
		expect.truthy(found_bash_pwsh, "expected unwrapped git push --force in bash pwsh -c cmds")

		-- M4: taskset (-c/--cpu-list boolean with pos_skip=1, -p/--pid abort) and watch (-c/-d boolean).
		local host_m4 = t.host({
			builtins = { "permissions", "tools", "approvals" },
			config = {
				permissions = {
					preset = "full-access",
					rules = {
						{ argv = { "Remove-Item", "-Force" }, decision = "forbidden" },
					},
				},
			},
		})
		expect.settled(host_m4)
		---@type mare.ToolsService
		local tools_m4 = assert(host_m4:get("tools"))
		local cmd_tool_calls = {
			{ "taskset", "-c", "-a", "0", "pwsh", "-c", "Remove-Item -Force victim" },
			{ "watch", "-c", "pwsh", "-c", "Remove-Item -Force victim" },
			{ "watch", "-d", "pwsh", "-c", "Remove-Item -Force victim" },
		}
		for idx, argv in ipairs(cmd_tool_calls) do
			local tname = "m4_wrap_" .. idx
			tools_m4:register(tname, {
				description = "M4 command tool",
				command_tool = true,
				command = { argv = argv },
				parameters = { type = "object", properties = {} },
				execute = function()
					return { content = "ok" }
				end,
			})
			local r = tools_m4:execute({ id = "m4-" .. idx, name = tname, arguments = {} }, {
				approve = function()
					return { decision = "allow", source = "user" }
				end,
			})
			expect.truthy(
				r.is_error and r.refused,
				"expected M4 wrapper to resolve powershell and refuse: " .. table.concat(argv, " ")
			)
		end
		host_m4:dispose()
	end)

	it("avoids recommending sandbox_permissions for file tools while keeping it for command tools (#822)", function()
		local host = t.host({
			builtins = { "permissions", "tools", "approvals" },
			config = {
				permissions = { preset = "auto", untrusted_preset = "auto" },
			},
		})
		expect.settled(host)
		---@type mare.ToolsService
		local tools = assert(host:get("tools"))

		local denied_dir = mare.fs.resolve("m1-outside-probe")
		tools:register("mock_write_denial", {
			description = "Simulate sandbox write denial on file-style schema",
			side_effect = "write",
			parameters = {
				type = "object",
				additionalProperties = false,
				properties = { path = { type = "string" } },
				required = { "path" },
			},
			execute = function(a)
				return {
					content = "Permission denied writing " .. a.path,
					is_error = true,
					sandbox_denials = { { path = a.path, sandbox_denied = "write" } },
				}
			end,
		})

		local file_res = tools:execute({
			id = "hint-file-1",
			name = "mock_write_denial",
			arguments = { path = denied_dir .. "/out.txt" },
		}, {
			on_state = function()
				return true
			end,
			approve = function()
				return { decision = "allow", source = "user" }
			end,
		})
		local write_def = assert(tools:get("write"))
		local write_props = write_def.parameters and write_def.parameters.properties or {}
		expect.eq(write_props.sandbox_permissions, nil)
		expect.eq(write_props.justification, nil)

		local bash_def = assert(tools:get("bash"))
		local bash_props = bash_def.parameters and bash_def.parameters.properties or {}
		expect.truthy(bash_props.sandbox_permissions ~= nil)
		expect.truthy(bash_props.justification ~= nil)

		expect.match(tostring(file_res.content), "request_permissions")
		expect.match(tostring(file_res.content), "additional_permissions")
		expect.falsy(tostring(file_res.content):find("sandbox_permissions =", 1, true))
		host:dispose()
	end)

	it("accepts sensitive.* options and emits credential reminders on literal sensitive args (#885)", function()
		local host = t.host({
			builtins = { "permissions", "tools", "approvals" },
			config = {
				permissions = {
					preset = "auto",
					sensitive = {
						enabled = true,
						disable = { "npmrc" },
						patterns = { "**/secret-config.yml" },
					},
				},
			},
		})
		expect.settled(host)
		---@type mare.ToolsService
		local tools = assert(host:get("tools"))
		local asked_reason
		local res = tools:execute({
			id = "sens-885",
			name = "read",
			arguments = { path = ".env" },
		}, {
			on_state = function()
				return true
			end,
			approve = function(_, _, verdict)
				asked_reason = verdict and verdict.reason or "asked"
				return { decision = "deny", source = "user" }
			end,
		})
		expect.truthy(res.refused)
		expect.truthy(asked_reason, "expected credential reminder prompt on .env")
		host:dispose()
	end)

	it("gates request_permissions hint on disabled tools and preserves worktree .git pointer paths (#822)", function()
		local host = t.host({
			builtins = { "permissions", "tools", "approvals" },
			config = {
				permissions = { preset = "auto", untrusted_preset = "auto" },
			},
		})
		expect.settled(host)
		---@type mare.ToolsService
		local tools = assert(host:get("tools"))
		tools:disable("request_permissions")
		expect.truthy(tools:is_disabled("request_permissions"), "tools:is_disabled('request_permissions') must be true")

		local outside = mare.fs.resolve("m2-outside-probe")
		tools:register("mock_write_denial_disabled", {
			description = "Simulate sandbox write denial without request_permissions",
			side_effect = "write",
			parameters = { type = "object", properties = { path = { type = "string" } } },
			execute = function(a)
				return {
					content = "Permission denied writing " .. a.path,
					is_error = true,
					sandbox_denials = { { path = a.path, sandbox_denied = "write" } },
				}
			end,
		})
		tools:register("mock_read_denial_disabled", {
			description = "Simulate sandbox read denial without request_permissions",
			side_effect = "read",
			parameters = { type = "object", properties = { path = { type = "string" } } },
			execute = function(a)
				return {
					content = "Permission denied reading " .. a.path,
					is_error = true,
					sandbox_denials = { { path = a.path, sandbox_denied = "read" } },
				}
			end,
		})

		local wres = tools:execute({
			id = "m2-w",
			name = "mock_write_denial_disabled",
			arguments = { path = outside .. "/out.txt" },
		}, {
			on_state = function()
				return true
			end,
			approve = function()
				return { decision = "allow", source = "user" }
			end,
		})
		expect.falsy(tostring(wres.content):find("request_permissions", 1, true), tostring(wres.content))
		expect.match(tostring(wres.content), "cannot be requested inline")

		local rres = tools:execute({
			id = "m2-r",
			name = "mock_read_denial_disabled",
			arguments = { path = outside .. "/secret.txt" },
		}, {
			on_state = function()
				return true
			end,
		})
		expect.falsy(tostring(rres.content):find("request_permissions", 1, true), tostring(rres.content))
		expect.match(tostring(rres.content), "cannot be requested inline")
		host:dispose()

		-- Worktree `.git` pointer file keeps `.git` path in request_permissions hint rather than workspace root.
		local host_wt = t.host({
			builtins = { "permissions", "tools", "approvals" },
			config = {
				permissions = { preset = "auto", untrusted_preset = "auto" },
			},
		})
		expect.settled(host_wt)
		local tools_wt = assert(host_wt:get("tools"))
		local wt_dir = (mare.paths and mare.paths.state or ".") .. "/m2-wt-" .. mare.crypto.random_hex(4)
		local wt_git = wt_dir .. "/.git"
		mare.fs.mkdir(wt_dir)
		mare.fs.write(wt_git, "gitdir: /tmp/nonexistent-main/.git/worktrees/wt\n")
		tools_wt:register("mock_wt_git_denial", {
			description = "Simulate sandbox denial on worktree .git pointer file",
			side_effect = "write",
			parameters = { type = "object", properties = { path = { type = "string" } } },
			execute = function(a)
				return {
					content = "Permission denied writing " .. a.path,
					is_error = true,
					sandbox_denials = { { path = a.path, sandbox_denied = "write" } },
				}
			end,
		})
		local wt_res = tools_wt:execute({
			id = "m2-wt",
			name = "mock_wt_git_denial",
			arguments = { path = wt_git },
		}, {
			on_state = function()
				return true
			end,
			approve = function()
				return { decision = "allow", source = "user" }
			end,
		})
		expect.match(tostring(wt_res.content), "%.git")
		mare.fs.remove(wt_git)
		mare.fs.remove(wt_dir)
		host_wt:dispose()
	end)
end)
