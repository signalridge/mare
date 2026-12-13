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
				"watch -n 1 'rm -rf victim'",
				"stdbuf --out 0 rm -rf victim",
				"xargs --max-a 1 rm -rf victim",
				"sudo --us root rm -rf victim",
				"watch --int 1 -x rm -rf victim",
				"bash --rcfile /dev/null -c 'rm -rf victim'",
				"/usr/bin/time -f '%E' rm -rf victim",
				"su -c 'rm -rf victim' nobody",
				"su root -- -c 'rm -rf victim'",
				"su -- root -c 'rm -rf victim'",
				"sudo -iu root rm -rf victim",
				"rm --rec --forc victim",
				"env -S 'rm\\_-rf\\_victim'",
				"builtin command rm -rf victim",
				"builtin exec rm -rf victim",
				"builtin eval 'rm -rf victim'",
				"command builtin exec rm -rf victim",
				"chroot / rm -rf victim",
				"busybox rm -rf victim",
				"strace -f -o /tmp/t rm -rf victim",
				"ltrace -o /tmp/l rm -rf victim",
				"nsenter -t 1 -m rm -rf victim",
				"unshare -r rm -rf victim",
				"taskset -c 0 rm -rf victim",
				"taskset 0x1 rm -rf victim",
				"rlwrap -H /tmp/h rm -rf victim",
			}) do
				expect.eq(
					mare.text.dangerous(cmd, { shell = "bash" }),
					"forced_rm",
					"expected forced_rm from mare.text.dangerous for: " .. cmd
				)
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

			-- Exercise shell_parse unwrap metadata driving Lua argv_shell for curated wrappers.
			local ps_host = t.host({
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
			expect.settled(ps_host)
			---@type mare.ToolsService
			local ps_tools = assert(ps_host:get("tools"))
			for idx, argv in ipairs({
				{ "builtin", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "sudo", "-u", "root", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "env", "FOO=1", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "chroot", "/", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "setsid", "-w", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "ionice", "-c", "3", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "flock", "/tmp/lk", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "watch", "-c", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "watch", "-d", "pwsh", "-c", "Remove-Item -Force victim" },
			}) do
				local tname = "unified_wrap_" .. idx
				ps_tools:register(tname, {
					description = "Unified wrapper probe",
					command_tool = true,
					command = { argv = argv },
					parameters = { type = "object", properties = {} },
					execute = function()
						return { content = "ok" }
					end,
				})
				local r = ps_tools:execute({ id = "uwrap-" .. idx, name = tname, arguments = {} }, {
					approve = function()
						return { decision = "allow", source = "user" }
					end,
				})
				expect.truthy(
					r.is_error and r.refused,
					"expected shell_parse + argv_shell to resolve powershell and refuse: " .. table.concat(argv, " ")
				)
			end
			ps_host:dispose()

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

		-- watch (-c/-d boolean) with -c / --color before pwsh.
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

		expect.eq(type(mare.config_describe), "function", "expected mare.config_describe")
		local described = mare.config_describe({
			"plugins.permissions.sensitive.enabled",
			"plugins.permissions.sensitive.disable",
			"plugins.permissions.sensitive.patterns",
		})
		expect.eq(type(described), "table")
		local descs = {}
		local enabled_entry = described["plugins.permissions.sensitive.enabled"]
		if type(enabled_entry) == "table" and type(enabled_entry.description) == "string" then
			descs.enabled = enabled_entry.description
			local disable_entry = described["plugins.permissions.sensitive.disable"]
			local patterns_entry = described["plugins.permissions.sensitive.patterns"]
			descs.disable = type(disable_entry) == "table" and disable_entry.description or nil
			descs.patterns = type(patterns_entry) == "table" and patterns_entry.description or nil
		else
			-- `mare test --clean` (and isolated test hosts with permissions disabled) skip plugin schema
			-- registration; read `plugins/permissions.lua` from the runtime directory CWD-independently.
			local src
			if mare.plugins and mare.plugins.ensure_runtime then
				local ok_rt, rt_dir = pcall(mare.plugins.ensure_runtime)
				if ok_rt and type(rt_dir) == "string" and rt_dir ~= "" then
					local ok_read, content = pcall(mare.fs.read, rt_dir .. "/plugins/permissions.lua")
					if ok_read and type(content) == "string" then
						src = content
					end
				end
			end
			if type(src) ~= "string" then
				local ok_src, content = pcall(mare.fs.read, "crates/mare-plugin/preset/plugins/permissions.lua")
				if ok_src and type(content) == "string" then
					src = content
				end
			end
			expect.truthy(type(src) == "string", "expected permissions.lua schema source")
			local sensitive_block = tostring(src):match("sensitive%s*=%s*{.-fields%s*=%s*{(.-)\n\t\t}")
			expect.truthy(type(sensitive_block) == "string", "expected sensitive.fields in permissions.lua")
			for _, field in ipairs({ "enabled", "disable", "patterns" }) do
				local block = tostring(sensitive_block):match(field .. "%s*=%s*(%b{})")
				descs[field] = block and block:match('desc%s*=%s*"([^"]+)"') or nil
			end
		end
		for _, field in ipairs({ "enabled", "disable", "patterns" }) do
			expect.truthy(
				type(descs[field]) == "string" and descs[field] ~= "",
				"expected non-empty desc for sensitive." .. field
			)
		end
		local enabled_lower = descs.enabled:lower()
		expect.truthy(
			enabled_lower:find("ask", 1, true) ~= nil,
			"expected sensitive.enabled desc to state asking, got: " .. descs.enabled
		)
		expect.falsy(
			enabled_lower:find("warn", 1, true) ~= nil,
			"sensitive.enabled desc must not say warn, got: " .. descs.enabled
		)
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

	it(
		"exposes shell_parse unwrap metadata (command_index, command_name, wrapped, unwrap_uncertain) and refuses wrapper rules (#810)",
		function()
			-- Verify curated wrappers + eval + sh -c behavior via public mare.text.shell_parse API.
			local direct = mare.text.shell_parse("git status", { shell = "bash" })
			expect.truthy(direct.analyzable)
			expect.eq(direct.segments[1].command_index, 1)
			expect.eq(direct.segments[1].command_name, "git")
			expect.eq(direct.segments[1].wrapped, false)
			expect.eq(direct.segments[1].unwrap_uncertain, false)

			local wrapped = mare.text.shell_parse("sudo -u root env FOO=1 git status", { shell = "bash" })
			expect.truthy(wrapped.analyzable)
			expect.eq(wrapped.segments[1].unwrapped, { "git", "status" })
			expect.eq(wrapped.segments[1].command_index, 6)
			expect.eq(wrapped.segments[1].command_name, "git")
			expect.eq(wrapped.segments[1].wrapped, true)
			expect.eq(wrapped.segments[1].unwrap_uncertain, false)

			local env_split = mare.text.shell_parse("env -S 'git\\_status'", { shell = "bash" })
			expect.falsy(env_split.analyzable)
			expect.eq(env_split.segments[1].command_name, "git")
			expect.eq(env_split.segments[1].wrapped, true)
			expect.eq(env_split.segments[1].unwrap_uncertain, true)

			local su_wrap = mare.text.shell_parse("su -c 'git status' nobody", { shell = "bash" })
			expect.falsy(su_wrap.analyzable)
			expect.eq(su_wrap.segments[1].command_name, "sh")
			expect.eq(su_wrap.segments[1].wrapped, true)
			expect.eq(su_wrap.segments[1].unwrap_uncertain, true)

			local bad_flag = mare.text.shell_parse("sudo --bogus-flag git status", { shell = "bash" })
			expect.falsy(bad_flag.analyzable)
			expect.eq(bad_flag.segments[1].wrapped, true)
			expect.eq(bad_flag.segments[1].unwrap_uncertain, true)

			local bad_short = mare.text.shell_parse("env -Z ls", { shell = "bash" })
			expect.truthy(bad_short.analyzable)
			expect.eq(bad_short.segments[1].wrapped, true)
			expect.eq(bad_short.segments[1].unwrap_uncertain, true)

			-- Every curated wrapper in NEVER_RULE refuses persistent amendments.
			local rule_host = t.host({
				builtins = { "permissions", "tools", "approvals" },
				config = {
					permissions = { preset = "auto" },
				},
			})
			expect.settled(rule_host)
			---@type mare.ToolsService
			local rule_tools = assert(rule_host:get("tools"))

			local function probe_amendment(cmd)
				local asked = false
				local captured_amendment
				rule_tools:execute({
					id = "amend-" .. cmd,
					name = "bash",
					arguments = { command = cmd, sandbox_permissions = "all", justification = "probe" },
				}, {
					on_state = function()
						return true
					end,
					approve = function(_, _, verdict)
						asked = true
						captured_amendment = verdict and verdict.amendment or nil
						return { decision = "deny", source = "user" }
					end,
				})
				expect.truthy(asked, "expected approval prompt for: " .. cmd)
				return captured_amendment
			end

			for _, cmd in ipairs({
				"sudo true",
				"doas true",
				"env true",
				"command true",
				"builtin true",
				"exec true",
				"nohup true",
				"nice true",
				"timeout 5 true",
				"xargs true",
				"time true",
				"stdbuf -o0 true",
				"chronic true",
				"busybox true",
				"su -c true nobody",
				"chroot / true",
				"setsid true",
				"ionice -c 3 true",
				"watch -n 1 true",
				"flock /tmp/lk true",
				"strace true",
				"ltrace true",
				"taskset 1 true",
				"unshare true",
				"nsenter true",
				"rlwrap true",
				"expect -c true",
			}) do
				local amend = probe_amendment(cmd)
				expect.eq(amend, nil, "expected nil amendment (NEVER_RULE) for: " .. cmd)
			end

			rule_host:dispose()
		end
	)
end)
