local t = require("mare.test")
local describe = t.describe
local it = t.it
local expect = t.expect

describe("permissions M1 regressions", function()
	it("denies rm -rf across newly added wrappers, GNU abbreviations, bundled flags, and env -S escapes (#810)", function()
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
			"su -c 'rm -rf victim' nobody",
			"sudo -iu root rm -rf victim",
			"rm --rec --forc victim",
			"env -S 'rm\\_-rf\\_victim'",
		}) do
			local res = tools:execute({
				id = "perm-810-" .. cmd,
				name = "bash",
				arguments = { command = cmd },
			}, {
				approve = function()
					return { decision = "allow", source = "user" }
				end,
			})
			expect.truthy(res.is_error, "expected forbidden refusal for: " .. cmd)
			expect.truthy(res.refused, "expected refused = true for: " .. cmd)
		end

		host:dispose()
	end)

	it("catches PowerShell Unicode dashes and nested pwsh/powershell -Command invocations (#812)", function()
		for _, cmd in ipairs({
			"Remove-Item –Force victim",
			"Remove-Item —Recurse –Force victim",
			"Remove-Item ―Force victim",
			"pwsh –NoProfile —Command 'Remove-Item –Force victim'",
			'powershell ―c "powershell –c \'Remove-Item —Recurse —Force victim\'"',
		}) do
			local d = mare.text.dangerous(cmd, { shell = "powershell" })
			expect.eq(d, "windows_force_delete", "expected windows_force_delete for: " .. cmd)
		end

		local parsed = mare.text.shell_parse("pwsh –NoProfile —Command 'git status'", { shell = "powershell" })
		expect.truthy(parsed.analyzable)
		expect.eq(parsed.segments[1].argv, { "git", "status" })

		local nested = mare.text.shell_parse('pwsh –c "pwsh —Command \'git status\'"', { shell = "powershell" })
		expect.falsy(nested.analyzable)
		expect.eq(nested.reason, "nested shell")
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
			approve = function(_, _, verdict)
				asked_reason = verdict and verdict.reason or "asked"
				return { decision = "deny", source = "user" }
			end,
		})
		expect.truthy(res.refused)
		expect.truthy(asked_reason, "expected credential reminder prompt on .env")
		host:dispose()
	end)
end)
