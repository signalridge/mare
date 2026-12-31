-- review.git: git command runner and diff/branch helpers;
-- part of the `review` plugin (plugins/review.lua).
local M = {}

-- diffs in the one format split_files reads, whatever the user's git config says
-- (an external diff tool, mnemonic or no prefixes, color)
local DIFF_OPTS = { "--no-color", "--no-ext-diff", "--src-prefix=a/", "--dst-prefix=b/" }

-- `quotePath=false` leaves non-ASCII names unquoted; split_files still decodes the
-- C-style quoting git keeps for names with quotes, backslashes or control bytes.
local DIFF_CONFIG = { "-c", "core.quotePath=false" }

local function stderr_warnings_only(stderr)
	local saw = false
	for line in (stderr .. "\n"):gmatch("([^\n]*)\n") do
		local trimmed = line:match("^%s*(.-)%s*$")
		if trimmed ~= "" then
			if trimmed:sub(1, 8):lower() ~= "warning:" then
				return false
			end
			saw = true
		end
	end
	return saw
end

function M.run(args, ok_codes, opts)
	if args[1] == "diff" or args[1] == "show" then
		local a2 = {}
		for _, o in ipairs(DIFF_CONFIG) do
			a2[#a2 + 1] = o
		end
		a2[#a2 + 1] = args[1]
		for _, o in ipairs(DIFF_OPTS) do
			a2[#a2 + 1] = o
		end
		for i = 2, #args do
			if args[i] ~= "--no-color" then
				a2[#a2 + 1] = args[i]
			end
		end
		args = a2
	end
	local r = mare.proc.run({
		cmd = "git",
		args = args,
		cwd = opts and opts.cwd or nil,
		env = { LC_ALL = "C", LANGUAGE = "" },
		sandbox = "current",
		max_output = 8 * 1024 * 1024,
		timeout_ms = 10000,
	})
	if r.timed_out then
		return nil, "git command timed out"
	end
	if r.cancelled then
		return nil, "git command cancelled"
	end
	if r.sandbox_failed then
		return nil, r.sandbox_marker or r.sandbox_failed
	end
	if r.sandbox_denied then
		return nil, r.sandbox_marker or ("git blocked by sandbox: " .. tostring(r.sandbox_denied))
	end
	if r.code == nil then
		return nil, (r.stderr ~= "" and r.stderr or ("git terminated by signal " .. tostring(r.signal)))
	end
	if r.code ~= 0 and not (ok_codes and ok_codes[r.code]) then
		local err = r.stderr ~= "" and r.stderr
			or (r.stdout ~= "" and r.stdout or ("git exited with code " .. tostring(r.code)))
		return nil, err
	end
	if r.code ~= 0 and r.stderr ~= "" then
		if not (r.stdout ~= "" and stderr_warnings_only(r.stderr)) then
			return nil, r.stderr
		end
	end
	local dropped = (type(r.dropped) == "number" and r.dropped > 0) and r.dropped or nil
	return r.stdout, nil, { code = r.code, dropped = dropped }
end

function M.repo_root()
	local root, err = M.run({ "rev-parse", "--show-toplevel" })
	if not root then
		return nil, err
	end
	root = root:gsub("[\r\n]+$", "")
	if root == "" then
		return nil, "git rev-parse --show-toplevel returned an empty path"
	end
	return root
end

-- C escapes git's quote_c_style emits; bytes it cannot print verbatim come as `\NNN` octal.
local C_ESCAPES = {
	a = "\a",
	b = "\b",
	f = "\f",
	n = "\n",
	r = "\r",
	t = "\t",
	v = "\v",
	["\\"] = "\\",
	['"'] = '"',
}

--- Decode one C-style quoted path at `i`; returns the path and the index after the closing quote.
local function read_quoted(s, i)
	local out = {}
	i = i + 1
	while i <= #s do
		local c = s:sub(i, i)
		if c == '"' then
			return table.concat(out), i + 1
		elseif c == "\\" then
			local oct = s:match("^[0-7][0-7][0-7]", i + 1)
			if oct then
				out[#out + 1] = string.char(tonumber(oct, 8))
				i = i + 4
			else
				local e = s:sub(i + 1, i + 1)
				out[#out + 1] = C_ESCAPES[e] or e
				i = i + 2
			end
		else
			out[#out + 1] = c
			i = i + 1
		end
	end
	return nil
end

--- Split an unquoted `a/… b/…` header. Names keep spaces verbatim, so prefer the split
--- whose two sides name the same path; a rename has exactly one ` b/` separator.
local function split_unquoted(rest)
	local candidates, from = {}, 1
	while true do
		local sep = rest:find(" b/", from, true)
		if not sep then
			break
		end
		local right = rest:sub(sep + 1)
		if #right > 2 then
			candidates[#candidates + 1] = { rest:sub(1, sep - 1), right }
		end
		from = sep + 1
	end
	for _, c in ipairs(candidates) do
		if c[1]:sub(3) == c[2]:sub(3) then
			return c[2]
		end
	end
	if #candidates == 1 then
		return candidates[1][2]
	end
	return nil
end

--- The `b/…` side of a `diff --git` line, whether git quoted either side or not.
--- A rename inside a directory whose name ends in ` b` makes this ambiguous; callers
--- then take the path from `rename to` / `+++` metadata instead.
local function header_path(line)
	local rest = line:match("^diff %-%-git (.+)$")
	if not rest then
		return nil
	end
	if rest:sub(1, 1) == '"' then
		local _, after = read_quoted(rest, 1)
		if not after or rest:sub(after, after) ~= " " then
			return nil
		end
		rest = rest:sub(after + 1)
		if rest:sub(1, 1) == '"' then
			return (read_quoted(rest, 1))
		end
		return rest
	end
	-- an unquoted first side has no `"`, so a quoted second side starts at its first `"`
	local quoted = rest:match(' ("b/.*")$')
	if quoted then
		return (read_quoted(quoted, 1))
	end
	return split_unquoted(rest)
end

--- The header's `b/…` token is the only path source still carrying git's synthetic side
--- prefix; `rename to` and the `+++`/`---` markers are already repository-relative.
local function header_name(line)
	local p = header_path(line)
	if p and p:sub(1, 2) == "b/" then
		return p:sub(3)
	end
	return p
end

--- A quoted or verbatim path token (no side prefix).
local function path_token(raw)
	if raw:sub(1, 1) == '"' then
		return (read_quoted(raw, 1))
	end
	return raw ~= "" and raw or nil
end

--- A `---` / `+++` marker path: drop git's optional timestamp and the `a/` / `b/` side.
local function marker_path(raw, prefix)
	raw = raw:match("^[^\t]*") or raw
	local p = path_token(raw)
	if not p or p == "/dev/null" then
		return nil
	end
	if p:sub(1, #prefix) == prefix then
		p = p:sub(#prefix + 1)
	end
	return p ~= "" and p or nil
end

--- split `git diff` output per file: { {path, text, adds, dels} }
function M.split_files(diff)
	local files, cur = {}, nil
	for line in string.gmatch(diff .. "\n", "(.-)\n") do
		if line:sub(1, 11) == "diff --git " then
			-- every section starts a file entry even when its header alone is ambiguous
			cur = { header = header_name(line), lines = { line }, adds = 0, dels = 0, metadata = true }
			files[#files + 1] = cur
		elseif cur then
			cur.lines[#cur.lines + 1] = line
			if line:sub(1, 2) == "@@" or line == "GIT binary patch" then
				cur.metadata = false
			elseif cur.metadata then
				-- rename/+++/--- metadata resolves headers whose `a/… b/…` split is ambiguous
				local to = line:match("^rename to (.+)$")
				if to then
					cur.new_path = path_token(to)
				elseif line:sub(1, 12) == "rename from " then
					cur.old_path = path_token(line:sub(13))
				elseif line:sub(1, 4) == "+++ " then
					cur.new_path = marker_path(line:sub(5), "b/")
				elseif line:sub(1, 4) == "--- " then
					cur.old_path = marker_path(line:sub(5), "a/")
				end
			end
			if string.find(line, "^%+") and not string.find(line, "^%+%+%+") then
				cur.adds = cur.adds + 1
			elseif string.find(line, "^%-") and not string.find(line, "^%-%-%-") then
				cur.dels = cur.dels + 1
			end
		end
	end
	for _, f in ipairs(files) do
		-- all sources now use repository-relative paths; do not strip a real `b/` directory
		f.path = f.new_path or f.header or f.old_path or ""
		f.header, f.new_path, f.old_path, f.metadata = nil, nil, nil, nil
		f.text = table.concat(f.lines, "\n")
		f.lines = nil
	end
	return files
end

function M.short(sha)
	return string.sub(sha, 1, 7)
end

---@return string[]
function M.branches()
	local out = {}
	for l in string.gmatch(M.run({ "branch", "--format=%(refname:short)" }) or "", "[^\n]+") do
		out[#out + 1] = l
	end
	return out
end

return M
