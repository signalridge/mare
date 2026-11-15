-- pkg.watch: config/extras change detection notices;
-- part of the `pkg` plugin (plugins/pkg.lua).
local M = {}

local function stamp(path)
	local st = mare.fs.stat(path)
	return st and (tostring(st.mtime) .. ":" .. tostring(st.size)) or "missing"
end

local function content(path)
	local ok, text = pcall(mare.fs.read, path)
	return ok and text or false
end

function M.setup(ctx, cfg)
	if mare.mode ~= "tui" or (cfg.watch_ms or 0) <= 0 then
		return
	end
	-- path → { stamp = mtime:size, text = content }; the stat is the cheap check, the
	-- content decides (a save without edits or a `touch` is not a change)
	local seen = {}
	for _, p in ipairs(mare.pkg.watched()) do
		seen[p] = { stamp = stamp(p), text = content(p) }
	end
	ctx:every(cfg.watch_ms, function()
		-- watched() follows the config: modules the last evaluation required
		for _, p in ipairs(mare.pkg.watched()) do
			local now = stamp(p)
			local old = seen[p]
			if old == nil then
				seen[p] = { stamp = now, text = content(p) }
			elseif old.stamp ~= now then
				local text = content(p)
				if text ~= old.text then
					local name = p:match("[^/\\]+$") or p
					ui.notify(("%s changed — /reload applies it"):format(name))
				end
				seen[p] = { stamp = now, text = text }
			end
		end
	end)
end

return M
