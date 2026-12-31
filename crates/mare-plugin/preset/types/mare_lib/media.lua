---@meta mare_lib.media
-- Shared inline audio/video constants, MIME tables, and container mismatch checks.

---@class mare_lib.media
---@field MAX_BYTES integer
---@field MAX_BASE64_BYTES integer
---@field VIDEO_MIME table<string, string>
---@field AUDIO_MIME table<string, string>
local M = {}

---@param bytes? number
---@return string
function M.format_size(bytes) end

---@param raw? string
---@return string|nil
function M.normalize_mime(raw) end

---@param raw? string
---@return string|nil
function M.canonical_mime(raw) end

---@param path? string
---@return "audio"|"video"|nil, string|nil, string|nil
function M.classify_ext(path) end

---@param mime? string
---@return string|nil
function M.ext_for_mime(mime) end

---@param s any
---@return boolean
function M.is_sha256_hex(s) end

---@param bytes? string
---@param ext? string
---@return string|nil
function M.header_mismatch(bytes, ext) end

return M
