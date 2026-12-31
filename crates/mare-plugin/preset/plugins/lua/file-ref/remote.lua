-- file-ref.remote: resolve and attach `@path` references on the session's bound remote
-- environment through `Target.fs`. Never falls back to local `mare.fs`.
-- Supports files, directories, optional `:line` / `:start-end` ranges, image/binary skip notes,
-- size limits, and a shared bounded deadline per message.
local M = {}

local REMOTE_ATTACH_TIMEOUT_MS = 15000
local READ_MAX_LINE_BYTES = 2000
local IMAGE_EXT = { png = true, jpg = true, jpeg = true, gif = true, webp = true }

local function is_env_err(tag)
	return type(tag) == "string" and tag:sub(1, 4) == "ENV_"
end

local function parse_line_range(raw)
	local base, s_str, e_str = raw:match("^(.+):(%d+)%-(%d+)$")
	if base and base ~= "" then
		local s, e = tonumber(s_str), tonumber(e_str)
		if s and e and s >= 1 and e >= s and s % 1 == 0 and e % 1 == 0 then
			return base, s, e, s_str .. "-" .. e_str
		end
	end
	local base1, n_str = raw:match("^(.+):(%d+)$")
	if base1 and base1 ~= "" then
		local n = tonumber(n_str)
		if n and n >= 1 and n % 1 == 0 then
			return base1, n, n, n_str
		end
	end
	return nil
end

local function skip_note(env_id, p, why, with_read_hint)
	if with_read_hint == false then
		return ("[@%s:%s not attached: %s]"):format(env_id, p, why), 0
	end
	return ("[@%s:%s not attached: %s — use the read tool if it is needed]"):format(env_id, p, why), 0
end

local function check_read_policy(ctx, has_permissions, env_id, env_info, cwd, logical, physical)
	local okp, verdict = pcall(function()
		return ctx.policy:decide(
			"tool/before",
			table.pack({
				id = "file-ref",
				name = "read",
				arguments = { path = logical },
				cwd = cwd,
			}, {
				side_effect = "read",
				read_only = true,
				unconfined = false,
				environment = env_id,
				environment_home = env_info.home,
				environment_real_home = env_info.real_home,
				environment_cwd = env_info.cwd,
				environment_real_cwd = env_info.real_cwd,
				access_state = "declared",
				access = {
					{
						kind = "file",
						op = "read",
						path = logical,
						logical = logical,
						physical = physical or logical,
						target = env_id,
						recursive = false,
					},
				},
			}, nil)
		)
	end)
	if not okp or type(verdict) ~= "table" then
		return false, tostring(verdict)
	end
	if verdict.decision ~= "allow" then
		return false, verdict.reason or "denied by permissions policy"
	end
	if has_permissions and not verdict.authority_approved then
		return false, "permissions provider did not adjudicate read access"
	end
	return true, nil
end

local function unwrap_model_offline(id, err)
	if type(err) ~= "string" then
		return err
	end
	local inner =
		err:match("^Could not reach " .. id:gsub("(%W)", "%%%1") .. ": (.*)%. The call did not run%. Tell the user")
	return inner or err
end

local function env_err_msg(env_id, err, code, bin)
	if code == "ENV_OFFLINE" then
		return ("could not reach %s: %s"):format(
			env_id,
			tostring(unwrap_model_offline(env_id, err) or "connection failed")
		)
	elseif code == "ENV_LOST" then
		return ("connection to %s dropped"):format(env_id)
	elseif code == "ENV_CHANGED" then
		return ("%s's configuration changed"):format(env_id)
	end
	return require("mare_lib.env_error")(env_id, err, code, { audience = "user", bin = bin })
end

--- Run `fn(cancel_token)` bounded by `deadline_ms` (from `mare.task.clock()`).
---@return boolean ok, any r1, any r2, any r3
local function with_deadline(env_id, deadline_ms, fn)
	local remaining = deadline_ms - mare.task.clock()
	if remaining <= 0 then
		return false, ("timed out waiting for %s"):format(env_id), "ENV_OFFLINE"
	end
	local tok = mare.task.token()
	local r1, r2, r3
	local timed_out = false
	local which = mare.task.select(function()
		r1, r2, r3 = fn(tok)
	end, function()
		if mare.task.sleep(math.max(1, math.floor(remaining)), tok) then
			timed_out = true
			tok:cancel()
		end
	end)
	if timed_out or which ~= 1 then
		return false, ("timed out waiting for %s"):format(env_id), "ENV_OFFLINE"
	end
	return true, r1, r2, r3
