-- The durable inbox uses complete identified entries; earlier text-only logs are unsupported.
return function(q)
	assert(type(q) == "table", "invalid session queue")
	local seen = {}
	for _, target in ipairs({ "steer", "follow" }) do
		local entries = q[target]
		if entries ~= nil then
			assert(type(entries) == "table", "invalid session queue")
			local count = 0
			for key, e in pairs(entries) do
				count = count + 1
				assert(
					type(key) == "number" and key % 1 == 0 and key >= 1 and key <= #entries,
					"invalid session queue array"
				)
				assert(
					type(e) == "table" and type(e.id) == "string" and e.id ~= "" and type(e.text) == "string",
					"invalid session queue entry"
				)
				assert(not seen[e.id], "duplicate session queue identity")
				seen[e.id] = true
				assert(e.images == nil or type(e.images) == "table", "invalid session queue images")
			end
			assert(count == #entries, "invalid session queue array")
		end
	end
	return true
end
