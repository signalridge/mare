-- message: custom message types (validate + render), delivery-aware append that enters model
-- context while respecting display=true/false, distinct from display-only session entries.
return {
	name = "message",
	-- `task` gives ctx:spawn
	inject = { "agent", "task" },
	provide = { "message" },
	apply = function(ctx)
		local lib = require("mare_lib")
		local stacks = {} -- custom_type -> list of spec entries

		local function wrap_render(fn)
			if fn == nil then
				return nil
			end
			return function(msg, opts)
				local res = fn(msg, opts)
				if type(res) == "table" then
					if res.node ~= nil then
						return res.node
					end
					if next(res) == nil then
						return nil
					end
				end
				return res
			end
		end

		local function normalize_spec(spec)
			if spec == nil then
				spec = {}
			end
			assert(type(spec) == "table", "message type spec must be a table")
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
				render = wrap_render(render or compact),
				compact = wrap_render(compact),
				expanded = wrap_render(expanded),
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
			if type(custom_type) ~= "string" or not custom_type:match("%S") then
				lib.fail("invalid_arguments", "custom message type must be a non-empty string")
			end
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
			return lib.owned(caller, remove, "message type " .. custom_type)
		end

		function service.get_type(_, _, custom_type)
			local st = type(custom_type) == "string" and stacks[custom_type]
			return st and st[#st] or nil
		end

		function service.list_types(_, _)
			local keys = {}
			for k in pairs(stacks) do
				keys[#keys + 1] = k
			end
			table.sort(keys)
			local out = mare.json.array()
			for _, k in ipairs(keys) do
				out[#out + 1] = { type = k }
			end
			return { data = out }
		end

		local function copy_value(v)
			if type(v) ~= "table" then
				return v
			end
			return mare.json.decode(mare.json.encode(v))
		end

		local function validate_message(spec, custom_type, msg)
			if not (spec and spec.validate) then
				return
			end
			local ok, valid, reason = pcall(spec.validate, msg)
			if not ok then
				if type(valid) == "table" and type(valid.code) == "string" then
					error(valid, 0)
				end
				error("custom message validation failed: " .. tostring(valid), 0)
			end
			if type(valid) == "table" and valid.valid ~= nil then
				valid, reason = valid.valid, valid.reason
			end
			if valid == false or (valid == nil and reason ~= nil) then
				lib.fail("invalid_arguments", tostring(reason or ("invalid custom message for type " .. custom_type)))
			end
		end

		function service.append(_, _, opts)
			if type(opts) ~= "table" then
				lib.fail("invalid_arguments", "message.append requires an arguments table")
			end
			local custom_type = opts.type or opts.custom_type
			if type(custom_type) ~= "string" or not custom_type:match("%S") then
				lib.fail("invalid_arguments", "custom message type must be a non-empty string")
			end
			if opts.display ~= nil and type(opts.display) ~= "boolean" then
				lib.fail("invalid_arguments", "custom message display must be a boolean")
			end
			local request_id = opts.request_id
			if request_id ~= nil then
				if type(request_id) ~= "string" or request_id == "" or #request_id > 512 then
					lib.fail("invalid_arguments", "request_id must be a non-empty string up to 512 bytes")
				end
			end
			local d = normalize_delivery(opts.delivery)
			local blocks = normalize_blocks(opts.content)
			local display = opts.display ~= false

			local session = ctx:get("session")
			local claim, identity
			local committed = false
			if request_id and session and session.claim_operation then
				identity = {
					request_id = request_id,
					kind = "message/append",
					fingerprint = mare.crypto.sha256(mare.json.encode({
						type = custom_type,
						content = blocks,
						display = display,
						details = opts.details,
						delivery = d,
					})),
				}
				local err
				claim, err = session:claim_operation(identity, mare.task.token())
				if not claim then
					if tostring(err):find("conflict", 1, true) then
						lib.fail("request_id_conflict", tostring(err))
					end
					lib.fail("cancelled", tostring(err))
				end
				if claim.status == "replayed" then
					local replayed = copy_value((claim.receipt and claim.receipt.result) or {})
					replayed.duplicate = true
					return replayed
				end
			end
			local release_guard <close> = setmetatable({}, {
				__close = function()
					if claim and not committed and session and session.release_operation then
						pcall(session.release_operation, session, claim, "aborted before commit")
					end
				end,
			})

			local st = stacks[custom_type]
			local spec = st and st[#st] or nil
			validate_message(spec, custom_type, {
				type = custom_type,
				content = opts.content,
				display = opts.display,
				details = opts.details,
				timestamp = opts.timestamp,
			})

			local canonical = {
				role = "custom",
				custom_type = custom_type,
				content = blocks,
				display = display,
				details = opts.details,
				timestamp = opts.timestamp or mare.task.now(),
			}

			local res
			if d.deliver_as == "next_turn" then
				ctx.agent:queue_custom(canonical, "next_turn")
				res = { ok = true, status = "queued", message = canonical }
			elseif ctx.agent:busy() then
				if d.deliver_as == "steer" or (d.deliver_as ~= "follow_up" and d.trigger_turn) then
					ctx.agent:steer(summary_text(canonical), { custom_message = canonical })
					res = { ok = true, status = "queued", message = canonical }
				elseif d.deliver_as == "follow_up" then
					ctx.agent:follow_up(summary_text(canonical), { custom_message = canonical })
					res = { ok = true, status = "queued", message = canonical }
				else
					ctx.agent:queue_custom(canonical, "pending")
					res = { ok = true, status = "deferred", message = canonical }
				end
			else
				local saved, err = ctx.agent:append(canonical)
				if not saved then
					error(tostring(err or "failed to append custom message"), 0)
				end
				if d.trigger_turn then
					if d.wait then
						local run_res = ctx.agent:continue()
						res = { ok = true, status = "triggered", message = canonical, result = run_res }
					else
						ctx:spawn(function()
							ctx.agent:continue()
						end)
						res = { ok = true, status = "triggered", message = canonical }
					end
				else
					res = { ok = true, status = "appended", message = canonical }
				end
			end

			if claim and identity and session and session.commit and not (session:info() or {}).readonly then
				local queued = ctx.agent:queued()
				local ok_commit, cerr = session:commit({
					version = 1,
					messages = {},
					inbox = {
						steer = queued.steer or mare.json.array(),
						follow = queued.follow or mare.json.array(),
					},
					operation = {
						request_id = identity.request_id,
						kind = identity.kind,
						fingerprint = identity.fingerprint,
						claim_id = claim.claim_id,
						result = res,
					},
				}, {})
				if not ok_commit then
					error(tostring(cerr or "failed to commit message.append operation receipt"), 0)
				end
			end
			committed = true
			return res
		end

		-- a mare.Service (SPEC 3.2, CK-3): `caller` in a method is the calling plugin's ctx
		lib.service(ctx, "message", service)
	end,
}
