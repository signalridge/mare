---@meta _
-- LuaLS definitions: session store, runtime state, crash marks and reload-surviving globals (entry: types/mare.lua)

--- Requests that crash mare (SPEC §3.6 part four; core, survives restarts, bounded to 64 entries —
--- only ended entries are evicted, never a request still recovering).
---@class mare.crash
mare.crash = {}
--- Durably mark a request in flight (persisted before it returns); a mark a dead process left
--- counts as one crash. The fingerprint is the stable request id (`llm` uses `"req:" .. id`).
---@async
---@param fingerprint string
---@return integer crashes so far
function mare.crash.begin(fingerprint) end
--- The attempt ended normally: the entry ends (kept, evictable) and its count is cleared.
---@async
---@param fingerprint string
function mare.crash.finish(fingerprint) end
--- The request was refused, not sent (crash limit): the entry ends (evictable) but keeps its
--- count, so the same request stays refused and the refusal is not counted as another crash.
---@async
---@param fingerprint string
function mare.crash.release(fingerprint) end

--- mare's runtime state (`<state>/state.json`): locked, atomic read-modify-write; a corrupt file
--- is backed up to `state.json.bak` and never overwritten (the write fails instead).
---@class mare.state
mare.state = {}
--- The whole state (`{}` when missing); nil + error when the file is corrupt.
---@return table|nil state, string|nil err
function mare.state.read() end
--- `fn(state)` edits the table in place or returns a replacement; must not yield.
---@param fn fun(state: table): table|nil
---@return table
function mare.state.update(fn) end
--- Set (nil removes) one key.
---@param key string
---@param value any
function mare.state.set(key, value) end

