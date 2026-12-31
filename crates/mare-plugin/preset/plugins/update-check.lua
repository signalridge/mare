-- update-check: at most once a day, after the first frame, ask
-- GitHub releases whether a newer mare exists and say so in one line. Never installs anything.
-- The only data sent is the request itself (no identifiers beyond the generic `mare/<version>`
-- user agent). Off with `mare.o.update_check = false` (or `MARE_NO_UPDATE_CHECK=1`,
-- `MARE_OFFLINE=1`, or `[plugins.update-check] enabled = false`).
-- Background version check, quiet on failure.

return {
	name = "update-check",
	provide = { "update-check" },
	-- `task` gives ctx:spawn, `bus` the mare event. It checks on ui/ready, once per launch: a
	-- reload does not check again (the check is once per interval anyway)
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
		plugins = { type = "boolean", default = true, desc = "Also check declared git plugins for updates." },
	},
	apply = function(ctx, cfg)
		local T = mare.i18n.bind("update-check")
		local MAX_RETRY_AFTER_SECS = 7 * 86400
		local function policy()
			local o = mare.o or mare.config or {}
			if mare.install and mare.install.policy then
				return mare.install.policy(o.update_check, cfg.enabled)
			end
			if cfg.enabled == false or o.update_check == false then
				return "disabled"
			end
			return "notify"
		end
		local function enabled()
			return policy() ~= "disabled"
		end

		local svc = {}
		--- check() -> {latest, current, newer, channel, managed?, command?, manual_hint?, release_url, policy} | nil, reason. Makes no request when disabled.
		function svc.check()
			local p = policy()
			if p == "disabled" then
				return nil, "disabled"
			end
			local ok, r = pcall(mare.http.request, {
				method = "GET",
				url = cfg.url,
				headers = { accept = "application/vnd.github+json" },
				timeout_ms = cfg.timeout_ms,
			})
			local now = os.time()
			local retry_until = nil
			if ok and type(r.headers) == "table" then
				local ra = tonumber(r.headers["retry-after"] or r.headers["Retry-After"])
				if ra and ra > 0 then
					retry_until = now + math.min(math.floor(ra), MAX_RETRY_AFTER_SECS)
				end
			end
			-- Keep the ordinary startup interval anchored to the actual attempt. A server backoff
			-- must not move that timestamp into the future and suppress the startup throttle.
			pcall((coroutine.isyieldable() and mare.state.update_async) or mare.state.update, function(s)
				s.update_check_at = now
				s.update_check_retry_after = retry_until
			end)
			if not ok or not r.ok then
				return nil, ok and ("HTTP " .. tostring(r.status)) or tostring(r)
			end
			local body = mare.json.decode(r:text() or "")
			local tag = type(body) == "table" and body.tag_name
			if type(tag) ~= "string" then
				return nil, "no tag_name"
			end
			local info = mare.install and mare.install.info()
				or {
					channel = "other",
					managed = false,
					release_url = "https://github.com/signalridge/mare/releases/latest",
				}
			local res = {
				latest = tag,
				current = mare.version,
				newer = mare.semver.is_newer_release(tag, mare.version),
				channel = info.channel,
				managed = info.managed,
				command = info.command,
				manual_hint = info.manual_hint,
				release_url = info.release_url,
				policy = p,
			}
			if res.newer then
				ctx.bus:emit("update-check/available", res)
			end
			return res
		end
		-- a mare.Service
		require("mare_lib").service(ctx, "update-check", svc)

		local function format_self_notice(res)
			local display = tostring(res.latest):gsub("^v", "")
			if res.managed and type(res.command) == "string" and res.command ~= "" then
				return T("mare {version} is published on GitHub (update via: {command})", {
					version = display,
					command = res.command,
				})
			end
			if type(res.command) == "string" and res.command ~= "" then
				return T("mare {version} is available ({command})", { version = display, command = res.command })
			end
			if type(res.manual_hint) == "string" and res.manual_hint ~= "" then
				return T("mare {version} is available ({hint})", { version = display, hint = res.manual_hint })
			end
			return T("mare {version} is available (download at {url})", {
				version = display,
				url = res.release_url or "https://github.com/signalridge/mare/releases/latest",
			})
		end

		-- automatically: interactive sessions only, after the UI is up, at most every interval
		ctx:on("ui/ready", function()
			-- not from development builds (tests, `cargo run`) skipping dev versions
			if mare.mode ~= "tui" or mare.debug_build or not enabled() then
				return
			end
			local read_fn = (coroutine.isyieldable() and mare.state.read_async) or mare.state.read
			local state = read_fn() or {}
			local now = os.time()
			local last = tonumber(state.update_check_at) or 0
			local age = now - last
			local interval_secs = (tonumber(cfg.interval_hours) or 24) * 3600
			if age >= 0 and age < interval_secs then
				return
			end
			local retry_until = tonumber(state.update_check_retry_after) or 0
			if retry_until > now and (retry_until - now) <= MAX_RETRY_AFTER_SECS then
				return
			end
			ctx:spawn(function()
				local res = svc.check()
				local plug_rows = nil
				if cfg.plugins ~= false and not mare.no_user_plugins and mare.plugins and mare.plugins.check then
					local ok_p, rows = pcall(mare.plugins.check)
					if ok_p and type(rows) == "table" then
						plug_rows = rows
					end
				end
				local noticed = type(state.update_notices) == "table" and state.update_notices or {}
				local prev_plugins = type(noticed.plugins) == "table" and noticed.plugins or {}
				local next_plugins = {}
				local parts = {}
				local next_self = noticed.self_version

				if res and res.newer then
					if res.policy == "auto" and res.channel == "standalone" and mare.install.stage_update then
						local ok_s, stage = pcall(mare.install.stage_update, cfg.url)
						if ok_s and type(stage) == "table" and stage.ok and stage.staged then
							local staged_ver = tostring(stage.staged.version):gsub("^v", "")
							parts[#parts + 1] = T("mare {version} staged (restart mare to apply)", {
								version = staged_ver,
							})
							next_self = res.latest
						elseif noticed.self_version ~= res.latest then
							parts[#parts + 1] = format_self_notice(res)
							next_self = res.latest
						end
					elseif noticed.self_version ~= res.latest then
						parts[#parts + 1] = format_self_notice(res)
						next_self = res.latest
					end
				elseif res and not res.newer then
					next_self = nil
				end

				local new_plugin_updates = 0
				local auto_queue = {}
				local auto_candidates = {}
				local new_auto_updates = 0
				-- Preserve previously noticed revisions for plugins not checked in the current
				-- project (e.g. a different project with an empty or disjoint plugin list).
				for k, v in pairs(prev_plugins) do
					next_plugins[k] = v
				end
				if plug_rows ~= nil then
					for _, row in ipairs(plug_rows) do
						if row.status == "unreachable" then
							-- Transient failure for this package: keep prior noticed revision intact.
						elseif row.status == "outdated" then
							local rev = type(row.target_commit) == "string"
									and row.target_commit ~= ""
									and row.target_commit
								or tostring(row.behind_count or 1)
							if row.auto_update then
								auto_queue[#auto_queue + 1] = row.name
								auto_candidates[#auto_candidates + 1] = { name = row.name, rev = rev }
							else
								next_plugins[row.name] = rev
								if prev_plugins[row.name] ~= rev then
									new_plugin_updates = new_plugin_updates + 1
								end
							end
						else
							-- Checked and no longer outdated (up-to-date, pinned, local): clear noticed entry.
							next_plugins[row.name] = nil
						end
					end
				end

				if #auto_queue > 0 and mare.plugins and mare.plugins.queue_auto_update then
					local ok_q, queued = pcall(mare.plugins.queue_auto_update, auto_queue)
					if ok_q and type(queued) == "number" and queued > 0 then
						for _, item in ipairs(auto_candidates) do
							next_plugins[item.name] = item.rev
							if prev_plugins[item.name] ~= item.rev then
								new_auto_updates = new_auto_updates + 1
							end
						end
					end
				end

				if new_plugin_updates > 0 then
					parts[#parts + 1] = new_plugin_updates == 1
							and T("{count} plugin update (mare update --plugins)", { count = new_plugin_updates })
						or T("{count} plugin updates (mare update --plugins)", { count = new_plugin_updates })
				end
				if new_auto_updates > 0 then
					parts[#parts + 1] = new_auto_updates == 1
							and T("{count} plugin update ready (/reload to apply)", { count = new_auto_updates })
						or T("{count} plugin updates ready (/reload to apply)", { count = new_auto_updates })
				end

				if #parts > 0 and mare.ui.connected() then
					mare.ui.notify(table.concat(parts, " · "), "info")
					pcall((coroutine.isyieldable() and mare.state.set_async) or mare.state.set, "update_notices", {
						self_version = next_self,
						plugins = next_plugins,
					})
				elseif #parts == 0 then
					-- Persist cleared/updated state only when something actually changed.
					local changed = next_self ~= noticed.self_version
					if not changed then
						for k, v in pairs(prev_plugins) do
							if next_plugins[k] ~= v then
								changed = true
								break
							end
						end
					end
					if not changed then
						for k, v in pairs(next_plugins) do
							if prev_plugins[k] ~= v then
								changed = true
								break
							end
						end
					end
					if changed then
						pcall((coroutine.isyieldable() and mare.state.set_async) or mare.state.set, "update_notices", {
							self_version = next_self,
							plugins = next_plugins,
						})
					end
				end
			end)
		end)
	end,
}
