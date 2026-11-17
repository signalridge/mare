-- message: custom message types (validate + render), delivery-aware append that enters model
-- context while respecting display=true/false, distinct from display-only session entries.
return {
	name = "message",
	-- a native Cordis plugin (CK-3): `task` gives ctx:spawn
	cordis = true,
	inject = { "agent", "task" },
	provide = { "message" },
	apply = function(ctx)
		local stacks = {} -- custom_type -> list of spec entries

		local function normalize_spec(spec)
			if type(spec) == "function" then
				return { compact = spec, expanded = spec, render = spec }
			end
			assert(type(spec) == "table", "message type spec must be a table or render function")
			local validate = spec.validate
			if validate ~= nil then
				assert(type(validate) == "function", "message type validate must be a function")
			end
			local render = spec.render
			local compact = spec.compact or render
			local expanded = spec.expanded or render or compact
			for k, fn in pairs({ render = render, compact = compact, expanded = expanded }) do
				if fn ~= nil then
					assert(type(fn) == "function", ("message type %s must be a function"):format(k))
				end
			end
			return {
				validate = validate,
				render = render or compact,
				compact = compact,
				expanded = expanded,
			}
		end

		local function normalize_blocks(content)
			if type(content) == "string" then
				return mare.json.array({ { type = "text", text = content } })
			end
			assert(type(content) == "table", "custom message content must be a string or content block array")
			local out, count = {}, 0
			for k in pairs(content) do
				count = count + 1
				assert(
					type(k) == "number" and k % 1 == 0 and k >= 1 and k <= #content,
					"content blocks must be a dense array"
				)
			end
			assert(count == #content, "content blocks must be a dense array")
			for _, b in ipairs(content) do
				assert(type(b) == "table" and type(b.type) == "string", "invalid content block")
				if b.type == "text" then
					assert(type(b.text) == "string", "text block requires string text")
					out[#out + 1] = { type = "text", text = b.text }
				elseif b.type == "image" then
					assert(type(b.data) == "string" and type(b.mime) == "string", "image block requires data and mime")
					out[#out + 1] = { type = "image", data = b.data, mime = b.mime }
				else
					error("unsupported custom message content block type: " .. tostring(b.type), 0)
				end
			end
			return mare.json.array(out)
		end

		local function normalize_delivery(delivery)
			if delivery == nil then
				return {}
			end
			if type(delivery) == "string" then
				delivery = { deliver_as = delivery }
			end
			assert(type(delivery) == "table", "delivery options must be a table or string")
			local as_kind = delivery.deliver_as or delivery.deliverAs
			if as_kind ~= nil then
				assert(
					as_kind == "steer" or as_kind == "follow_up" or as_kind == "next_turn",
					"invalid deliver_as: " .. tostring(as_kind)
				)
			end
			local trigger = delivery.trigger_turn
			if trigger == nil then
				trigger = delivery.triggerTurn
			end
			assert(trigger == nil or type(trigger) == "boolean", "trigger_turn must be a boolean")
			return {
				deliver_as = as_kind,
				trigger_turn = trigger == true,
				wait = delivery.wait == true,
			}
		end

		local function summary_text(msg)
			local parts = {}
			for _, b in ipairs(msg.content or {}) do
				if b.type == "text" then
					parts[#parts + 1] = b.text
				elseif b.type == "image" then
					parts[#parts + 1] = "[image]"
				end
			end
			local body = table.concat(parts, " ")
			return ("[%s] %s"):format(msg.custom_type, body)
		end

		local service = {}

		function service.register_type(_, caller, custom_type, spec)
			assert(
				type(custom_type) == "string" and custom_type ~= "",
				"custom message type must be a non-empty string"
			)
			local entry = normalize_spec(spec)
			local st = stacks[custom_type] or {}
			stacks[custom_type] = st
			table.insert(st, entry)
			local removed = false
			local function remove()
				if removed then
					return
				end
				removed = true
				local i = table.find(st, entry)
				if i then
					table.remove(st, i)
				end
				if #st == 0 and stacks[custom_type] == st then
					stacks[custom_type] = nil
				end
			end
			-- withdrawn with the registering plugin's fiber (SPEC 3.2, CK-3)
			caller:effect(function()
				return remove
			end, "message type " .. custom_type)
			return remove
		end

		function service.unregister_type(_, _, custom_type)
			local st = stacks[custom_type]
			if not st or #st == 0 then
				return false
			end
			table.remove(st)
			if #st == 0 then
				stacks[custom_type] = nil
			end
			return true
		end

		function service.get_type(_, _, custom_type)
			local st = type(custom_type) == "string" and stacks[custom_type]
			return st and st[#st] or nil
		end

		function service.types(_, _)
			local keys = {}
			for k in pairs(stacks) do
				keys[#keys + 1] = k
			end
			table.sort(keys)
			local out = mare.json.array()
			for _, k in ipairs(keys) do
				local spec = stacks[k][#stacks[k]]
				out[#out + 1] = {
					type = k,
					has_validate = spec.validate ~= nil,
					has_render = spec.compact ~= nil or spec.expanded ~= nil,
				}
			end
			return out
		end

		function service.append(_, _, msg, delivery)
			assert(type(msg) == "table", "custom message must be a table")
			local custom_type = msg.type or msg.custom_type
			assert(
				type(custom_type) == "string" and custom_type ~= "",
				"custom message type must be a non-empty string"
			)
			assert(msg.display == nil or type(msg.display) == "boolean", "custom message display must be a boolean")
			local d = normalize_delivery(delivery)

			local st = stacks[custom_type]
			local spec = st and st[#st] or nil
			if spec and spec.validate then
				local ok, valid, reason = pcall(spec.validate, msg)
				if not ok then
					error("custom message validation failed: " .. tostring(valid), 0)
				end
				if valid == false or (valid == nil and reason ~= nil) then
					require("mare_lib").fail(
						"invalid_arguments",
						tostring(reason or ("invalid custom message for type " .. custom_type))
					)
				end
			end

			local canonical = {
				role = "custom",
				custom_type = custom_type,
				content = normalize_blocks(msg.content),
				display = msg.display ~= false,
				details = msg.details,
				timestamp = msg.timestamp or mare.task.now(),
			}

			if d.deliver_as == "next_turn" then
				ctx.agent:queue_custom(canonical, "next_turn")
				return { ok = true, status = "queued", message = canonical }
			end

			if ctx.agent:busy() then
				if d.deliver_as == "steer" or (d.deliver_as ~= "follow_up" and d.trigger_turn) then
					ctx.agent:steer(summary_text(canonical), { custom_message = canonical })
					return { ok = true, status = "queued", message = canonical }
				elseif d.deliver_as == "follow_up" then
					ctx.agent:follow_up(summary_text(canonical), { custom_message = canonical })
					return { ok = true, status = "queued", message = canonical }
				else
					ctx.agent:queue_custom(canonical, "pending")
					return { ok = true, status = "deferred", message = canonical }
				end
			end

			local saved, err = ctx.agent:append(canonical)
			if not saved then
				error(tostring(err or "failed to append custom message"), 0)
			end
			if d.trigger_turn then
				if d.wait then
					local res = ctx.agent:continue()
					return { ok = true, status = "triggered", message = canonical, result = res }
				end
				ctx:spawn(function()
					ctx.agent:continue()
				end)
				return { ok = true, status = "triggered", message = canonical }
			end
			return { ok = true, status = "appended", message = canonical }
		end

		-- a mare.Service (SPEC 3.2, CK-3): `caller` in a method is the calling plugin's ctx
		require("mare_lib").service(ctx, "message", service)
	end,
}
