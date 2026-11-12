---@meta _
-- LuaLS definitions: the copy, update-check, changes and pkg services (split out of the former types/mare/services.lua; entry: types/mare.lua)

---@class CopyService
--- The built-in `copy` plugin's service (SPEC §6.5.2), replaceable as a whole.
local CopyService = {}
--- Copy the Nth-last response (default 1): a code-block picker when it has code blocks.
---@async
---@param n? integer
function CopyService:last(n) end
--- Copy text, reporting the clipboard path used; emits `copy/done`.
---@async
---@param text string
---@param target? string what was copied, for the notice
---@return {ok: boolean, method?: string, verified?: boolean, bytes: integer, error?: string}
function CopyService:text(text, target) end
--- Write text to mare-copy-<time>.<ext> in the working directory; returns the path.
---@param text string
---@param lang? string
---@return string|nil
function CopyService:write(text, lang) end
--- Markdown source of the Nth-last response (1 = last), or nil.
---@param n? integer
---@return string|nil
function CopyService:response(n) end
--- Fenced code blocks of a Markdown text, in order.
---@param md string
---@return {lang: string, code: string, first: string}[]
function CopyService:blocks(md) end
--- Re-pad every GFM table so its columns line up (keeps alignment markers).
---@param md string
---@return string
function CopyService:align_tables(md) end
-- events: copy/request {text, kind?, from?} (asks the copy plugin to copy text: Ctrl+T `y`, /tree
-- `y`), copy/done {method = "native"|"tmux"|"osc52"|"wsl"|"file", bytes, target, ok, verified}

--- `update-check` service (builtin plugin): one request to GitHub releases, none when disabled.
---@class UpdateCheckService
local UpdateCheckService = {}
---@return {latest: string, current: string, newer: boolean}|nil, string|nil reason
function UpdateCheckService.check() end

---@class ChangesService
local ChangesService = {}
---@return {turn: string, label: string, shell: boolean, files: table[]}[]
function ChangesService:turns() end
---@param turn string
---@param opts? {force?: boolean}
function ChangesService:rewind(turn, opts) end

---@class PkgService
local PkgService = {}
--- Show NEWS.md sections for mare / enabled extras whose version changed since last seen.
---@return string[] titles shown
function PkgService:news() end
