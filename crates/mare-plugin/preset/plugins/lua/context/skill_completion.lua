-- context.skill_completion: `$` completion in the TUI for mentionable skills; part of the
-- `context` plugin (plugins/context.lua).
-- Offers the exact set of skills `$name` mentions can expand (context/skill_mentions.lua):
-- enabled skills (including `disable-model-invocation`, excluding `disabled_skills`) whose
-- name fits `[%w_%-]+`, triggered only on `$` at a word start outside shell mode.
-- Skill reads run in a single plugin-owned background task so a completion timeout never loses
-- an in-flight read; a warm cache serves immediately while refreshing behind (within a brief
-- grace wait on a new `$` token so fast local edits show up right away).
local LIMIT = 50
local MAX_DETAIL_WIDTH = 60
local REFRESH_WAIT_MS = 150

return function(D)
	local one_line = D.one_line

	local function clean_detail(s)
		if type(s) ~= "string" or s == "" then
			return nil
		end
		local cleaned = one_line(mare.text.strip_invisible(mare.text.sanitize(s)))
		if cleaned == "" then
			return nil
		end
		return mare.text.trunc_width(cleaned, MAX_DETAIL_WIDTH)
	end

	local function register(sub)
		local cached = nil -- nil | { names = string[], items_by_name = table<string, table> }
		local last_line, last_start = nil, nil
		local epoch = 0
		local inflight = nil -- nil | { task = mare.Task?, epoch = integer, waiters = mare.BoundedSender[] }
		local disposed = false

		local function finish_run(run)
			if inflight == run then
				inflight = nil
			end
			local waiters = run.waiters
			run.waiters = {}
			for _, tx in ipairs(waiters) do
				tx:try_send(true)
			end
		end

		local function clear_cache()
			epoch = epoch + 1
			cached = nil
			last_line, last_start = nil, nil
			local old = inflight
			inflight = nil
			if old then
				if old.task then
					pcall(old.task.abort, old.task)
				end
				finish_run(old)
			end
		end

		sub:on("workspace/changed", clear_cache)
		sub:on("session/changed", clear_cache)
		sub:effect(function()
			return function()
				disposed = true
				clear_cache()
			end
		end, "context skill completion cache")

		local function load_entries()
			local ok, skills = pcall(D.skills.enabled_skills)
			if not ok or type(skills) ~= "table" then
				mare.log("warn", "context: reading skills for $ completion failed: " .. tostring(skills))
				return nil
			end
			local names, items_by_name = {}, {}
			for _, sk in ipairs(skills) do
				local name = sk.name
				if type(name) == "string" and name:match("^[%w_%-]+$") then
					names[#names + 1] = name
					items_by_name[name] = {
						label = "$" .. name,
						insert = "$" .. name .. " ",
						consume_trailing = " ",
						detail = clean_detail(sk.description),
						style = "MareAccent",
					}
				end
			end
			table.sort(names)
			return names, items_by_name
		end

		local function ensure_refresh()
			if disposed then
				return nil
			end
			if inflight and inflight.epoch == epoch then
				return inflight
			end
			if inflight then
				local old = inflight
				inflight = nil
				if old.task then
					pcall(old.task.abort, old.task)
				end
				finish_run(old)
			end
			local my_epoch = epoch
			local run = { epoch = my_epoch, waiters = {}, task = nil }
			inflight = run
			run.task = sub:spawn(function()
				local _guard <close> = setmetatable({}, {
					__close = function()
						finish_run(run)
					end,
				})
				local names, items_by_name = load_entries()
				if not disposed and epoch == my_epoch and names ~= nil then
					cached = { names = names, items_by_name = items_by_name }
				end
			end)
			return run
		end

		local function wait_for_run(run, max_ms)
			local tx, rx = mare.task.channel(1)
			run.waiters[#run.waiters + 1] = tx
			local _rm <close> = setmetatable({}, {
				__close = function()
					for i = #run.waiters, 1, -1 do
						if run.waiters[i] == tx then
							table.remove(run.waiters, i)
							break
						end
					end
				end,
			})
			if max_ms then
				mare.task.timeout(max_ms, function()
					rx:recv()
				end)
			else
				rx:recv()
			end
		end

		sub.ui:completion_register({
			name = "skills",
			triggers = { "$" },
			min_prefix = 0,
			score_offset = 5,
			enabled = function(ev)
				if ev.shell_mode then
					return false
				end
				local tok = ev.token or ""
				return string.match(tok, "^%$[%w_%-]*$") ~= nil
			end,
			complete = function(ev)
				local query = string.match(ev.token or "", "^%$([%w_%-]*)$")
				if not query then
					return {}
				end
				local line, start = ev.line_index, ev.start
				local needs_refresh = not cached or ev.force or query == "" or last_line ~= line or last_start ~= start
				if needs_refresh then
					last_line, last_start = line, start
					local run = ensure_refresh()
					if run then
						if not cached then
							wait_for_run(run)
						else
							wait_for_run(run, REFRESH_WAIT_MS)
						end
					end
				end
				local entry = cached
				if not entry or #entry.names == 0 then
					return {}
				end
				local matched = mare.text.fuzzy(query, entry.names, LIMIT)
				local items = {}
				for _, name in ipairs(matched) do
					local it = entry.items_by_name[name]
					items[#items + 1] = {
						label = it.label,
						insert = it.insert,
						consume_trailing = it.consume_trailing,
						detail = it.detail,
						style = it.style,
					}
				end
				return items
			end,
		})
	end

	return { register = register }
end
