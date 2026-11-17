-- Asynchronous script cells. Results are consumed once, with an output cursor per cell.
return function(ctx, run)
	local cells = {}
	local function integer(value, default, max)
		value = value == nil and default or value
		assert(math.type(value) == "integer" and value >= 0 and value <= max, "invalid cell wait/output budget")
		return value
	end
	local function snapshot(cell, options)
		local content = mare.json.array()
		local bytes = integer(options.max_output_tokens, 10000, 1000000) * 4
		local error_index = (
			cell.done
			and type(cell.result) == "table"
			and type(cell.result.error) == "string"
			and cell.result.error ~= ""
			and #cell.items > cell.cursor
		)
				and #cell.items
			or nil
		local error_reserve = error_index
				and type(cell.items[error_index].text) == "string"
				and math.min(#cell.items[error_index].text, math.floor(bytes / 2))
			or 0
		local body_budget = math.max(0, bytes - error_reserve)
		for index = cell.cursor + 1, #cell.items do
			local block = table.copy(cell.items[index])
			if block.type == "text" then
				local limit = index == error_index and (body_budget + error_reserve) or body_budget
				if #block.text > limit then
					block.text =
						mare.text.truncate(block.text, { max_bytes = limit, max_lines = 1000000, keep = "middle" })
					block.text = block.text .. "\n[script output truncated to this call's budget]"
				end
				if index < (error_index or (#cell.items + 1)) then
					body_budget = math.max(0, body_budget - #block.text)
				end
			end
			content[#content + 1] = block
		end
		cell.cursor = #cell.items
		local status = cell.done
				and (cell.result.cancelled and "terminated" or cell.result.is_error and "failed" or "completed")
			or "running"
		local function clone_json(value)
			return mare.json.decode_lossless(mare.json.encode_strict(value))
		end
		local result = {
			cell_id = cell.id,
			status = status,
			content = clone_json(content),
			result = clone_json(cell.done and cell.result.result or mare.json.null),
			is_error = cell.done and cell.result.is_error or false,
			cancelled = cell.done and cell.result.cancelled or false,
			error = cell.done and cell.result.error or nil,
			stop_unconfirmed = cell.done and cell.result.stop_unconfirmed or nil,
		}
		if cell.done then
			cells[cell.id] = nil
		end
		return result
	end
	local function wait(id, options, owner)
		options = options or {}
		local cell = cells[id]
		if not cell or (owner and cell.owner ~= owner) then
			return {
				cell_id = id,
				status = "missing",
				content = mare.json.array(),
				is_error = true,
				error = "Script cell does not exist or was already consumed",
				cancelled = false,
			}
		end
		if options.terminate then
			cell.cancel:cancel()
		end
		local deadline = mare.task.clock() + integer(options.yield_time_ms, 10000, 600000)
		if options.terminate then
			deadline = mare.task.clock() + 5000
		end
		while not cell.done and not cell.notified and mare.task.clock() < deadline do
			if options.cancel and options.cancel:is_cancelled() then
				return {
					cell_id = id,
					status = "running",
					content = mare.json.array(),
					is_error = true,
					cancelled = true,
					error = "Wait cancelled; script still running",
				}
			end
			mare.task.sleep(5)
		end
		cell.notified = false
		if options.terminate and not cell.done then
			return {
				cell_id = id,
				status = "running",
				content = mare.json.array(),
				is_error = true,
				cancelled = true,
				stop_unconfirmed = true,
				error = "Script stop is unconfirmed",
			}
		end
		return snapshot(cell, options)
	end
	local function start(code, options, caller)
		options = table.copy(options or {})
		options.yield_time_ms = integer(options.yield_time_ms, 10000, 600000)
		options.max_output_tokens = integer(options.max_output_tokens, 10000, 1000000)
		local count = 0
		for _ in pairs(cells) do
			count = count + 1
		end
		assert(count < 32, "script cell limit reached; consume or terminate an existing cell")
		local id = options.id or mare.crypto.uuid()
		assert(type(id) == "string" and #id > 0 and #id <= 256 and not cells[id], "invalid or duplicate script cell id")
		local token = options.cancel and options.cancel:child() or mare.task.token()
		local initial_done = false
		local wait_cancel = options.wait_cancel
		local watcher
		if wait_cancel then
			watcher = mare.task.spawn(function()
				wait_cancel:wait()
				token:cancel()
			end)
		end
		local initial_guard <close> = setmetatable({}, {
			__close = function()
				if watcher then
					watcher:abort()
				end
				if not initial_done then
					token:cancel()
					cells[id] = nil
				end
			end,
		})
		local cell = {
			owner = require("mare_lib").caller_id(caller) or require("mare_lib").caller_id(ctx),
			id = id,
			cancel = token,
			items = {},
			cursor = 0,
			done = false,
			notified = false,
		}
		cells[id] = cell
		options.id = id
		options.cancel = token
		local channel, channel_error
		if require("mare_lib").callable(ctx.tools.output_channel) then
			channel, channel_error = ctx.tools:output_channel()
		else
			channel_error = "active_output_unavailable"
		end
		cell.output_channel = channel
		options.output_channel = channel
		options.on_output = function(block)
			cell.items[#cell.items + 1] = table.copy(block)
		end
		options.on_yield = function()
			cell.notified = true
		end
		options.on_notify = function(block)
			if not channel then
				error("notify unavailable: " .. tostring(channel_error), 0)
			end
			-- Release the original waiter so its real initial result can commit first.
			cell.notified = true
			while true do
				local receipt = ctx.tools:send_output(channel, mare.json.array({ block }), { cancel = token })
				if receipt.status == "accepted" then
					return
				end
				if receipt.error ~= "initial_result_pending" or token:is_cancelled() then
					error("notify rejected: " .. tostring(receipt.error), 0)
				end
				mare.task.sleep(1, token)
			end
		end
		cell.task = ctx:spawn(function()
			local ok, result = pcall(run, nil, caller, code, options)
			if not ok then
				result = { output = "", is_error = true, error = tostring(result), cancelled = token:is_cancelled() }
			end
			-- Final retention may be shorter than admitted streaming output. Keep
			-- already consumed entries, replace only the undelivered suffix.
			if result.output_items then
				for i = #cell.items, cell.cursor + 1, -1 do
					cell.items[i] = nil
				end
				for i = cell.cursor + 1, #result.output_items do
					cell.items[#cell.items + 1] = table.copy(result.output_items[i])
				end
			end
			if channel then
				channel:close()
			end
			cell.result = result
			cell.done = true
			if result.error then
				cell.items[#cell.items + 1] = { type = "text", text = result.error }
			end
		end)
		local waiting = table.copy(options)
		waiting.cancel = wait_cancel or options.cancel
		local result = wait(id, waiting, require("mare_lib").caller_id(caller) or require("mare_lib").caller_id(ctx))
		initial_done = not (wait_cancel and wait_cancel:is_cancelled())
		return result
	end
	local function list(owner)
		local out = mare.json.array()
		for id, cell in pairs(cells) do
			if not owner or cell.owner == owner then
				out[#out + 1] = { id = id, status = cell.done and "completed" or "running" }
			end
		end
		table.sort(out, function(a, b)
			return a.id < b.id
		end)
		return out
	end
	local function clear(owner)
		for id, cell in pairs(cells) do
			if not owner or cell.owner == owner then
				if cell.output_channel then
					cell.output_channel:close()
				end
				cell.cancel:cancel()
				cells[id] = nil
			end
		end
	end
	ctx:on("session/changed", function()
		clear()
	end)
	ctx:effect(function()
		return function()
			clear()
		end
	end, "cleanup")
	return { start = start, wait = wait, list = list, clear = clear }
end
