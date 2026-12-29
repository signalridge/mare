-- context.skill_block: the `<skill>` data block a skill's instructions enter a message as, shared
-- by `/skill:<name>` (context/slash.lua) and `$name` mentions (context/skill_mentions.lua); part
-- of the `context` plugin (plugins/context.lua).
local M = {}

--- read(name, path) -> block?: the skill file at `path` as it is now, without its frontmatter,
--- wrapped with the skill's name and location; nil when the file can't be read
function M.read(name, path)
	local text = path and mare.fs.read(path)
	if not text then
		return nil
	end
	local _, body = mare.text.frontmatter(text)
	local dir = string.match(path, "^(.*)/[^/]+$")
	return require("mare_lib").data_block(
		"skill",
		{ name = name, location = path },
		("References are relative to %s.\n\n%s"):format(dir, body)
	)
end

return M
