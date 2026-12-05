-- Credential path reminders narrow the existing permission vote; they are not a sandbox.
return function(D)
	local cfg = D.cfg.sensitive or {}
	local off = {}
	for _, id in ipairs(cfg.disable or {}) do
		off[id] = true
	end
	for _, pattern in ipairs(cfg.patterns or {}) do
		local globs, err = D.rules.path_globs(pattern)
		assert(globs, "invalid sensitive pattern: " .. tostring(err))
	end
	local dirs = {
		{ "ssh_dir", ".ssh" },
		{ "aws_dir", ".aws" },
		{ "azure_dir", ".azure" },
		{ "gnupg_dir", ".gnupg" },
		{ "kube_dir", ".kube" },
		{ "docker_dir", ".docker" },
		{ "gcloud_dir", ".config/gcloud" },
		{ "gh_dir", ".config/gh" },
		{ "gcp_dir", ".gcp" },
	}
	local function equal(a, b, ci)
		if mare.fs.path_within(a, b, true) and mare.fs.path_within(b, a, true) then
			return true
		end
		if ci then
			local la, lb = a:lower(), b:lower()
			return mare.fs.path_within(la, lb, true) and mare.fs.path_within(lb, la, true)
		end
		return false
	end
	local function within(path, root, recursive, ci)
		if mare.fs.path_within(path, root, true) or (recursive and mare.fs.path_within(root, path, true)) then
			return true
		end
		if ci then
			local lp, lr = path:lower(), root:lower()
			return mare.fs.path_within(lp, lr, true) or (recursive and mare.fs.path_within(lr, lp, true))
		end
		return false
	end
	local function basename(path, ci)
		local name = path:match(mare.os == "windows" and "([^/\\]+)$" or "([^/]+)$") or path
		return (ci or mare.os == "windows" or mare.os == "macos") and name:lower() or name
	end
	local function basename_hit(name)
		if
			not off.env
			and (name == ".env" or name:match("^%.env%."))
			and name ~= ".env.example"
			and name ~= ".env.sample"
			and name ~= ".env.template"
		then
			return true
		end
		if not off.ssh_private_keys then
			for _, key in ipairs({ "id_rsa", "id_ed25519", "id_ecdsa" }) do
				if name ~= key .. ".pub" and (name == key or name:match("^" .. key .. "[-_%.]")) then
					return true
				end
			end
		end
		return (not off.netrc and name == ".netrc")
			or (not off.git_credentials and name == ".git-credentials")
			or (not off.npmrc and name == ".npmrc")
			or (not off.pypirc and name == ".pypirc")
	end
	local function dirname(p)
		if mare.os == "windows" then
			local d = p:match("^(.*)[/\\][^/\\]+$")
			if d and d:match("^%a:$") then
				return d .. "\\"
			end
			return d
		end
		local d = p:match("^(.*)/[^/]+$")
		if d == "" and p:sub(1, 1) == "/" then
			return "/"
		end
		return d
	end
	local function roots(path)
		if not path then
			return {}
		end
		local ok, resolved = pcall(mare.fs.resolve_path, path)
		if ok and type(resolved) == "table" then
			if resolved.logical == resolved.physical then
				return { resolved.logical }
			end
			return { resolved.logical, resolved.physical }
		end
		local logical = mare.fs.resolve(path)
		local out = { logical }
		local cur = dirname(logical)
		while cur and cur ~= "" do
			local pok, pres = pcall(mare.fs.resolve_path, cur)
			if pok and type(pres) == "table" then
				local tail = D.rules.path_suffix_after(logical, cur)
				if tail then
					local phys = pres.physical .. tail
					if phys ~= logical then
						out[#out + 1] = phys
					end
				end
				break
			end
			local parent = dirname(cur)
			if not parent or parent == cur then
				break
			end
			cur = parent
		end
		return out
	end
	local function hit(path, recursive, home, state, auth, ci)
		if basename_hit(basename(path, ci)) then
			return true
		end
		for _, home_root in ipairs(home or {}) do
			for _, dir in ipairs(dirs) do
				if not off[dir[1]] and within(path, home_root .. "/" .. dir[2], recursive, ci) then
					return true
				end
			end
		end
		for _, auth_path in ipairs(auth or {}) do
			if not off.mare_auth and (equal(path, auth_path, ci) or equal(path, auth_path .. ".bak", ci)) then
				return true
			end
		end
		for _, state_root in ipairs(state or {}) do
			if not off.mare_mcp_oauth and within(path, state_root .. "/mcp-oauth", recursive, ci) then
				return true
			end
			if not off.mare_host_token then
				local host = state_root .. "/host"
				local name = basename(path, ci)
				if
					equal(path, host .. "/token", ci)
					or equal(path, host .. "/token.bak", ci)
					or (within(path, host, false, ci) and name:match("^%.token%..*%.tmp$"))
				then
					return true
				end
			end
		end
		for _, pattern in ipairs(cfg.patterns or {}) do
			local globs = assert(D.rules.path_globs(pattern))
			for _, glob in ipairs(globs) do
				if
					(recursive and glob:overlaps(path))
					or (not recursive and (glob:matches(path, true) or (ci and glob:matches(path:lower(), true))))
				then
					return true
				end
			end
		end
		return false
	end
	local function is_abs_path(p)
		if p:sub(1, 1) == "/" then
			return true
		end
		if mare.os == "windows" then
			return p:match("^%a:[/\\]") ~= nil or p:sub(1, 2) == "\\\\" or p:sub(1, 2) == "//"
		end
		return false
	end
	local function lexical_normalize(p)
		local sep = mare.os == "windows" and "\\" or "/"
		local prefix = ""
		local rest = p
		if mare.os == "windows" then
			local drive = p:match("^(%a:[/\\])")
			if drive then
				prefix = drive
				rest = p:sub(#drive + 1)
			elseif p:sub(1, 2) == "\\\\" or p:sub(1, 2) == "//" then
				prefix = p:sub(1, 2)
				rest = p:sub(3)
			elseif p:sub(1, 1) == "/" or p:sub(1, 1) == "\\" then
				prefix = p:sub(1, 1)
				rest = p:sub(2)
			end
		elseif p:sub(1, 1) == "/" then
			prefix = "/"
			rest = p:sub(2)
		end
		local parts = {}
		local pat = mare.os == "windows" and "[^/\\]+" or "[^/]+"
		for seg in rest:gmatch(pat) do
			if seg == "." or seg == "" then
			elseif seg == ".." then
				if #parts > 0 and parts[#parts] ~= ".." then
					parts[#parts] = nil
				elseif prefix == "" then
					parts[#parts + 1] = ".."
				end
			else
				parts[#parts + 1] = seg
			end
		end
		if prefix ~= "" then
			return prefix .. table.concat(parts, sep)
		end
		return #parts > 0 and table.concat(parts, sep) or "."
	end
	local function join_paths(base, rel)
		if base == "" or base == nil then
			return rel
		end
		local tail = base:sub(-1)
		local sep = (tail == "/" or (mare.os == "windows" and tail == "\\")) and ""
			or (mare.os == "windows" and "\\" or "/")
		return base .. sep .. rel
	end
	local function split_tilde(p)
		if type(p) ~= "string" or p:sub(1, 1) ~= "~" then
			return nil
		end
		local sep_pos = p:find("/", 2, true)
		if mare.os == "windows" then
			local bpos = p:find("\\", 2, true)
			if bpos and (not sep_pos or bpos < sep_pos) then
				sep_pos = bpos
			end
		end
		local prefix = sep_pos and p:sub(2, sep_pos - 1) or p:sub(2)
		local tail = sep_pos and p:sub(sep_pos + 1) or nil
		return prefix, tail
	end
	local function expand_tilde_target(p, cur_cwd)
		local prefix, tail = split_tilde(p)
		if prefix == nil then
			return p, nil
		end
		if prefix == "" then
			local h = mare.fs.home or cur_cwd
			return tail and join_paths(h, tail) or h, nil
		end
		if prefix == "+" then
			return tail and join_paths(cur_cwd, tail) or cur_cwd, nil
		end
		if prefix == "-" then
			return p, nil
		end
		if prefix:match("^[A-Za-z0-9._-]+$") then
			return p, { user = prefix, tail = tail }
		end
		return p, nil
	end
	local function lexical_join_norm(p, cur_cwd)
		local expanded, user_tilde = expand_tilde_target(p, cur_cwd)
		if user_tilde then
			return lexical_normalize(expanded), user_tilde
		end
		if is_abs_path(expanded) then
			return lexical_normalize(expanded), nil
		end
		return lexical_normalize(join_paths(cur_cwd, expanded)), nil
	end
	local function is_security_resolution_err(err)
		local msg = tostring(err or ""):lower()
		return msg:find("path metadata is denied", 1, true) ~= nil
			or msg:find("permission denied", 1, true) ~= nil
			or msg:find("operation not permitted", 1, true) ~= nil
			or msg:find("too many symbolic links", 1, true) ~= nil
	end
	local function decode_ansi_c_lua(inner)
		local out = {}
		local i, n = 1, #inner
		while i <= n do
			local c = inner:sub(i, i)
			if c ~= "\\" then
				out[#out + 1] = c
				i = i + 1
			else
				local nxt = inner:sub(i + 1, i + 1)
				if nxt == "" then
					out[#out + 1] = "\\"
					break
				elseif nxt == "a" then
					out[#out + 1] = "\a"
					i = i + 2
				elseif nxt == "b" then
					out[#out + 1] = "\b"
					i = i + 2
				elseif nxt == "e" or nxt == "E" then
					out[#out + 1] = "\27"
					i = i + 2
				elseif nxt == "f" then
					out[#out + 1] = "\f"
					i = i + 2
				elseif nxt == "n" then
					out[#out + 1] = "\n"
					i = i + 2
				elseif nxt == "r" then
					out[#out + 1] = "\r"
					i = i + 2
				elseif nxt == "t" then
					out[#out + 1] = "\t"
					i = i + 2
				elseif nxt == "v" then
					out[#out + 1] = "\v"
					i = i + 2
				elseif nxt == "\\" or nxt == "'" or nxt == '"' or nxt == "?" then
					out[#out + 1] = nxt
					i = i + 2
				elseif nxt == "x" then
					local hex = inner:match("^[0-9a-fA-F][0-9a-fA-F]?", i + 2)
					if hex then
						local b = tonumber(hex, 16)
						if b == 0 then
							break
						end
						out[#out + 1] = string.char(b)
						i = i + 2 + #hex
					else
						out[#out + 1] = "\\x"
						i = i + 2
					end
				elseif nxt == "u" or nxt == "U" then
					local pat = nxt == "u" and "^[0-9a-fA-F][0-9a-fA-F]?[0-9a-fA-F]?[0-9a-fA-F]?"
						or "^[0-9a-fA-F][0-9a-fA-F]?[0-9a-fA-F]?[0-9a-fA-F]?[0-9a-fA-F]?[0-9a-fA-F]?[0-9a-fA-F]?[0-9a-fA-F]?"
					local hex = inner:match(pat, i + 2)
					if hex then
						local cp = tonumber(hex, 16)
						if cp == 0 then
							break
						end
						local ok_u, ch = pcall(utf8.char, cp)
						if ok_u then
							out[#out + 1] = ch
						end
						i = i + 2 + #hex
					else
						out[#out + 1] = "\\" .. nxt
						i = i + 2
					end
				elseif nxt:match("^[0-7]$") then
					local oct = inner:match("^[0-7][0-7]?[0-7]?", i + 1)
					local b = tonumber(oct, 8) % 256
					if b == 0 then
						break
					end
					out[#out + 1] = string.char(b)
					i = i + 1 + #oct
				elseif nxt == "c" then
					local ctrl = inner:sub(i + 2, i + 2)
					if ctrl ~= "" then
						local b = string.byte(ctrl) % 32
						if b == 0 then
							break
						end
						out[#out + 1] = string.char(b)
						i = i + 3
					else
						i = i + 2
					end
				else
					out[#out + 1] = "\\" .. nxt
					i = i + 2
				end
			end
		end
		return table.concat(out)
	end
	local function track_shell_segments(src, shell, initial_cwd)
		local segments = {}
		local tokens = {}
		local buf, raw_buf = {}, {}
		local in_word, quoted_tilde, dynamic, saw_quoted = false, false, false, false
		local pending_heredocs = {}
		local expecting_heredoc_delim = false
		local heredoc_strip_tabs = false
		local i, n = 1, #src

		local function flush_token()
			if not in_word then
				return
			end
			local text = table.concat(buf)
			local raw = table.concat(raw_buf)
			buf, raw_buf = {}, {}
			in_word = false
			if expecting_heredoc_delim then
				expecting_heredoc_delim = false
				if text ~= "" then
					pending_heredocs[#pending_heredocs + 1] = { delim = text, strip_tabs = heredoc_strip_tabs }
				end
				heredoc_strip_tabs = false
				quoted_tilde, dynamic, saw_quoted = false, false, false
				return
			end
			tokens[#tokens + 1] = {
				text = text,
				raw = raw,
				quoted_tilde = quoted_tilde,
				dynamic = dynamic,
			}
			quoted_tilde, dynamic, saw_quoted = false, false, false
		end

		local function emit_segment(sep)
			flush_token()
			if #tokens > 0 or sep == "(" or sep == ")" then
				segments[#segments + 1] = { tokens = tokens, sep = sep }
				tokens = {}
			end
		end

		local function consume_heredocs()
			while #pending_heredocs > 0 and i <= n do
				local hd = table.remove(pending_heredocs, 1)
				while i <= n do
					local nl = src:find("\n", i, true)
					local line = nl and src:sub(i, nl - 1) or src:sub(i)
					if line:sub(-1) == "\r" then
						line = line:sub(1, -2)
					end
					if hd.strip_tabs then
						line = line:gsub("^\t+", "")
					end
					i = nl and (nl + 1) or (n + 1)
					if line == hd.delim then
						break
					end
				end
			end
		end

		local function scan_balanced(open_ch, close_ch)
			local depth = 1
			raw_buf[#raw_buf + 1] = open_ch
			while i <= n and depth > 0 do
				local c = src:sub(i, i)
				raw_buf[#raw_buf + 1] = c
				if c == "\\" then
					local nxt = src:sub(i + 1, i + 1)
					if nxt ~= "" then
						raw_buf[#raw_buf + 1] = nxt
						i = i + 2
					else
						i = i + 1
					end
				elseif c == "'" then
					i = i + 1
					while i <= n do
						local sc = src:sub(i, i)
						raw_buf[#raw_buf + 1] = sc
						i = i + 1
						if sc == "'" then
							break
						end
					end
				elseif c == '"' then
					i = i + 1
					while i <= n do
						local dc = src:sub(i, i)
						raw_buf[#raw_buf + 1] = dc
						if dc == "\\" then
							local nxt = src:sub(i + 1, i + 1)
							if nxt ~= "" then
								raw_buf[#raw_buf + 1] = nxt
								i = i + 2
							else
								i = i + 1
							end
						else
							i = i + 1
							if dc == '"' then
								break
							end
						end
					end
				elseif c == open_ch then
					depth = depth + 1
					i = i + 1
				elseif c == close_ch then
					depth = depth - 1
					i = i + 1
				else
					i = i + 1
				end
			end
		end

		while i <= n do
			local c = src:sub(i, i)
			if shell == "powershell" and c == "<" and src:sub(i, i + 1) == "<#" then
				flush_token()
				local close_pos = src:find("#>", i + 2, true)
				i = close_pos and (close_pos + 2) or (n + 1)
			elseif c == "#" and not in_word then
				local nl = src:find("\n", i, true)
				i = nl or (n + 1)
			elseif c == "'" then
				in_word = true
				local start_empty = (#buf == 0)
				raw_buf[#raw_buf + 1] = "'"
				i = i + 1
				local qbuf = {}
				while i <= n do
					local sc = src:sub(i, i)
					raw_buf[#raw_buf + 1] = sc
					if sc == "'" then
						if shell == "powershell" and src:sub(i + 1, i + 1) == "'" then
							raw_buf[#raw_buf + 1] = "'"
							qbuf[#qbuf + 1] = "'"
							i = i + 2
						else
							i = i + 1
							break
						end
					else
						qbuf[#qbuf + 1] = sc
						i = i + 1
					end
				end
				local qs = table.concat(qbuf)
				if start_empty and qs:sub(1, 1) == "~" then
					quoted_tilde = true
				end
				buf[#buf + 1] = qs
				saw_quoted = true
			elseif shell == "bash" and c == "$" and src:sub(i, i + 1) == "$'" then
				in_word = true
				local start_empty = (#buf == 0)
				raw_buf[#raw_buf + 1] = "$'"
				i = i + 2
				local abuf = {}
				while i <= n do
					local ac = src:sub(i, i)
					raw_buf[#raw_buf + 1] = ac
					if ac == "\\" then
						local nxt = src:sub(i + 1, i + 1)
						if nxt ~= "" then
							raw_buf[#raw_buf + 1] = nxt
							abuf[#abuf + 1] = "\\" .. nxt
							i = i + 2
						else
							i = i + 1
						end
					elseif ac == "'" then
						i = i + 1
						break
					else
						abuf[#abuf + 1] = ac
						i = i + 1
					end
				end
				local decoded = decode_ansi_c_lua(table.concat(abuf))
				if start_empty and decoded:sub(1, 1) == "~" then
					quoted_tilde = true
				end
				buf[#buf + 1] = decoded
				saw_quoted = true
			elseif c == '"' then
				in_word = true
				local start_empty = (#buf == 0)
				raw_buf[#raw_buf + 1] = '"'
				i = i + 1
				local dbuf = {}
				while i <= n do
					local dc = src:sub(i, i)
					if dc == "\\" and shell == "bash" then
						local nxt = src:sub(i + 1, i + 1)
						raw_buf[#raw_buf + 1] = "\\" .. nxt
						if nxt == "" then
							i = i + 1
							break
						elseif nxt == "\n" then
							i = i + 2
						elseif nxt == '"' or nxt == "\\" or nxt == "$" or nxt == "`" then
							dbuf[#dbuf + 1] = nxt
							i = i + 2
						else
							dbuf[#dbuf + 1] = "\\" .. nxt
							i = i + 2
						end
					elseif dc == '"' then
						raw_buf[#raw_buf + 1] = '"'
						i = i + 1
						break
					elseif shell == "bash" and dc == "$" and src:sub(i + 1, i + 1) == "(" then
						dynamic = true
						raw_buf[#raw_buf + 1] = "$"
						i = i + 2
						scan_balanced("(", ")")
					elseif dc == "$" or (shell == "bash" and dc == "`") or (shell == "powershell" and dc == "`") then
						dynamic = true
						raw_buf[#raw_buf + 1] = dc
						dbuf[#dbuf + 1] = dc
						i = i + 1
					else
						raw_buf[#raw_buf + 1] = dc
						dbuf[#dbuf + 1] = dc
						i = i + 1
					end
				end
				local ds = table.concat(dbuf)
				if start_empty and ds:sub(1, 1) == "~" then
					quoted_tilde = true
				end
				buf[#buf + 1] = ds
				saw_quoted = true
			elseif shell == "bash" and c == "\\" then
				in_word = true
				local nxt = src:sub(i + 1, i + 1)
				raw_buf[#raw_buf + 1] = "\\" .. nxt
				if nxt == "" then
					i = i + 1
				elseif nxt == "\n" then
					i = i + 2
				else
					if #buf == 0 and nxt == "~" then
						quoted_tilde = true
					end
					buf[#buf + 1] = nxt
					i = i + 2
				end
			elseif shell == "bash" and c == "$" and (src:sub(i + 1, i + 1) == "(" or src:sub(i + 1, i + 1) == "{") then
				in_word = true
				dynamic = true
				local open_ch = src:sub(i + 1, i + 1)
				local close_ch = open_ch == "(" and ")" or "}"
				raw_buf[#raw_buf + 1] = "$"
				i = i + 2
				scan_balanced(open_ch, close_ch)
			elseif shell == "bash" and c == "`" then
				in_word = true
				dynamic = true
				raw_buf[#raw_buf + 1] = "`"
				i = i + 1
				while i <= n do
					local bc = src:sub(i, i)
					raw_buf[#raw_buf + 1] = bc
					i = i + 1
					if bc == "\\" and i <= n then
						raw_buf[#raw_buf + 1] = src:sub(i, i)
						i = i + 1
					elseif bc == "`" then
						break
					end
				end
			elseif c == "\n" then
				emit_segment("\n")
				i = i + 1
				if shell == "bash" and #pending_heredocs > 0 then
					consume_heredocs()
				end
			elseif c == ";" then
				emit_segment(";")
				i = i + 1
			elseif c == "&" and src:sub(i, i + 1) == "&&" then
				emit_segment("&&")
				i = i + 2
			elseif c == "|" and src:sub(i, i + 1) == "||" then
				emit_segment("||")
				i = i + 2
			elseif c == "|" then
				emit_segment("|")
				i = i + 1
			elseif c == "(" or c == ")" then
				emit_segment(c)
				i = i + 1
			elseif c == "&" then
				emit_segment("&")
				i = i + 1
			elseif shell == "bash" and c == "<" and src:sub(i, i + 1) == "<<" then
				flush_token()
				if src:sub(i, i + 2) == "<<<" then
					i = i + 3
				elseif src:sub(i, i + 2) == "<<-" then
					expecting_heredoc_delim = true
					heredoc_strip_tabs = true
					i = i + 3
				else
					expecting_heredoc_delim = true
					heredoc_strip_tabs = false
					i = i + 2
				end
			elseif c == "<" or c == ">" then
				flush_token()
				i = i + 1
			elseif c:match("^%s$") then
				flush_token()
				i = i + 1
			else
				in_word = true
				if c == "$" then
					dynamic = true
				end
				if #buf == 0 and c == "~" and saw_quoted then
					quoted_tilde = true
				end
				raw_buf[#raw_buf + 1] = c
				buf[#buf + 1] = c
				i = i + 1
			end
		end
		emit_segment(nil)

		local cur_cwd = initial_cwd
		local prev_cwd
		local dir_stack = {}
		local subshell_stack = {}

		local function resolve_cd_target(raw_target, quoted_t, base)
			if not base then
				return nil
			end
			local arg = (quoted_t and raw_target:sub(1, 1) == "~") and ("./" .. raw_target) or raw_target
			if arg:sub(1, 1) == "~" then
				local prefix, tail = split_tilde(arg)
				if prefix == "" then
					local h = mare.fs.home
					if not h then
						return nil
					end
					arg = tail and join_paths(h, tail) or h
				elseif prefix == "+" then
					arg = tail and join_paths(base, tail) or base
				elseif prefix == "-" then
					return nil
				elseif prefix and prefix:match("^[A-Za-z0-9._-]+$") then
					return lexical_normalize(arg)
				end
			end
			if base:sub(1, 1) == "~" then
				return is_abs_path(arg) and lexical_normalize(arg) or lexical_normalize(join_paths(base, arg))
			end
			local ok, rp = pcall(mare.fs.resolve_path, arg, base)
			if ok and type(rp) == "table" then
				return rp.logical
			end
			local lex = lexical_join_norm(arg, base)
			return lex
		end

		for _, seg in ipairs(segments) do
			seg.cwd = cur_cwd
			if seg.sep == "(" then
				subshell_stack[#subshell_stack + 1] = {
					cur = cur_cwd,
					prev = prev_cwd,
					stack_len = #dir_stack,
				}
			elseif seg.sep ~= "|" and #seg.tokens > 0 then
				local idx = 1
				if
					shell == "bash"
					and seg.tokens[1]
					and not seg.tokens[1].dynamic
					and seg.tokens[1].text == "builtin"
				then
					idx = 2
				end
				local cmd_tok = seg.tokens[idx]
				local cmd = cmd_tok and not cmd_tok.dynamic and cmd_tok.text or nil
				if cmd and shell == "bash" then
					if cmd == "cd" or cmd == "pushd" then
						local target
						local stop_flags = false
						for j = idx + 1, #seg.tokens do
							local t = seg.tokens[j]
							if not stop_flags and not t.dynamic and t.text == "--" then
								stop_flags = true
							elseif
								not stop_flags
								and not t.dynamic
								and (t.text == "-L" or t.text == "-P" or t.text == "-e" or t.text == "-@")
							then
							else
								target = t
								break
							end
						end
						if not target then
							if cmd == "cd" and mare.fs.home then
								prev_cwd = cur_cwd
								cur_cwd = mare.fs.home
							end
						elseif target.dynamic then
							cur_cwd = nil
						elseif target.text == "-" then
							if prev_cwd then
								local old = cur_cwd
								cur_cwd = prev_cwd
								prev_cwd = old
							else
								cur_cwd = nil
							end
						else
							local next_dir = resolve_cd_target(target.text, target.quoted_tilde, cur_cwd)
							if cmd == "pushd" and cur_cwd then
								dir_stack[#dir_stack + 1] = cur_cwd
							end
							prev_cwd = cur_cwd
							cur_cwd = next_dir
						end
					elseif cmd == "popd" and #dir_stack > 0 then
						prev_cwd = cur_cwd
						cur_cwd = table.remove(dir_stack)
					end
				elseif cmd and shell == "powershell" then
					local lower = cmd:lower()
					if
						lower == "cd"
						or lower == "chdir"
						or lower == "set-location"
						or lower == "sl"
						or lower == "push-location"
						or lower == "pushd"
					then
						local target
						local j = idx + 1
						while j <= #seg.tokens do
							local t = seg.tokens[j]
							local tl = not t.dynamic and t.text:lower() or ""
							if tl == "-path" or tl == "-literalpath" then
								target = seg.tokens[j + 1]
								break
							elseif tl:sub(1, 1) == "-" and tl ~= "-" then
								j = j + 1
							else
								target = t
								break
							end
						end
						if target then
							if target.dynamic then
								cur_cwd = nil
							else
								local next_dir = resolve_cd_target(target.text, target.quoted_tilde, cur_cwd)
								if (lower == "push-location" or lower == "pushd") and cur_cwd then
									dir_stack[#dir_stack + 1] = cur_cwd
								end
								prev_cwd = cur_cwd
								cur_cwd = next_dir
							end
						end
					elseif (lower == "pop-location" or lower == "popd") and #dir_stack > 0 then
						prev_cwd = cur_cwd
						cur_cwd = table.remove(dir_stack)
					end
				end
			end
			if seg.sep == ")" and #subshell_stack > 0 then
				local saved = table.remove(subshell_stack)
				cur_cwd = saved.cur
				prev_cwd = saved.prev
				while #dir_stack > saved.stack_len do
					table.remove(dir_stack)
				end
			end
		end
		return segments
	end
	local function token_matches_candidate(tok, candidate)
		local norm = (tok.quoted_tilde and tok.text:sub(1, 1) == "~") and ("./" .. tok.text) or tok.text
		if norm == candidate or tok.text == candidate then
			return true
		end
		local long_val = tok.text:match("^%-%-[%w_-]+=(.+)$")
		if long_val then
			local lnorm = (tok.quoted_tilde and long_val:sub(1, 1) == "~") and ("./" .. long_val) or long_val
			if long_val == candidate or lnorm == candidate then
				return true
			end
		end
		if tok.text:sub(1, 1) == "-" and tok.text:sub(1, 2) ~= "--" then
			if tok.text:sub(-#candidate) == candidate then
				return true
			end
			if candidate:sub(1, 2) == "./" and tok.text:sub(-(#candidate - 2)) == candidate:sub(3) then
				return true
			end
		end
		return false
	end
	local function cwds_for_candidate(segments, candidate, initial_cwd)
		if not segments then
			return { initial_cwd }
		end
		local out, seen = {}, {}
		for _, seg in ipairs(segments) do
			for _, tok in ipairs(seg.tokens) do
				if token_matches_candidate(tok, candidate) then
					local c = seg.cwd or initial_cwd
					if not seen[c] then
						seen[c] = true
						out[#out + 1] = c
					end
					break
				end
			end
		end
		if #out == 0 then
			return { initial_cwd }
		end
		return out
	end
	local function explicit_sensitive_enabled()
		if cfg.enabled ~= true then
			return false
		end
		local sources = mare.config_sources and mare.config_sources()
		local src = type(sources) == "table" and sources["plugins.permissions.sensitive.enabled"] or nil
		return type(src) == "table" and src.layer ~= "default"
	end
	local function collect(call, info, repr, parsed)
		if cfg.enabled == false or info.unconfined or (D.presets.LIKE[D.P.preset] or D.P.preset) == "full-access" then
			return nil
		end
		local home, state, auth = roots(mare.fs.home), roots(mare.paths.state), roots(mare.paths.auth)
		local found = {}
		local function consider(item, unresolved)
			local ci_logical = item.case_insensitive == true
			local ci_physical = item.case_insensitive == true
			if item.case_insensitive == nil and mare.os ~= "windows" and mare.os ~= "macos" then
				local ok_l, rl = pcall(mare.fs.resolve_path, item.logical)
				if ok_l and type(rl) == "table" and rl.case_insensitive == true then
					ci_logical = true
				end
				if item.physical == item.logical then
					ci_physical = ci_logical
				else
					local ok_p, rp = pcall(mare.fs.resolve_path, item.physical)
					if ok_p and type(rp) == "table" and rp.case_insensitive == true then
						ci_physical = true
					end
				end
			end
			local sensitive = unresolved
				or hit(item.logical, item.recursive, home, state, auth, ci_logical)
				or hit(item.physical, item.recursive, home, state, auth, ci_physical)
			if not sensitive and item.user_tilde and home and home[1] then
				local synth = item.user_tilde.tail and join_paths(home[1], item.user_tilde.tail) or home[1]
				synth = lexical_normalize(synth)
				sensitive = hit(synth, item.recursive, home, state, auth, ci_logical)
			end
			if sensitive and (unresolved or not D.rules.sensitive_exempt(call, item, info.tool_version)) then
				found[#found + 1] = item
			end
		end
		if info.access_state == "declared" and type(info.access) == "table" then
			for _, item in ipairs(info.access) do
				consider(item, false)
			end
		end
		-- These are advisory argv candidates, never an access declaration or a path-rule allow.
		if info.command_tool and repr and (repr.text or repr.argv) then
			if not (type(parsed) == "table" and parsed.literal_paths ~= nil) then
				local input = repr.kind == "argv" and repr.argv or repr.text
				parsed = mare.text.shell_parse(
					input,
					{ shell = repr.shell or "bash", safe_sinks = (D.cfg.parse or {}).safe_sinks }
				)
			end
			local initial_cwd = call.cwd or mare.cwd
			local shell_kind = repr.shell or (mare.os == "windows" and "powershell" or "bash")
			local segments = nil
			if repr.kind == "shell" then
				local cmd_src = parsed.script or repr.text
				if type(cmd_src) == "string" and cmd_src ~= "" then
					segments = track_shell_segments(cmd_src, shell_kind, initial_cwd)
				end
			end
			for _, candidate in ipairs(parsed.literal_paths or {}) do
				for _, eff_cwd in ipairs(cwds_for_candidate(segments, candidate, initial_cwd)) do
					local target, user_tilde = expand_tilde_target(candidate, eff_cwd)
					if eff_cwd:sub(1, 1) == "~" and not is_abs_path(target) and not user_tilde then
						local joined = lexical_normalize(join_paths(eff_cwd, target))
						local prefix, tail = split_tilde(joined)
						user_tilde = (prefix and prefix ~= "" and prefix ~= "+" and prefix ~= "-")
								and { user = prefix, tail = tail }
							or nil
						local item = {
							shell = true,
							op = nil,
							path = candidate,
							recursive = false,
							logical = joined,
							physical = joined,
							case_insensitive = false,
							user_tilde = user_tilde,
						}
						consider(item, false)
					else
						local ok, path = pcall(mare.fs.resolve_path, target, eff_cwd)
						local lex_logical, lex_user_tilde = lexical_join_norm(target, eff_cwd)
						local unresolved = not ok and is_security_resolution_err(path)
						local item = {
							shell = true,
							op = nil,
							path = candidate,
							recursive = false,
							logical = ok and path.logical or lex_logical,
							physical = ok and path.physical or lex_logical,
							case_insensitive = ok and path.case_insensitive == true or false,
							user_tilde = user_tilde or lex_user_tilde,
						}
						consider(item, unresolved)
					end
				end
			end
		end
		if #found == 0 then
			return nil
		end
		local like = D.presets.LIKE[D.P.preset] or D.P.preset
		if
			D.child
			and like == "read-only"
			and not explicit_sensitive_enabled()
			and mare.subagent
			and mare.subagent.sensitive_suppressed
			and mare.subagent.sensitive_suppressed()
		then
			return nil
		end
		return found
	end
	return { collect = collect }
end
