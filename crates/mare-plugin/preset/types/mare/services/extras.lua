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
function UpdateCheckService:check() end

---@class ChangesService
local ChangesService = {}
---@class mare.ChangeFile
---@field path string
---@field before? string|false backup hash before this turn
---@field after? string|false backup hash after this turn
---@field missing? boolean the backup was trimmed
---@field old? string content before this turn (diffs only)
---@field new? string content after this turn (diffs only)
---@field adds? integer added lines (diffs only)
---@field dels? integer removed lines (diffs only)
---@class mare.ChangeTurn
---@field turn string
---@field label string
---@field shell boolean
---@field files mare.ChangeFile[]
---@return mare.ChangeTurn[]
function ChangesService:turns() end
--- Each turn's own before/after content, oldest first. Missing backups omit content and
--- counts. The final change for a file uses its current on-disk content.
---@return mare.ChangeTurn[]
function ChangesService:diffs() end
---@param turn string
---@param opts? {force?: boolean}
function ChangesService:rewind(turn, opts) end

---@class PkgService
local PkgService = {}
--- Show NEWS.md sections for mare / enabled extras whose version changed since last seen.
---@return string[] titles shown
function PkgService:news() end
--- Offer the optional extras, install selected packages, and return the outcome; nil when the offer
--- is not due (answered already, or an extras.json shows extras were chosen: recorded as chosen).
---@async
---@return {result: "chosen"|"skipped"|"unavailable", enabled: string[], refused: {name: string, reason: string}[], failed: string[], synced: boolean}|nil
function PkgService:choose_extras() end

---@class ImagesService
local ImagesService = {}
---@param content table[]
function ImagesService:show(content) end

---@class ReviewService
local ReviewService = {}
---@async
---@param target? table
---@return table|nil, string|nil
function ReviewService:run(target) end
---@async
---@param only? string
function ReviewService:viewer(only) end

--- The error a caller of a contract method catches (SPEC 5.8.1): `code` is a core code
--- (`invalid_arguments`, `denied`, `timed_out`, `internal`, ...) or a declared `<service>.<name>`;
--- `data` is that code's additional data. A provider raises such a table (or returns `nil, it`);
--- anything else reaches callers as `internal` with a bounded message. Prints as `code: message`.
---@class mare.Error
---@field code string
---@field message string
---@field data? any

--- A mare.Error value to raise with `error(value, 0)`: a core code or one the service declares
--- (`<service>.<name>`), with data its declaration describes. It keeps its fields through
--- service proxies and mare.exec.run.
---@param code string
---@param message string
---@param data? any
---@return mare.Error
function mare.error(code, message, data) end

--- One table per name for the life of the Lua VM, the same for every plugin and kept across
--- plugin reloads and provider replacement: state the providers of one contract share (the
--- session holds: `mare.shared("session.holds")`).
---@param name string
---@return table
function mare.shared(name) end