end

local function resolve_target(envs, binding, deadline_ms)
	if not (envs and envs.resolve) then
		return nil, env_err_msg(binding.env_id, nil, "ENV_NOT_DECLARED"), "ENV_NOT_DECLARED"
	end
	local ok, target, err, code = with_deadline(binding.env_id, deadline_ms, function(tok)
		return envs:resolve(nil, tok)
	end)
	if not ok then
		return nil, env_err_msg(binding.env_id, target, err), err
	end
	if not target then
		local final_code = code or "ENV_OFFLINE"
		return nil, env_err_msg(binding.env_id, err, final_code), final_code
	end
	return target, nil, nil
end

local function attach_dir(env_id, target, real, display_path, cfg, left, deadline_ms)
	local budget = math.min(cfg.max_bytes, left)
	local header = ('<directory path="%s:%s">\n'):format(env_id, display_path)
	local footer = "\n</directory>"
	if #header + #footer > left then
		return skip_note(
			env_id,
			display_path,
			("the attachments of this message would exceed %d bytes"):format(cfg.max_total_bytes)
		)
	end
	local ok, entries, lerr, lkind = with_deadline(env_id, deadline_ms, function()
		return target.fs.list(real, { strict = true })
	end)
	if not ok then
		return skip_note(env_id, display_path, env_err_msg(env_id, entries, lerr), false)
	end
	if not entries then
		if is_env_err(lkind) then
			return skip_note(env_id, display_path, env_err_msg(env_id, lerr, lkind), false)
		end
		return skip_note(env_id, display_path, tostring(lerr or "cannot list directory"))
	end
	---@cast entries mare.FsListEntries
	local names, used = {}, #header + #footer
	local trunc_note = "\n[... truncated]"
	local truncated = entries.truncated == true
	for i, e in ipairs(entries) do
		if i > 1000 then
			truncated = true
			break
		end
		local line = e.name .. (e.kind == "dir" and "/" or "")
		local add = (#names > 0 and 1 or 0) + #line
		local reserve = truncated and #trunc_note or 0
		if used + add + reserve > budget then
			truncated = true
			break
		end
		names[#names + 1] = line
		used = used + add
	end
	local body = table.concat(names, "\n")
	if truncated and used + #trunc_note <= budget then
		body = body .. trunc_note
	end
	local block = require("mare_lib").data_block("directory", { path = env_id .. ":" .. display_path }, body)
	return block, #block
end

local function sniff_check(env_id, target, real, display_path, deadline_ms)
	local ok, sn, serr, skind = with_deadline(env_id, deadline_ms, function()
		return target.fs.sniff(real)
	end)
	if not ok then
		return false, env_err_msg(env_id, sn, serr), false
	end
	if not sn then
		if is_env_err(skind) then
			return false, env_err_msg(env_id, serr, skind), false
		end
		return false, tostring(serr or "cannot inspect file"), true
	end
	---@cast sn {binary: boolean, kind: string, size: integer}
	if sn.binary then
		local ext = string.lower(string.match(display_path, "%.(%w+)$") or "")
		if IMAGE_EXT[ext] then
			return false, "image file", true
		end
		return false, "binary file", true
	end
	return true, nil, true
end

local function attach_range(env_id, target, real, base_path, raw_ref, s, e, range_label, cfg, left, deadline_ms)
	local ok_sn, sn_err, sn_hint = sniff_check(env_id, target, real, base_path, deadline_ms)
	if not ok_sn then
		return skip_note(env_id, raw_ref, sn_err, sn_hint)
	end
	local limit = math.min(cfg.max_bytes, left)
	local header = ('<file lines="%s" path="%s:%s">\n'):format(range_label, env_id, base_path)
	local footer = "\n</file>"
	if #header + #footer > left then
		return skip_note(
			env_id,
			raw_ref,
			("the attachments of this message would exceed %d bytes"):format(cfg.max_total_bytes)
		)
	end
	local ok, w, werr, wkind = with_deadline(env_id, deadline_ms, function()
		return target.fs.read_window(real, {
			offset = s,
			limit = e - s + 1,
			max_line_bytes = READ_MAX_LINE_BYTES,
			max_output_bytes = limit,
		})
	end)
	if not ok then
		return skip_note(env_id, raw_ref, env_err_msg(env_id, w, werr), false)
	end
	if not w then
		if is_env_err(wkind) then
			return skip_note(env_id, raw_ref, env_err_msg(env_id, werr, wkind), false)
		end
		if wkind == "not_text" then
			return skip_note(env_id, raw_ref, "invalid UTF-8")
		end
		return skip_note(env_id, raw_ref, tostring(werr or "cannot read file"))
	end
	---@cast w mare.FsReadWindow
	local total = w.total or 0
	if s > total and (total > 0 or s > 1) then
		return skip_note(env_id, raw_ref, ("line range %s is past end of file (%d lines)"):format(range_label, total))
	end
	local sel = w.lines or {}
	local truncated_set = {}
	if type(w.truncated_lines) == "table" then
		for _, idx in ipairs(w.truncated_lines) do
			truncated_set[idx] = true
		end
	end
	local line_cap = math.min(READ_MAX_LINE_BYTES, limit)
	local out = {}
	for i = 1, #sel do
		local line = sel[i]
		if truncated_set[i] or #line > line_cap then
			line = mare.text.cut(line, line_cap) .. " ... [line truncated]"
		end
		out[#out + 1] = tostring(s + i - 1) .. "\t" .. line
	end
	local body = table.concat(out, "\n")
	if #body > limit then
		body = mare.text.cut(body, limit) .. "\n[... truncated]"
	elseif w.truncated then
		body = body .. "\n[... truncated]"
	end
	local block =
		require("mare_lib").data_block("file", { path = env_id .. ":" .. base_path, lines = range_label }, body)
	return block, #body
end

local function attach_file(env_id, target, real, st, display_path, cfg, left, deadline_ms)
	if st.size and st.size > cfg.max_bytes then
		return skip_note(
			env_id,
			display_path,
			("%d bytes, over the %d-byte limit per file"):format(st.size, cfg.max_bytes)
		)
	end
	if st.size and st.size > left then
		return skip_note(
			env_id,
			display_path,
			("the attachments of this message would exceed %d bytes"):format(cfg.max_total_bytes)
		)
	end
	local ok_sn, sn_err, sn_hint = sniff_check(env_id, target, real, display_path, deadline_ms)
	if not ok_sn then
		return skip_note(env_id, display_path, sn_err, sn_hint)
	end
	local limit = math.min(cfg.max_bytes, left)
	local ok, data, rerr, rkind = with_deadline(env_id, deadline_ms, function()
		return target.fs.read(real, { max_bytes = limit })
	end)
	if not ok then
		return skip_note(env_id, display_path, env_err_msg(env_id, data, rerr), false)
	end
	if not data then
		if is_env_err(rkind) then
			return skip_note(env_id, display_path, env_err_msg(env_id, rerr, rkind), false)
		end
		if rkind == "too_large" then
			return skip_note(
				env_id,
				display_path,
				("%d bytes, over the %d-byte limit per file"):format(st.size or 0, cfg.max_bytes)
			)
		end
		return skip_note(env_id, display_path, tostring(rerr or "cannot read file"))
	end
	if string.find(string.sub(data, 1, 4000), "\0", 1, true) then
		local ext = string.lower(string.match(display_path, "%.(%w+)$") or "")
		return skip_note(env_id, display_path, IMAGE_EXT[ext] and "image file" or "binary file")
	end
	if not utf8.len(data) then
		return skip_note(env_id, display_path, "invalid UTF-8")
	end
	data = require("mare_lib").strip_utf8_bom(data)
	return require("mare_lib").data_block("file", { path = env_id .. ":" .. display_path }, data), #data
end

local function attach_one(ctx, has_permissions, env_id, env_info, target, binding, ref, cfg, left, deadline_ms)
	local p = ref.path
	local base_path, s, e, range_label = parse_line_range(p)
	local explicit = ref.explicit
	local function skip(why, with_read_hint)
		if not explicit then
			return nil, 0
		end
		return skip_note(env_id, p, why, with_read_hint)
	end

	local resolved = target.fs.resolve(p, binding.cwd)
	local allowed, deny_why = check_read_policy(ctx, has_permissions, env_id, env_info, binding.cwd, resolved, nil)
	if not allowed then
		return skip(deny_why)
	end
	local ok, st, serr, skind = with_deadline(env_id, deadline_ms, function()
		return target.fs.stat(resolved)
	end)
	if not ok then
		return skip(env_err_msg(env_id, st, serr), false)
	end
	if not st and is_env_err(skind) then
		return skip(env_err_msg(env_id, serr, skind), false)
	end

	local display_path = p
	local use_range = false
	if not st and base_path then
		resolved = target.fs.resolve(base_path, binding.cwd)
		local b_allowed, b_deny = check_read_policy(ctx, has_permissions, env_id, env_info, binding.cwd, resolved, nil)
		if not b_allowed then
			return skip(b_deny)
		end
		ok, st, serr, skind = with_deadline(env_id, deadline_ms, function()
			return target.fs.stat(resolved)
		end)
		if not ok then
			return skip(env_err_msg(env_id, st, serr), false)
		end
		if not st and is_env_err(skind) then
			return skip(env_err_msg(env_id, serr, skind), false)
		end
		if st then
			display_path = base_path
			use_range = true
		end
	end
	if not st then
		return skip(("no such file or directory on %s"):format(env_id))
	end
	---@cast st mare.FsStat

	local ok_r, real, rerr, rkind = with_deadline(env_id, deadline_ms, function()
		return target.fs.realpath(resolved)
	end)
	if not ok_r then
		return skip(env_err_msg(env_id, real, rerr), false)
	end
	if not real then
		if is_env_err(rkind) then
			return skip(env_err_msg(env_id, rerr, rkind), false)
		end
		real = resolved
	end
	if real ~= resolved then
		local r_allowed, r_deny = check_read_policy(ctx, has_permissions, env_id, env_info, binding.cwd, resolved, real)
		if not r_allowed then
			-- Match local refusal behaviour even when a non-explicit base path resolved to a forbidden link target.
			return skip_note(env_id, p, r_deny)
		end
	end

	if st.kind == "dir" then
		if use_range then
			return skip("not a regular file")
		end
		return attach_dir(env_id, target, real, display_path, cfg, left, deadline_ms)
	end
	if st.kind ~= "file" then
		return skip("not a regular file")
	end
	if use_range then
		return attach_range(env_id, target, real, display_path, p, s, e, range_label, cfg, left, deadline_ms)
	end
	return attach_file(env_id, target, real, st, display_path, cfg, left, deadline_ms)
end

--- Resolve and attach all `@` references in `refs` from the bound remote environment.
---@return string[] attached, integer used_bytes
function M.attach_all(ctx, has_permissions, envs, binding, refs, cfg)
	local env_id = binding.env_id
	local deadline_ms = mare.task.clock() + REMOTE_ATTACH_TIMEOUT_MS
	local seen, attached = {}, {}
	local left = cfg.max_total_bytes
	local has_any = false
	for _, ref in ipairs(refs) do
		if ref.path ~= "" then
			has_any = true
			break
		end
	end
	if not has_any then
		return attached, 0
	end

	local target, resolve_err = resolve_target(envs, binding, deadline_ms)
	if not target then
		for _, ref in ipairs(refs) do
			local p = ref.path
			if p ~= "" and not seen[p] and ref.explicit then
				seen[p] = true
				attached[#attached + 1] = skip_note(env_id, p, resolve_err, false)
			end
		end
		return attached, 0
	end

	local tinfo = target.info and target:info() or nil
	local env_home = (tinfo and type(tinfo.home) == "string" and tinfo.home ~= "") and tinfo.home or nil
	local function real_of(p)
		if not (p and p ~= "") then
			return nil
		end
		local ok_r, real = with_deadline(env_id, deadline_ms, function()
			return target.fs.realpath(p)
		end)
		if ok_r and type(real) == "string" and real ~= "" then
			return real
		end
		return nil
	end
	local env_info = {
		home = env_home,
		real_home = real_of(env_home),
		cwd = binding.cwd,
		real_cwd = real_of(binding.cwd),
	}

	for _, ref in ipairs(refs) do
		local p = ref.path
		if p ~= "" and not seen[p] then
			local block, n =
				attach_one(ctx, has_permissions, env_id, env_info, target, binding, ref, cfg, left, deadline_ms)
			left = left - n
			if block then
				seen[p] = true
				attached[#attached + 1] = block
			end
		end
	end
	return attached, cfg.max_total_bytes - left
end

return M
