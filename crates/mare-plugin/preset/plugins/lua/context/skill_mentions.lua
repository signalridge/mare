-- context.skill_mentions: `$name` anywhere in a user message attaches that skill's instructions,
-- as `/skill:<name>` does at the start; part of the `context` plugin (plugins/context.lua).
-- A mention is `$` at the start of the text or after whitespace, followed by the longest run of
-- letters, digits, `_` and `-`; only an enabled skill of exactly that name expands, anything else
-- stays as written. Each skill is attached once, in first-mention order, after the user's words.
-- context.lua registers the input/transform listener and loads this module on the first message.
return function(D)
	--- the distinct mentioned names of `text`, in first-occurrence order; the text of `<skill>`
	--- blocks (a /skill: body) is not scanned, so a skill never pulls in another, and a skill
	--- already attached there is not attached again
	local function mentions(text)
		local attached = {}
		for attrs in string.gmatch(text, "<skill ([^>]*)>") do
			local name = string.match(attrs, 'name="([^"]*)"')
			if name then
				attached[name] = true
			end
		end
		local outside = string.gsub(text, "<skill [^>]*>.-</skill>", " ")
		local out, seen = {}, {}
		for name in string.gmatch(" " .. outside, "%s%$([%w_%-]+)") do
			if not seen[name] and not attached[name] then
				seen[name] = true
				out[#out + 1] = name
			end
		end
		return out
	end

	local function transform(msg)
		-- a peer's or untrusted message never pulls local skill bodies into the prompt
		if msg.source == "peer" or msg.source == "untrusted" or (msg.source ~= nil and not D.svc.permissions) then
			return msg
		end
		-- local skills are dropped in remote-bound sessions
		if D.is_remote_bound and D.is_remote_bound() then
			return msg
		end
		local first = type(msg.content) == "table" and msg.content[1] or nil
		local text = type(first) == "table" and type(first.text) == "string" and first.text or ""
		-- no `$` token: the skill list is not read
		local names = string.find(text, "$", 1, true) and mentions(text) or {}
		if #names == 0 then
			return msg
		end
		-- a skill list or file that can't be read leaves the words as written, never the message unsent
		local ok, skills = pcall(D.skills.enabled_skills)
		if not ok then
			mare.log("warn", "context: reading the skills for $ mentions failed: " .. tostring(skills))
			return msg
		end
		local by_name = {}
		for _, sk in ipairs(skills) do
			by_name[sk.name] = sk
		end
		local blocks = {}
		for _, name in ipairs(names) do
			local sk = by_name[name]
			if sk then
				local okr, block = pcall(require("context.skill_block").read, sk.name, sk.path)
				if okr and block then
					blocks[#blocks + 1] = block
				else
					mare.log(
						"warn",
						("context: skill %s could not be read for a mention: %s"):format(sk.path, tostring(block))
					)
				end
			end
		end
		if #blocks > 0 then
			table.insert(msg.content, { type = "text", text = table.concat(blocks, "\n\n") })
		end
		return msg
	end

	return { transform = transform }
end
