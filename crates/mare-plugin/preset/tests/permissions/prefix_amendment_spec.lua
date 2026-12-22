local t = require("mare.test")
local describe = t.describe
local it = t.it
local expect = t.expect

-- #1157: "always allow" must never offer a Codex-banned, too-general prefix (a bare `rm`,
-- `npm run`, an interpreter): with the call's requested scope such a rule would permanently
-- widen every later `rm …` / `npm run <any script>`. Banned list ported from Codex
-- codex-rs/core/src/exec_policy.rs:64-153 (refusal at :1080-1087).
describe("permissions remembered-prefix breadth (#1157)", function()
	local function new_host()
		local host = t.host({
			builtins = { "permissions", "tools", "approvals" },
			config = { permissions = { preset = "auto" } },
		})
		expect.settled(host)
		---@type mare.ToolsService
		local tools = assert(host:get("tools"))
		return host, tools
	end

	-- the amendment the approval dialog offers for `cmd` (answered with deny: nothing runs)
	local function offered(tools, cmd, sandbox)
		local asked, amendment = false, nil
		tools:execute({
			id = "probe-" .. cmd,
			name = "bash",
			arguments = { command = cmd, sandbox_permissions = sandbox, justification = "probe" },
		}, {
			on_state = function()
				return true
			end,
			approve = function(_, _, verdict)
				asked = true
				amendment = verdict and verdict.amendment or nil
				return { decision = "deny", source = "user" }
			end,
		})
		return asked, amendment
	end

	local function joined(argv)
		return argv and table.concat(argv, " ") or "<none>"
	end

	it("does not offer a banned prefix as an always-allow rule", function()
		local host, tools = new_host()

		-- control: a specific prefix is offered, and an already-banned interpreter is refused
		local asked_git, git = offered(tools, "git status", "network")
		expect.truthy(asked_git, "control: expected a prompt for git status")
		expect.eq(git and joined(git.argv), "git status", "control: git status prefix")
		local _, py3 = offered(tools, "python3 -c 1", "network")
		expect.eq(py3, nil, "control: python3 (already in NEVER_RULE) offers no amendment")

		local banned = {
			{ "rm -r build", "rm" },
			{ "npm run build", "npm run" },
			{ "pnpm run build", "pnpm run" },
			{ "yarn run build", "yarn run" },
			{ "Rscript -e 1", "Rscript" },
			{ "julia -e 1", "julia" },
			{ "nodejs -e 1", "nodejs" },
			{ "py -c 1", "py" },
			{ "pypy -c 1", "pypy" },
			{ "pypy3 -c 1", "pypy3" },
			{ "pythonw -c 1", "pythonw" },
			{ "pyw -c 1", "pyw" },
		}
		local offenders = {}
		for _, case in ipairs(banned) do
			local cmd, prefix = case[1], case[2]
			local asked, amend = offered(tools, cmd, "network")
			expect.truthy(asked, "expected an approval prompt for: " .. cmd)
			if amend and amend.argv and joined(amend.argv) == prefix then
				offenders[#offenders + 1] = ("%q -> always allow `%s` (scope=%s, expires=%s)"):format(
					cmd,
					joined(amend.argv),
					tostring(amend.scope),
					tostring(amend.expires)
				)
			end
		end
		expect.eq(#offenders, 0, "banned prefixes offered:\n  " .. table.concat(offenders, "\n  "))
		local _, npm = offered(tools, "npm run build", "network")
		expect.eq(npm and joined(npm.argv), "npm run build", "`npm run` keeps the script name")
		host:dispose()
	end)

	it("approving `npm run build` (all) with always-allow does not silently cover `npm run other`", function()
		local host, tools = new_host()
		local first_asked = false
		tools:execute({
			id = "amend-npm-build",
			name = "bash",
			arguments = { command = "npm run build", sandbox_permissions = "all", justification = "build" },
		}, {
			on_state = function()
				return true
			end,
			approve = function(_, _, verdict)
				first_asked = true
				return { decision = "allow_amend", amendment = verdict and verdict.amendment, source = "user" }
			end,
		})
		expect.truthy(first_asked, "expected a prompt for the first npm run build")

		local second_asked = false
		tools:execute({
			id = "later-npm-other",
			name = "bash",
			arguments = { command = "npm run other-script", sandbox_permissions = "all", justification = "x" },
		}, {
			on_state = function()
				return true
			end,
			approve = function()
				second_asked = true
				return { decision = "deny", source = "user" }
			end,
		})
		expect.truthy(
			second_asked,
			"`npm run other-script` requesting full access ran with no prompt after approving only `npm run build`"
		)
		host:dispose()
	end)
end)
