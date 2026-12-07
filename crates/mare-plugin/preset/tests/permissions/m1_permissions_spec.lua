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
				"builtin command rm -rf victim",
				"builtin exec rm -rf victim",
				"builtin eval 'rm -rf victim'",
				"command builtin exec rm -rf victim",
				"coproc rm -rf victim; wait",
				"coproc MYNAME { rm -rf victim; }",
				"prlimit rm -rf victim",
				"prlimit --nofile=1024 rm -rf victim",
				"setarch x86_64 rm -rf victim",
				"linux64 rm -rf victim",
				"linux32 rm -rf victim",
				"setpriv rm -rf victim",
				"runuser -u nobody rm -rf victim",
				"runuser -c 'rm -rf victim'",
				"pkexec --user root rm -rf victim",
				"sg docker -c 'rm -rf victim'",
				"firejail --noprofile --net=none rm -rf victim",
				"bwrap --ro-bind /usr /usr --bind /tmp /tmp --setenv FOO bar -- rm -rf victim",
				"numactl -C 0 rm -rf victim",
				"fakeroot rm -rf victim",
				"eatmydata rm -rf victim",
				"dbus-run-session -- rm -rf victim",
				"xvfb-run -a rm -rf victim",
				"caffeinate -d -t 5 rm -rf victim",
				"cpulimit -l 50 rm -rf victim",
				"faketime '2020-01-01 00:00:00' rm -rf victim",
				"proxychains -q rm -rf victim",
				"proxychains4 -f /tmp/p.conf rm -rf victim",
				"torsocks -i rm -rf victim",
				"valgrind --leak-check=full rm -rf victim",
				"cgexec -g cpu:grp rm -rf victim",
				"strace rm -rf victim",
				"ltrace -o /dev/null rm -rf victim",
				"nsenter rm -rf victim",
				"rlwrap rm -rf victim",
				"ip netns exec ns rm -rf victim",
				"x86_64 rm -rf victim",
				"i386 rm -rf victim",
				"i686 rm -rf victim",
				"uname26 rm -rf victim",
				"gdb --args rm -rf victim",
				"gdb -q -ex 'run' --args rm -rf victim",
				"direnv exec . rm -rf victim",
				"mise exec -- rm -rf victim",
				"mise -C /tmp x node@24 -- rm -rf victim",
				"mise exec -c 'rm -rf victim'",
				"unbuffer rm -rf victim",
				"unbuffer -p rm -rf victim",
				"flatpak-spawn --host rm -rf victim",
				"systemd-inhibit rm -rf victim",
				"chpst rm -rf victim",
				"chpst -u nobody -L /tmp/lk rm -rf victim",
				"setuidgid nobody rm -rf victim",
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

			-- Exercise Lua WRAPPER_SPECS argv_shell unwrapping to powershell for unified wrappers.
			tools:register("forbid_ps_probe", {
				description = "Unused placeholder",
				parameters = { type = "object", properties = {} },
				execute = function()
					return { content = "ok" }
				end,
			})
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
				{ "coproc", "MYNAME", "{", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "prlimit", "--nofile=1024", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "setarch", "x86_64", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "linux64", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "linux32", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "setpriv", "--no-new-privs", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "runuser", "-u", "nobody", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "pkexec", "--user", "root", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "firejail", "--noprofile", "--net=none", "pwsh", "-c", "Remove-Item -Force victim" },
				{
					"bwrap",
					"--ro-bind",
					"/usr",
					"/usr",
					"--setenv",
					"K",
					"V",
					"pwsh",
					"-c",
					"Remove-Item -Force victim",
				},
				{ "numactl", "-C", "0", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "fakeroot", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "eatmydata", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "dbus-run-session", "--", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "xvfb-run", "-a", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "caffeinate", "-d", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "cpulimit", "-l", "50", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "faketime", "2020-01-01", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "proxychains", "-q", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "proxychains4", "-f", "/tmp/p.conf", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "torsocks", "-i", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "valgrind", "--leak-check=full", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "cgexec", "-g", "cpu:g", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "strace", "-e", "trace=execve", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "ltrace", "-o", "/dev/null", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "nsenter", "-t", "1", "-m", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "rlwrap", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "ip", "-j", "netns", "exec", "ns", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "gdb", "-batch", "-eval-command", "run", "--args", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "mise", "-P", "dev", "exec", "--", "pwsh", "-c", "Remove-Item -Force victim" },
				{ "mise", "--debug", "exec", "--", "pwsh", "-c", "Remove-Item -Force victim" },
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
					"expected Lua WRAPPER_SPECS to resolve powershell and refuse: " .. table.concat(argv, " ")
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

	it("handles real-binary wrapper edge cases, ast-grep/ip analyzability, and NEVER_RULE sync (#810)", function()
		local host = t.host({
			builtins = { "permissions", "tools", "approvals" },
			config = {
				permissions = {
					preset = "full-access",
					rules = {
						{ argv = { "rm", "-rf" }, decision = "forbidden" },
						{ argv = { "git", "push" }, decision = "forbidden" },
					},
				},
			},
		})
		expect.settled(host)
		---@type mare.ToolsService
		local tools = assert(host:get("tools"))

		for _, cmd in ipairs({
			"setarch -R rm -rf victim",
			"setarch --addr-no-randomize rm -rf victim",
			"setarch -R sh -c 'rm -rf victim'",
			"nsenter -m/proc/1/ns/mnt rm -rf victim",
			"nsenter -w/opt rm -rf victim",
			"prlimit -n1024 rm -rf victim",
			"prlimit -n1024p rm -rf victim",
			"ip -all netns exec rm -rf victim",
			"ip -a netns exec rm -rf victim",
			"ip net ex myns rm -rf victim",
			"ip ne exec myns rm -rf victim",
			"sg docker 'rm -rf victim'",
			"sg - docker 'rm -rf victim'",
			"sg docker rm -rf victim",
			"bwrap --disable-userns --size 1024 --overlay /a /b /c rm -rf victim",
			"gdb -batch -eval-command run --args rm -rf victim",
			"gdb -batch -directory /tmp -ex run --args rm -rf victim",
			"gdb -batch -iex='set pagination off' -ex run --args rm -rf victim",
			"mise -P dev exec -- rm -rf victim",
			"mise --profile dev exec -- rm -rf victim",
			"mise --debug exec -- rm -rf victim",
			"mise --trace exec -- rm -rf victim",
			"mise --log-level warn exec -- rm -rf victim",
			"mise exec -P dev -- rm -rf victim",
		}) do
			expect.eq(mare.text.dangerous(cmd, { shell = "bash" }), "forced_rm", "expected forced_rm: " .. cmd)
			local res = tools:execute({
				id = "m1v4-deny-" .. cmd,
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
			expect.truthy(res.is_error and res.refused, "expected forbidden refusal for: " .. cmd)
		end

		for _, cmd in ipairs({
			"gdb -batch -eval-command run --args git push --force",
			"gdb -batch -directory /tmp -ex run --args git push --force",
			"mise -P dev exec -- git push --force",
		}) do
			local res = tools:execute({
				id = "m1v6-forbid-" .. cmd,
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
			expect.truthy(res.is_error and res.refused, "expected forbidden refusal for: " .. cmd)
		end

		for _, cmd in ipairs({
			"sg --pattern 'foo($A)' src",
			"sg scan src",
			"ip -stats link show lo",
			"ip -force -br addr",
			"direnv status",
			"direnv allow",
			"direnv export bash",
			"direnv --version",
			"direnv --help",
			"mise ls",
			"mise doctor",
			"mise use node@24",
			"mise --version",
			"mise -V",
			"gdb",
			"gdb -q prog",
		}) do
			local parsed = mare.text.shell_parse(cmd, { shell = "bash" })
			expect.truthy(
				parsed.analyzable,
				"expected analyzable=true for: " .. cmd .. " (" .. tostring(parsed.reason) .. ")"
			)
		end

		local sg_shell = mare.text.shell_parse("sg docker 'echo hi'", { shell = "bash" })
		expect.falsy(sg_shell.analyzable)
		host:dispose()

		-- Every wrapper in WRAPPER_BINS (except ip with safe non-netns subcommands) refuses persistent amendments.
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
			"builtin true",
			"coproc true",
			"prlimit --nofile=1024 true",
			"setarch x86_64 true",
			"linux64 true",
			"linux32 true",
			"setpriv --no-new-privs true",
			"runuser -u nobody true",
			"pkexec --user root true",
			"sg --pattern 'foo($A)' src",
			"firejail --noprofile true",
			"bwrap --ro-bind / / true",
			"numactl -C 0 true",
			"fakeroot -u true",
			"eatmydata true",
			"dbus-run-session -- true",
			"xvfb-run -a true",
			"caffeinate -d true",
			"cpulimit -l 50 true",
			"faketime 2020-01-01 true",
			"proxychains -q true",
			"proxychains4 -q true",
			"torsocks -i true",
			"valgrind --quiet true",
			"cgexec -g cpu:g true",
			"sudo true",
			"doas true",
			"env true",
			"command true",
			"exec true",
			"nohup true",
			"nice true",
			"timeout 5 true",
			"xargs true",
			"time true",
			"stdbuf -o0 true",
			"chronic true",
			"busybox true",
			"setsid true",
			"flock /tmp/lk true",
			"ionice -c 3 true",
			"taskset -c 0 true",
			"chrt -b 0 true",
			"watch -n 1 true",
			"unshare -r true",
			"systemd-run --user true",
			"parallel true ::: a",
			"script -q -c true /dev/null",
			"su -c true nobody",
			"chroot / true",
			"strace true",
			"ltrace true",
			"nsenter -t 1 true",
			"rlwrap true",
			"ip netns exec ns1 true",
			"ip net ex ns1 true",
			"ip -j addr",
			"x86_64 true",
			"i386 true",
			"i686 true",
			"uname26 true",
			"systemd-inhibit true",
			"chpst true",
			"setuidgid nobody true",
			"flatpak-spawn --host true",
			"unbuffer true",
			"gdb --args true",
			"gdb -q prog",
			"gdb -batch -eval-command run --args true",
			"gdb -batch -directory /tmp -ex run --args true",
			"gdb -batch -iex='set pagination off' -ex run --args true",
			"direnv exec . true",
			"direnv --version",
			"direnv --help",
			"mise exec -- true",
			"mise x -- true",
			"mise -C /tmp exec -- true",
			"mise -P dev exec -- true",
			"mise --profile dev exec -- true",
			"mise --debug exec -- true",
			"mise --trace exec -- true",
			"mise --log-level warn exec -- true",
			"mise exec -P dev -- true",
			"mise --version",
			"mise -V",
		}) do
			local amend = probe_amendment(cmd)
			expect.eq(amend, nil, "expected nil amendment (NEVER_RULE) for: " .. cmd)
		end

		local ip_link_amend = probe_amendment("ip link show")
		expect.truthy(ip_link_amend ~= nil, "expected ip link show to offer an amendment")
		expect.eq(ip_link_amend and ip_link_amend.argv, { "ip", "link" })
		local direnv_status_amend = probe_amendment("direnv status")
		expect.truthy(direnv_status_amend ~= nil, "expected direnv status to offer an amendment")
		expect.eq(direnv_status_amend and direnv_status_amend.argv, { "direnv", "status" })
		local mise_ls_amend = probe_amendment("mise ls")
		expect.truthy(mise_ls_amend ~= nil, "expected mise ls to offer an amendment")
		expect.eq(mise_ls_amend and mise_ls_amend.argv, { "mise", "ls" })
		rule_host:dispose()
	end)
end)
