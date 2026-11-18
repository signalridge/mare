-- update-check (SPEC §3.3.1, §5.1 builtin table): at most once a day, after the first frame, ask
-- GitHub releases whether a newer mare exists and say so in one line. Never installs anything.
-- The only data sent is the request itself (no identifiers beyond the generic `mare/<version>`
-- user agent). Off with `mare.o.update_check = false` (or `[plugins.update-check] enabled = false`).
-- After pi / Kimi / Codex: a background version check, quiet on failure.

return {
	name = "update-check",
	-- started after the first frame (SPEC 3.2.1 deferred startup): neither it nor the first request needs it
	startup = "deferred",
	provide = { "update-check" },
	-- a native Cordis plugin (CK-3, §14): `task` gives ctx:spawn, `bus` the mare event. A
	-- deferred start sees ui/ready through the sticky replay; a reload does not check again (the
	-- check is once per interval anyway)
	cordis = true,
	inject = { "task", "bus" },
	config_schema = {
		enabled = { type = "boolean", default = true, desc = "Check for a newer release." },
		url = {
			type = "string",
			default = "https://api.github.com/repos/signalridge/mare/releases/latest",
			desc = "Release API endpoint to query.",
		},
		interval_hours = { type = "number", default = 24, desc = "Hours between checks." },
		timeout_ms = { type = "integer", default = 5000, desc = "Request timeout in milliseconds." },
	},
	apply = function(ctx, cfg)
		local function enabled()
			local o = mare.o or mare.config or {}
			return cfg.enabled ~= false and o.update_check ~= false
		end
		--- "1.2.10" > "1.2.9"; a leading "v" and pre-release suffixes are ignored
		local function newer(a, b)
			local function parts(v)
				local out = {}
				for n in tostring(v):gsub("^v", ""):gsub("[-+].*$", ""):gmatch("%d+") do
					out[#out + 1] = tonumber(n)
				end
				return out
			end
			local x, y = parts(a), parts(b)
			for i = 1, math.max(#x, #y) do
				local p, q = x[i] or 0, y[i] or 0
				if p ~= q then
					return p > q
				end
			end
			return false
		end

		local svc = {}
		--- check() -> {latest, current, newer} | nil, reason. Makes no request when disabled.
		function svc.check()
			if not enabled() then
				return nil, "disabled"
			end
			local ok, r = pcall(mare.http.request, {
				method = "GET",
				url = cfg.url,
				headers = { accept = "application/vnd.github+json" },
				timeout_ms = cfg.timeout_ms,
			})
			if not ok or not r.ok then
				return nil, ok and ("HTTP " .. tostring(r.status)) or tostring(r)
			end
			local body = mare.json.decode(r:text() or "")
			local tag = type(body) == "table" and body.tag_name
			if type(tag) ~= "string" then
				return nil, "no tag_name"
			end
			pcall(mare.state.set, "update_check_at", os.time()) -- locked, atomic; never over a corrupt file
			local res = { latest = tag, current = mare.version, newer = newer(tag, mare.version) }
			if res.newer then
				ctx.bus:emit("update-check/available", res)
			end
			return res
		end
		-- a mare.Service (SPEC 3.2, CK-3)
		require("mare_lib").service(ctx, "update-check", svc)

		-- automatically: interactive sessions only, after the UI is up, at most every interval
		ctx:on("ui/ready", function()
			-- not from development builds (tests, `cargo run`), like Codex skipping dev versions
			if mare.mode ~= "tui" or mare.debug_build or not enabled() then
				return
			end
			local last = (mare.state.read() or {}).update_check_at or 0
			if os.time() - last < cfg.interval_hours * 3600 then
				return
			end
			ctx:spawn(function()
				local res = svc.check()
				if res and res.newer and mare.ui.connected() then
					mare.ui.notify(("mare %s is available (you have %s)"):format(res.latest, res.current), "info")
				end
			end)
		end)
	end,
}
