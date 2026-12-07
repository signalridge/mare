-- tools.bash_output: spill files, output cleaning, the bash result text, input-prompt hints and
-- the bounded output accumulator; part of the `tools` plugin (plugins/tools.lua), loaded at the start of its apply.
return function(D)
	local cfg = D.cfg
	local MAX_LINES, MAX_BYTES = cfg.max_lines, cfg.max_bytes
	local function coded_failure(err)
		return D.pipeline.coded_failure(err)
	end

	-- spill files carry the owning pid and start time; files of processes that no longer exist are
	-- leftovers of a crash and are removed at startup (mare's own — no
	-- reference project cleans these up)
	-- the shell tool's spill files are `<state>/spill/bash-*.log` (mare.proc.spill_* take the prefix)
	local SPILL = "bash"
	local OWN_SPILLS = "tools.bash.own_spills"
	local own_spills = type(mare.g) == "table" and type(mare.g[OWN_SPILLS]) == "table" and mare.g[OWN_SPILLS] or {}
	local function save_own_spills()
		if type(mare.g) == "table" then
			mare.g[OWN_SPILLS] = next(own_spills) ~= nil and own_spills or nil
		end
	end
	local function track_spill(path)
		if type(path) == "string" and path ~= "" then
			own_spills[path] = true
			save_own_spills()
		end
	end
	local function remove_spill(path)
		if type(path) ~= "string" or path == "" then
			return
		end
		own_spills[path] = nil
		save_own_spills()
		pcall(mare.proc.spill_remove, SPILL, path)
	end
	local function project_text(s)
		if type(s) ~= "string" then
			return false, nil
		end
		if s == "" then
			return true, ""
		end
		if type(mare.projection) ~= "table" or type(mare.projection.project) ~= "function" then
			return false, nil
		end
		local ok, out = pcall(mare.projection.project, s, { preserve_invalid = true })
		if ok and type(out) == "string" then
			return true, out
		end
		return false, nil
	end
	local own_start = mare.proc.start_time and mare.proc.start_time()
	local function new_spill()
		local tag = own_start and ("%d-s%d"):format(mare.pid or 0, own_start) or tostring(mare.pid or 0)
		local path = ("%s/spill/%s-%s-%s-%s.log"):format(
			mare.paths.state,
			SPILL,
			tag,
			mare.date("%Y%m%d-%H%M%S"),
			mare.crypto.random_hex(3)
		)
		track_spill(path)
		return path
	end

	--- result of a bash run. r = {out, dropped, code, notes={...}, failed, sandbox, program}
	-- command output → model text; binary bytes (NUL) are reported, not passed on. Returns the
	-- cleaned text and whether binary bytes were seen; bash_result reports the latter (r.binary).
	local function clean_output(raw)
		raw = raw or ""
		return mare.text.sanitize(raw), string.find(raw, "\0", 1, true) ~= nil
	end
	local function partial_note(report)
		if report and report.enforcement == "partial" then
			return "[sandbox: PARTIAL; unavailable: " .. table.concat(report.unavailable or {}, ", ") .. "]"
		end
	end
	local function bound_output(out, opts)
		if type(out) ~= "string" or out == "" then
			return ""
		end
		opts = opts or {}
		local lib = require("mare_lib")
		local bounded, truncated = lib.truncate_utf8(out, {
			max_lines = MAX_LINES,
			max_bytes = MAX_BYTES,
			keep = "middle",
		})
		if truncated or (opts.dropped or 0) > 0 then
			if (opts.dropped or 0) > 0 and not string.find(bounded, "bytes omitted", 1, true) then
				bounded = bounded .. ("\n[… %d bytes omitted …]"):format(opts.dropped)
			end
			if type(opts.spill) == "string" and opts.spill ~= "" and not opts.spill_suppressed then
				bounded = bounded .. ("\n[full output: %s]"):format(opts.spill)
			end
		end
		return bounded
	end
	local function bash_result(a, r, spill)
		local spill_suppressed = spill == nil or r.spill_suppressed == true
		local spill_incomplete = r.spill_incomplete == true
		local spill_unfinished = r.spill_unfinished == true
		local partial = partial_note(r.sandbox)
		if partial then
			r.notes = r.notes or {}
			r.notes[#r.notes + 1] = partial
		end
		local out = r.out
		-- Git Bash/MSYS can't initialise under the Windows sandbox's restricted token:
		-- a coded error naming the way out, not a raw runtime crash
		local msys = r.sandbox
			and mare.proc.sandbox.msys_failure({
				mechanism = r.sandbox.mechanism,
				code = r.code or r.exit_code,
				program = r.program,
				output = out,
			})
		if msys then
			remove_spill(spill)
			local res = coded_failure(msys)
			if partial then
				res.content = tostring(res.content) .. "\n" .. partial
			end
			res.details = {
				code = r.code,
				output = bound_output(out, { dropped = r.dropped }),
				job_id = r.job_id,
				sandbox = r.sandbox,
			}
			return res
		end
		if r.binary then
			r.notes = r.notes or {}
			table.insert(r.notes, 1, "[the output contained binary data; non-text bytes were removed]")
		end
		local trailer = {}
		-- when the output will be truncated, point the model at the complete output file
		local _, nlines = string.gsub(out, "\n", "")
		local line_count = out == "" and 0 or (out:sub(-1) == "\n" and nlines or (nlines + 1))
		if (r.dropped or 0) > 0 or #out > MAX_BYTES or line_count > MAX_LINES then
			if spill_suppressed then
				remove_spill(spill)
				if spill_incomplete then
					trailer[#trailer + 1] = ("[output truncated (%d lines in memory%s); spill file unavailable because writing the spill file failed]"):format(
						line_count,
						(r.dropped or 0) > 0 and (", %d bytes omitted"):format(r.dropped) or ""
					)
				else
					trailer[#trailer + 1] = ("[output truncated (%d lines in memory%s); spill file suppressed because streaming projection is unavailable]"):format(
						line_count,
						(r.dropped or 0) > 0 and (", %d bytes omitted"):format(r.dropped) or ""
					)
				end
			elseif spill_incomplete then
				trailer[#trailer + 1] = ("[partial output (%d lines in memory%s; spill file is incomplete because streaming projection failed): %s]"):format(
					line_count,
					(r.dropped or 0) > 0 and (", %d bytes omitted"):format(r.dropped) or "",
					spill
				)
			elseif spill_unfinished then
				trailer[#trailer + 1] = ("[partial output (%d lines in memory%s; spill file is still open while command finishes): %s]"):format(
					line_count,
					(r.dropped or 0) > 0 and (", %d bytes omitted"):format(r.dropped) or "",
					spill
				)
			else
				trailer[#trailer + 1] = ("[full output (%d lines in memory%s): %s]"):format(
					line_count,
					(r.dropped or 0) > 0 and (", first %d bytes only in the file"):format(r.dropped) or "",
					spill
				)
			end
		elseif not r.keep_spill then
			-- mare's own file: never removed as a (sandbox-checked) tool write that would
			-- read as a denial
			remove_spill(spill)
		end
		for _, n in ipairs(r.notes or {}) do
			trailer[#trailer + 1] = n
		end
		if r.code and r.code ~= 0 then
			trailer[#trailer + 1] = ("[exit code %d]"):format(r.code)
		end
		local trailer_text = nil
		if #trailer > 0 then
			local ok_t, projected_t = project_text(table.concat(trailer, "\n"))
			if ok_t then
				if projected_t ~= "" then
					trailer_text = projected_t
				end
			else
				trailer_text = "[output trailer suppressed because projection is unavailable]"
			end
		end
		local content = out
		local output_trailer
		if content == "" and not trailer_text then
			content = "(no output)"
		elseif content == "" then
			content = trailer_text
		elseif trailer_text then
			output_trailer = "\n" .. trailer_text
		end
		-- search output: cap each line
		local first = string.match(a.command or "", "^%s*(%S+)")
		local search = first == "rg"
			or first == "grep"
			or first == "ag"
			or first == "fd"
			or first == "find"
			or first == "git"
		return {
			content = content,
			output_trailer = output_trailer,
			max_line_chars = search and cfg.max_line_chars or nil,
			is_error = (r.code ~= nil and r.code ~= 0) or r.failed == true,
			details = {
				code = r.code,
				output = bound_output(out, {
					dropped = r.dropped,
					spill = spill,
					spill_suppressed = spill_suppressed,
				}),
				job_id = r.job_id,
				-- reliable sandbox evidence (seatbelt/bwrap refusal, proxy-denied host) for the
				-- permissions layer's targeted hints; nil for ordinary failures
				sandbox_denials = r.denial and { r.denial } or nil,
				sandbox = r.sandbox,
			},
		}
	end

	--- the output ends like an interactive question (`[y/N]`, `password:`): stdin is empty, so it
	--- will never get an answer — say so
	local PROMPTS =
		{ "%[[yY]/[nN]%]", "%([yY]es/[nN]o%)", "[Pp]assword[^\n]*:", "[Pp]assphrase[^\n]*:", "[Cc]ontinue%?" }
	local function input_prompt_hint(out)
		local tail = string.sub(string.gsub(out or "", "%s+$", ""), -200)
		local last = string.match(tail, "([^\n]*)$") or ""
		for _, p in ipairs(PROMPTS) do
			if string.find(last, p) then
				return "[the command seems to be waiting for input ("
					.. mare.text.trunc_width(last, 60)
					.. "); stdin is empty, so it won't get an answer — rerun it non-interactively (e.g. a --yes flag) or stop it]"
			end
		end
	end
	--- Shared UTF-8 boundary helpers backed by Rust (`mare.text.utf8_*`, identical rules to
	--- `job::Ring`): avoid splitting valid multi-byte UTF-8 characters at byte cuts while leaving
	--- genuinely invalid raw bytes untouched.
	local function utf8_trim_tail(s)
		return mare.text.utf8_trim_tail(s)
	end

	local function utf8_align_start(s, start)
		return mare.text.utf8_align_start(s, start)
	end

	local function utf8_align_end(s, stop)
		return mare.text.utf8_align_end(s, stop)
	end

	--- bounded output for the persistent shell: the first and
	--- last `cap/2` bytes stay in memory; once the output passes `cap`, all of it also streams
	--- to a spill file, so nothing is lost and memory stays bounded however much is printed.
	--- result() → {out, spill?, dropped?}
	local function new_output_acc(cap)
		local half = math.max(1, cap // 2)
		local o = { head = "", tail = "", total = 0 }
		---@type mare.ProjectionStream|nil
		local proj_stream = nil
		local proj_failed = false
		local function has_stream_api()
			return type(mare.projection) == "table" and type(mare.projection.stream) == "function"
		end
		local function fail_stream(stream)
			proj_failed = true
			if stream then
				pcall(stream.close, stream)
			end
			if proj_stream == stream then
				proj_stream = nil
			end
		end
		local function write_spill(chunk, append)
			if chunk == "" and append then
				return true
			end
			local ok, wrote = pcall(mare.proc.spill_write, SPILL, o.spill, chunk, append)
			if not ok or wrote == false then
				o.spill_incomplete = true
				fail_stream(proj_stream)
				return false
			end
			return true
		end
		local function open_spill(initial)
			if not has_stream_api() then
				proj_failed = true
				o.spill = nil
				o.spill_suppressed = true
				return
			end
			local ok_s, stream = pcall(mare.projection.stream)
			if not (ok_s and stream) then
				proj_failed = true
				o.spill = nil
				o.spill_suppressed = true
				return
			end
			proj_stream = stream
			local ok_p, projected = pcall(stream.push, stream, initial)
			if ok_p and type(projected) == "string" then
				o.spill = new_spill()
				if not write_spill(projected, false) then
					remove_spill(o.spill)
					o.spill = nil
				end
			else
				o.spill = nil
				o.spill_suppressed = true
				fail_stream(stream)
			end
		end
		local function append_spill(chunk)
			if proj_failed or not proj_stream then
				return
			end
			local ok_p, projected = pcall(proj_stream.push, proj_stream, chunk)
			if ok_p and type(projected) == "string" then
				write_spill(projected, true)
			else
				o.spill_incomplete = true
				fail_stream(proj_stream)
			end
		end
		local function finish_spill()
			if not o.spill or proj_failed or not proj_stream then
				return
			end
			local stream = proj_stream
			proj_stream = nil
			local ok_f, tail_chunk = pcall(stream.finish, stream)
			if ok_f and type(tail_chunk) == "string" then
				write_spill(tail_chunk, true)
			else
				o.spill_incomplete = true
				fail_stream(stream)
			end
		end
		function o:push(s)
			if s == "" then
				return
			end
			self.total = self.total + #s
			if self.spill then
				append_spill(s)
			end
			if #self.head < half then
				local take = string.sub(s, 1, half - #self.head)
				self.head = self.head .. take
				s = string.sub(s, #take + 1)
			end
			self.tail = self.tail .. s
			if not self.spill and not proj_failed and self.total > cap then
				open_spill(self.head .. self.tail)
			end
			if #self.tail > cap then
				local start = utf8_align_start(self.tail, #self.tail - half + 1)
				self.tail = string.sub(self.tail, start)
			end
		end
		function o:tail_of(n)
			local all = #self.head + #self.tail
			local src = all == self.total and (self.head .. self.tail) or self.tail
			if #src <= n then
				return src
			end
			return string.sub(src, utf8_align_start(src, #src - n + 1))
		end
		function o:result()
			finish_spill()
			local kept = #self.head + #self.tail
			if kept == self.total then
				return {
					out = self.head .. self.tail,
					spill = self.spill,
					spill_suppressed = self.spill_suppressed,
					spill_incomplete = self.spill_incomplete,
				}
			end
			local head = utf8_trim_tail(self.head)
			local tail = #self.tail > half and string.sub(self.tail, utf8_align_start(self.tail, #self.tail - half + 1))
				or self.tail
			local dropped = self.total - #head - #tail
			return {
				out = head .. ("\n[… %d bytes omitted …]\n"):format(dropped) .. tail,
				spill = self.spill,
				dropped = dropped,
				spill_suppressed = self.spill_suppressed,
				spill_incomplete = self.spill_incomplete,
			}
		end
		return o
	end

	return {
		new_spill = new_spill,
		remove_spill = remove_spill,
		project_text = project_text,
		spill_prefix = SPILL,
		clean_output = clean_output,
		bound_output = bound_output,
		bash_result = bash_result,
		partial_note = partial_note,
		input_prompt_hint = input_prompt_hint,
		new_output_acc = new_output_acc,
		utf8_align_start = utf8_align_start,
		utf8_align_end = utf8_align_end,
	}
end
