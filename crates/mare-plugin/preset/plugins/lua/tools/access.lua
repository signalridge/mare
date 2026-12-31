-- One evaluation and canonicalization path for tool-declared file access.
return function(D)
	local mare_lib = require("mare_lib")
	local clone = D.results.clone
	local evaluating = false
	local OPS = { read = true, write = true, create = true, delete = true }
	local FIELDS = { kind = true, op = true, path = true, recursive = true }
	local function evaluate(def, args, cwd, target)
		if def.access == nil then
			return { state = "unknown" }
		end
		local is_remote = target ~= nil and not target:is_local()
		assert(type(def.access) == "function", "invalid access declaration")
		assert(not evaluating, "access declaration re-entered")
		local copied = clone(args)
		local original = mare.json.encode_strict(copied)
		evaluating = true
		local _guard <close> = require("mare_lib").guard(function()
			evaluating = false
		end)
		local co = coroutine.create(def.access)
		local ok, value = coroutine.resume(co, copied, { cwd = cwd })
		if not ok then
			mare.log("debug", ("access declaration failed: %s"):format(tostring(value)))
			local reason = mare_lib.clean_error(value)
			error(reason ~= "" and reason or "access declaration failed", 0)
		end
		if coroutine.status(co) ~= "dead" then
			error("access declaration yielded", 0)
		end
		assert(mare.json.encode_strict(copied) == original, "access declaration changed its arguments")
		assert(type(value) == "table" and not rawequal(value, copied), "access declaration must return a list")
		local dense, count = mare_lib.is_dense_list(value)
		assert(dense, "access must be a dense list")
		mare.json.encode_strict(value) -- enforce the shared JSON budget before path inspection
		local entries, seen, rp_memo = mare.json.array(), {}, {}
		for i = 1, count do
			local item = value[i]
			assert(type(item) == "table", "access entry must be an object")
			for key in pairs(item) do
				assert(FIELDS[key], "unknown access field")
			end
			assert(item.kind == "file" and OPS[item.op], "invalid access kind or operation")
			assert(type(item.path) == "string" and item.path ~= "" and not item.path:find("%z"), "invalid access path")
			assert(not mare.projection.contains(item.path), "access path contains a hidden value")
			assert(type(item.recursive) == "boolean", "access recursive must be boolean")
			local entry
			if is_remote then
				local logical = target.fs.resolve(item.path, cwd)
				local physical = rp_memo[logical]
				if not physical then
					physical = logical
					local real, _, rkind = target.fs.realpath(logical)
					if real then
						physical = real
					elseif rkind == "not_found" then
						local dir, name = logical:match("^(.*)/([^/]+)$")
						if dir and name then
							if dir == "" then
								dir = "/"
							end
							local rdir = rp_memo[dir]
							local dkind
							if not rdir then
								rdir, _, dkind = target.fs.realpath(dir)
								if rdir then
									rp_memo[dir] = rdir
								elseif type(dkind) == "string" and dkind:sub(1, 4) == "ENV_" then
									error("ENV_ERROR:" .. dkind .. ":" .. tostring(target:id()), 0)
								end
							end
							if rdir then
								physical = (rdir == "/" and "" or rdir) .. "/" .. name
							end
						end
					elseif type(rkind) == "string" and rkind:sub(1, 4) == "ENV_" then
						error("ENV_ERROR:" .. rkind .. ":" .. tostring(target:id()), 0)
					end
					rp_memo[logical] = physical
				end
				entry = {
					kind = "file",
					op = item.op,
					path = logical,
					logical = logical,
					physical = physical,
					target = target:id(),
					recursive = item.recursive,
				}
			else
				local path = mare.fs.resolve_path(item.path, cwd)
				entry = {
					kind = "file",
					op = item.op,
					path = path.logical,
					logical = path.logical,
					physical = path.physical,
					identity = path.identity,
					recursive = item.recursive,
				}
			end
			local key = mare.json.encode_strict(entry)
			if not seen[key] then
				entries[#entries + 1], seen[key] = entry, true
			end
		end
		-- Strict JSON encoding enforces the same depth and node budget as other tool data.
		mare.json.encode_strict(entries)
		return { state = "declared", entries = entries }
	end
	return { evaluate = evaluate }
end
