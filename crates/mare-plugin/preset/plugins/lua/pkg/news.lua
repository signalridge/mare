-- pkg.news: upgrade news extraction, tracking and display;
-- part of the `pkg` plugin (plugins/pkg.lua).
local M = {}

local function section(text, version)
	if not text then
		return nil
	end
	local out, on = {}, false
	for line in (text .. "\n"):gmatch("(.-)\n") do
		local v = line:match("^##%s+v?([%w%.%-]+)")
		if v then
			if on then
				break
			end
			on = (v == version)
		elseif on then
			out[#out + 1] = line
		end
	end
	local s = table.concat(out, "\n"):gsub("^%s+", ""):gsub("%s+$", "")
	return s ~= "" and s or nil
end

function M.lines(title, body)
	if mare.ui and mare.ui.transform_markdown then
		body = mare.ui.transform_markdown(body, {
			message_type = "changelog",
			is_streaming = false,
			available_width = mare.ui.width and mare.ui.width() or 80,
		})
	end
	local lines = { ui.Line({ ui.Span("◆ " .. title):hl("MareAccent") }) }
	for l in (body .. "\n"):gmatch("(.-)\n") do
		lines[#lines + 1] = ui.Line({ ui.Span("  " .. l) })
	end
	return lines
end

local function show_news(title, body)
	mare.ui.print(ui.Lines(M.lines(title, body)))
end

--- news() -> titles shown: NEWS.md sections for mare and enabled extras whose version
--- changed since last seen; a fresh install only records the versions
function M.news()
	local news_path = mare.paths.state .. "/news.json"
	local shown = {}
	local raw = mare.fs.read(news_path)
	local first = raw == nil
	local ok, seen = pcall(mare.json.decode, raw or "{}")
	seen = (ok and type(seen) == "table") and seen or {}
	seen.version = 1
	seen.seen = seen.seen or {}
	local changed = false
	local function check(key, version, text, title)
		if not version or seen.seen[key] == version then
			return
		end
		if not first and seen.seen[key] ~= nil then
			local body = section(text, version)
			if body then
				show_news(title .. " " .. version, body)
				shown[#shown + 1] = title .. " " .. version
			end
		end
		seen.seen[key] = version
		changed = true
	end
	check("mare", mare.version, mare.pkg.mare_news(), "What's new in mare")
	local eok, list = pcall(mare.pkg.extras)
	for _, e in ipairs(eok and list or {}) do
		if e.enabled and e.news then
			check("extra:" .. e.name, e.version, mare.fs.read(e.news), "What's new in " .. e.name)
		end
	end
	if changed then
		pcall(mare.fs.write, news_path, mare.json.encode(seen), { mode = 384 })
	end
	return shown
end

--- all_news() -> { {title, body} }: the current versions' sections again (`/news`, LazyVim
--- `util/news.lua`), whether seen or not
function M.all_news()
	local out = {}
	local body = section(mare.pkg.mare_news(), mare.version)
	if body then
		out[#out + 1] = { title = "What's new in mare " .. mare.version, body = body }
	end
	local eok, list = pcall(mare.pkg.extras)
	for _, e in ipairs(eok and list or {}) do
		if e.enabled and e.news and e.version then
			local b = section(mare.fs.read(e.news), e.version)
			if b then
				out[#out + 1] = { title = "What's new in " .. e.name .. " " .. e.version, body = b }
			end
		end
	end
	return out
end

return M