---@async
---@class mare.store
mare.store = {}
---@type string
mare.store.root = ""
--- Open a session for writing (SPEC §3.6): a non-blocking flock on `<path>.lock` (re-checked
--- against the inode at that path) first, then strict validation of the current format — all
--- under the lock. Unsupported versions are refused unchanged. Fails with "session locked by
--- another process", "session is already open in this process" (a second open here is refused
--- until the first handle is closed) or "session file is corrupt" (file untouched). A torn final
--- entry is cut before the first append. With a resume checkpoint in the session index (length
--- + mtime), only the part after it is validated when it still holds — an optimization that
--- assumes only mare appends; `mare doctor` parses every session in full. Appends are plain
--- writes; `sync = true` (semantic boundaries) fsyncs, and a failed write or fsync truncates back
--- to before it. `append_batch` writes several entries at once; `checkpoint()` records a
--- checkpoint (also done on close); `close()` invalidates the handle immediately. An active
--- snapshot read retains the session lock until that read and any deferred cleanup finish.
--- `existing = true` (resume): a missing file fails with "session file not found" and nothing
--- is created — a stale path never becomes a new, headerless session.
--- The first ordinary handle becomes the active journal; after opening another ordinary handle,
--- `activate()` selects it when the session switches. Switching or closing the active journal
--- discards its pending acknowledgements; with ordinary handles open but none active, the gate
--- refuses calls. Open unrelated/child transcripts with `auxiliary = true`: they neither activate
--- nor gate execution and cannot acknowledge a call. On the active journal, `append(entry,
--- { ack = call_id })` (also supported by `append_batch`) requires a matching entry with
--- `type = "tool_state"`, `state = "started"`, and `call_id = call_id`; it implies `sync`.
--- The host admits that call into `mare.exec.run` once after the write and fsync succeed.
---@param path string
--- `defer_activation = true` opens an ordinary journal without activating it, even when it is the first.
--- `create_new = true` refuses an existing path and creates atomically.
---@param opts? {existing?: boolean, create_new?: boolean, auxiliary?: boolean, defer_activation?: boolean}
---@return {append: fun(self, entry: table, opts?: {sync?: boolean, ack?: string}), append_batch: fun(self, entries: table[], opts?: {sync?: boolean, ack?: string}), activate: fun(self), flush: fun(self): boolean, close: fun(self), path: fun(self): string, matches_path: fun(self, path: string): boolean, checkpoint: async fun(self): boolean, stats: fun(self): {scanned_from: integer, checkpoint_mismatch: boolean, torn_bytes: integer}}
function mare.store.open(path, opts) end
--- Read all entries, lock-free, up to the end as of the call; an unterminated final entry
--- (still being written, or torn) never counts. Strict: any other unparseable line is an error
--- ("session file is corrupt"). `lenient = true` (read-only views of a damaged file)
--- skips bad lines and returns how many. Never migrates or rewrites the file. The file is
--- stat'ed (inode, length, mtime) before and after; if it changed it is read once more —
--- `stable = false` means it still changed, so the result may be incomplete.
---@async
---@param path string
---@param opts? {lenient?: boolean}
---@return table[] entries, integer skipped, integer intact, boolean stable
function mare.store.read(path, opts) end
---@async
---@param dir string
---@return {path: string, header?: table, mtime: number, size: integer}[]
---@return string[] unsupported_paths
function mare.store.list(dir) end
--- Every file of a session: the session file, its lock file, migration backup, attachments,
--- snapshot journal and sub-agent sessions (`<dir>/agents/<run>/` naming it as parent).
---@param path string
---@return string[]
function mare.store.files(path) end
--- Delete a session and everything in `files(path)` under its lock: refused ("session locked
--- by another process" / "already open in this process") while it is open. The index is the
--- caller's: `index_append({id = id, path = path, deleted = true})` (never rebuild it).
---@async
---@param path string
---@return boolean ok, string? err
function mare.store.delete(path) end
---@param cwd string
---@return string
function mare.store.dir(cwd) end
--- Reverse read back to the latest compaction (and the message it keeps from). Strict and
--- read-only like `read`.
---@async
---@param path string
---@return {entries: table[], partial: boolean, stable: boolean, header?: table}
function mare.store.read_from_compaction(path) end
---@async
---@param path string
---@param n integer
---@return table[] last n entries
function mare.store.read_tail(path, n) end
--- A row of the session index (`<sessions dir>/index.sqlite`, SPEC §6.7): metadata derived
--- from the session file, which stays the only source of truth (the index can be rebuilt).
---@class mare.store.IndexRow
---@field id string
---@field path string
---@field kind "main"|"fork"|"agent"
---@field cwd string
---@field project_root? string nearest ancestor of `cwd` holding `.git`
---@field parent_session? string the fork origin / the sub-agent's owner
---@field run_id? string sub-agent run
---@field title? string the last `name` entry (a sub-agent: its label)
---@field preview? string the first own prompt
---@field last_input? string the latest own prompt
---@field labels? string[] the session tree's labels
---@field archived boolean
---@field archived_at? number ms
---@field model? string
---@field provider? string
---@field git_branch? string
---@field created number ms
---@field updated number last message, ms
---@field seq integer activity order (higher = more recent)
---@field messages integer
---@field tokens_in integer
---@field tokens_out integer
--- After appending to a session file, bring its index row up to date with the file: every
--- field is derived from the file (a catch-up parses only what was appended), `cwd` records
--- where a live writer runs. The row moves to the top when it gained messages; a `name`,
--- `label` or `archive` entry changes its column only. `{id, path, deleted = true}`: the
--- session was deleted, drop its row (and its sub-agents'). Multi-process safe.
---@async
---@param entry {path?: string, cwd?: string, id?: string, deleted?: boolean}
---@return mare.store.IndexRow? row
function mare.store.index_append(entry) end
--- Sessions from the index, newest first (by `seq`); built from the session files on first
--- use. When the index can't be opened the session files are scanned instead (slower, logged).
--- `scope`: "all" (default), "cwd" (`cwd`, default `mare.cwd`), "project" (the same
--- `project_root`); `archived`: false (default), true, "any"; `kind`: "session" (default: main
--- sessions and forks), "main", "fork", "agent", "any"; `nonempty`: only sessions with messages;
--- `id`, `id_prefix`, `parent`: exact filters; `limit`, `offset`: one page. Returns the page and
--- how many rows match in all.
---@async
---@param opts? {scope?: "all"|"cwd"|"project", cwd?: string, archived?: boolean|"any", kind?: "session"|"main"|"fork"|"agent"|"any", nonempty?: boolean, id?: string, id_prefix?: string, parent?: string, limit?: integer, offset?: integer}
---@return mare.store.IndexRow[] rows
---@return integer total
---@return string[] unsupported_paths
function mare.store.index_read(opts) end
---@param paths string[]
---@return string[] paths not warned earlier in this process
function mare.store.index_warn_unsupported(paths) end
--- Make the index agree with the session files: unchanged files are only stat'ed, changed ones
--- caught up, unknown ones added, rows of deleted files dropped (the session plugin runs it in
--- the background at startup).
---@async
---@return {files: integer, updated: integer, removed: integer, failed: integer, pending: integer, unsupported: string[]}
function mare.store.index_reconcile() end
--- Re-derive every row from the session files in one transaction (order and resume
--- checkpoints kept). Returns the row count.
---@async
---@return integer count
function mare.store.index_rebuild() end
--- Why the index had to be rebuilt in this process (a damaged file or a schema version
--- change), once; nil when it wasn't or the reason was handed out.
---@return string? reason
function mare.store.index_notice() end
---@async
---@param path string
---@param query string
---@return boolean
function mare.store.file_contains(path, query) end

--- State that survives `/reload` and is gone when mare exits (SPEC §3.6 part five; WezTerm
--- `wezterm.GLOBAL`, Neovim `vim.g`). Strings, numbers, booleans and tables only; reads return
--- copies; no lock — key by plugin name (`mare.g["my-plugin"]`).
---@type table<string, any>
mare.g = {}
