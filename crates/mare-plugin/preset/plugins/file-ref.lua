-- file-ref: `@path` completion in the editor and the `file_ref` search service behind it (one
-- index, lua/file-ref/index.lua); referenced files are attached to the prompt.
-- `@"path with spaces"` quotes a path. A reference that can't be
-- attached (missing, too large, binary, denied, over the total budget) is never dropped silently:
-- a one-line note says why and points at the read tool.
return {
	name = "file-ref",
	-- `policy` decides whether a referenced file may be read
	inject = { "policy" },
	provide = { "file_ref" },
	config_schema = {
		max_bytes = { type = "integer", default = 100 * 1024, desc = "Byte cap per referenced file." },
		max_total_bytes = {
			type = "integer",
			default = 256 * 1024,
			desc = "Byte cap of all files of one message together.",
		},
		limit = { type = "integer", default = 30, desc = "Completion items." },
		refresh_ms = {
			type = "integer",
			default = 1000,
			desc = "The file index checks for changes at most this often.",
		},
	},
	apply = function(ctx, cfg)
		-- the optional permissions and environments services, read on each call
		local svc = require("mare_lib").followers(ctx, { "permissions", "environments" })
		local T = mare.i18n.bind("file-ref")
		local function active_binding()
			local envs = svc.environments
			if not (envs and envs.child_binding) then
				return nil
			end
			local b = envs:child_binding()
			if type(b) == "table" and type(b.env_id) == "string" and b.env_id ~= "" and b.env_id ~= "local" then
				return b
			end
			return nil
		end
		local completion_notice_env = nil
		ctx:on("environments/bound", function()
			completion_notice_env = nil
		end)
		-- one index for the completion and the service, so both rank the same; built on the first
		-- search and again after the workspace directories change
		local index = nil
		local function search(query, limit)
			index = index or require("file-ref.index")(cfg.refresh_ms)
			return index(query, limit)
		end
		ctx:on("workspace/changed", function()
			index = nil
		end)

		local FileRef = require("cordis").class("FileRefService", mare.Service)
		function FileRef:constructor(owner)
			FileRef.super.constructor(self, owner, "file_ref")
		end
		function FileRef:search(query, opts)
			if active_binding() then
				return { data = mare.json.array({}), truncated = false }
			end
			local found = search(query, opts and opts.limit or cfg.limit)
			return { data = mare.json.array(found.data), truncated = found.truncated }
		end
		ctx:plugin(FileRef)

		ctx:inject({ "ui" }, function(sub)
			sub.ui:completion_register({
				name = "files",
				triggers = { "@" },
				min_prefix = 0,
				score_offset = 5,
				enabled = function(ev)
					if (ev.shell_mode and not ev.force) or string.sub(ev.token or "", 1, 1) ~= "@" then
						return false
					end
					local b = active_binding()
					if b then
						if completion_notice_env ~= b.env_id then
							completion_notice_env = b.env_id
							if mare.ui and mare.ui.connected and mare.ui.connected() and mare.ui.notify then
								pcall(
									mare.ui.notify,
									T(
										"@ completion is off on {env} — type a path to attach it from {env}",
										{ env = b.env_id }
									),
									"info"
								)
							end
						end
						return false
					end
					return true
				end,
				complete = function(ev)
					local tok = ev.token or ""
					local open_q = string.match(tok, "^@([\"'])")
					local raw = open_q and string.sub(tok, 3) or string.sub(tok, 2)
					local q = open_q and string.gsub(raw, "\\([\\" .. open_q .. "])", "%1") or raw
					local matched = search(q, cfg.limit).data
					local unclosed_quote = false
					if open_q then
						unclosed_quote = true
						local j = 1
						while j <= #raw do
							local ch = string.sub(raw, j, j)
							if ch == "\\" and j < #raw then
								local nxt = string.sub(raw, j + 1, j + 1)
								if nxt == open_q or nxt == "\\" then
									j = j + 2
								else
									j = j + 1
								end
							elseif ch == open_q then
								unclosed_quote = false
								break
							else
								j = j + 1
							end
						end
					end
					local function format_ref(p)
						local needs_quotes = string.find(p, "%s") ~= nil
							or string.find(p, '"', 1, true) ~= nil
							or string.find(p, "'", 1, true) ~= nil
						if not needs_quotes then
							return "@" .. p, false
						end
						local escaped = string.gsub(p, "\\", "\\\\")
						if not string.find(p, '"', 1, true) then
							return '@"' .. escaped .. '"', true
						end
						if not string.find(p, "'", 1, true) then
							return "@'" .. escaped .. "'", true
						end
						return '@"' .. string.gsub(escaped, '"', '\\"') .. '"', true
					end
					local items = {}
					for _, m in ipairs(matched) do
						local p, is_dir = m.path, m.is_directory
						local ref, quoted = format_ref(p)
						items[#items + 1] = {
							label = ref,
							insert = ref .. (is_dir and "" or " "),
							cursor_offset = (quoted and is_dir) and (#ref - 1) or nil,
							consume_trailing = unclosed_quote and open_q or nil,
							icon = ui.file_icon(p),
							style = ui.filetype_style(p),
						}
					end
					return items
				end,
			})
		end)

		--- the `@` references of `text`, in order: { path = ..., explicit = bool }
		local function refs_of(text)
			local out, i = {}, 1
			text = " " .. text
			while true do
				local s, e = string.find(text, "%s@", i)
				if not s then
					break
				end
				local q = string.sub(text, e + 1, e + 1)
				if q == '"' or q == "'" then
					local buf, j, close = {}, e + 2, nil
					while j <= #text do
						local ch = string.sub(text, j, j)
						if ch == "\\" and j < #text then
							local nxt = string.sub(text, j + 1, j + 1)
							if nxt == q or nxt == "\\" then
								buf[#buf + 1] = nxt
								j = j + 2
							else
								buf[#buf + 1] = ch
								j = j + 1
							end
						elseif ch == q then
							close = j
							break
						else
							buf[#buf + 1] = ch
							j = j + 1
						end
					end
					if close then
						out[#out + 1] = { path = table.concat(buf), explicit = true }
						i = close + 1
					else
						local word = string.match(text, "^[^%s]+", e + 1)
						if word then
							local p = string.gsub(word, "[,.;:!?)]+$", "")
							local explicit = p:find("[/\\]") ~= nil or p:sub(1, 1) == "." or p:find(".", 1, true) ~= nil
							out[#out + 1] = { path = p, explicit = explicit }
						end
						i = e + 1 + #(word or "")
					end
				else
					local word = string.match(text, "^[^%s]+", e + 1)
					if word then
						local p = string.gsub(word, "[,.;:!?)]+$", "")
						local explicit = p:find("[/\\]") ~= nil or p:sub(1, 1) == "." or p:find(".", 1, true) ~= nil
						out[#out + 1] = { path = p, explicit = explicit }
					end
					i = e + 1 + #(word or "")
				end
			end
			return out
		end

		local function local_access_entry(target)
			local ok_r, resolved = pcall(mare.fs.resolve_path, target)
			if ok_r and type(resolved) == "table" and resolved.logical and resolved.physical then
				return {
					kind = "file",
					op = "read",
					path = resolved.logical,
					logical = resolved.logical,
					physical = resolved.physical,
					identity = resolved.identity,
					recursive = false,
				}
			end
			local logical = mare.fs.resolve(target)
			return {
				kind = "file",
				op = "read",
				path = logical,
				logical = logical,
				physical = logical,
				recursive = false,
			}
		end

		local function check_read_policy(target)
			---@param spec mare.SandboxSpec
			local function sandbox_allows(spec)
				local okc, allowed_sb, reason = pcall(mare.proc.sandbox.check, "read", target, spec, mare.cwd)
				if not okc then
					return false, tostring(allowed_sb)
				end
				if not allowed_sb then
					return false, tostring(reason or "denied by sandbox policy")
				end
				return true
			end
			local okp, verdict = pcall(function()
				return ctx.policy:decide(
					"tool/before",
					table.pack({
						id = "file-ref",
						name = "read",
						arguments = { path = target },
						cwd = mare.cwd,
					}, {
						side_effect = "read",
						read_only = true,
						unconfined = false,
						access_state = "declared",
						access = { local_access_entry(target) },
					}, nil)
				)
			end)
			if not okp or type(verdict) ~= "table" then
				return false, tostring(verdict)
			end
			if verdict.decision ~= "allow" then
				return false, verdict.reason or "denied by permissions policy"
			end
			if svc.permissions and not verdict.authority_approved then
				return false, "permissions provider did not adjudicate read access"
			end
			local policies = {}
			local cur_spec, cur_snapshot = mare.proc.sandbox.snapshot_current()
			local cur = (cur_snapshot and cur_snapshot ~= false) and cur_snapshot or nil
			---@type mare.SandboxSpec?
			local policy = verdict.sandbox_grant or cur
			if policy ~= nil then
				local okp_sb, err = sandbox_allows(policy)
				if not okp_sb then
					return false, err
				end
				policies[#policies + 1] = policy
			end
			if
				verdict.sandbox_grant ~= nil
				and cur ~= nil
				and type(cur_spec) == "table"
				and (cur_spec.restrict_read or (cur_spec.deny_read and #cur_spec.deny_read > 0))
			then
				local okc_sb, err = sandbox_allows(cur)
				if not okc_sb then
					return false, err
				end
				policies[#policies + 1] = cur
			end
			for _, sb in ipairs(verdict.sandboxes or {}) do
				---@cast sb mare.SandboxSpec
				local oksb, err = sandbox_allows(sb)
				if not oksb then
					return false, err
				end
				policies[#policies + 1] = sb
			end
			return true, nil, policies
		end

		--- (block, bytes) for one reference; a note instead of the contents when it can't be attached
		local function attach(p, left, explicit)
			local function skip(why)
				if not explicit then
					return nil, 0
				end
				return ("[@%s not attached: %s — use the read tool if it is needed]"):format(p, why), 0
			end
			local allowed, deny_why, policies = check_read_policy(p)
			if not allowed then
				return skip(deny_why)
			end
			local ok, st = pcall(mare.fs.stat, p)
			if not ok then
				return skip(tostring(st))
			end
			if not st then
				return skip("no such file or directory")
			end
			local ok_real, real = pcall(mare.fs.realpath, p)
			local target = (ok_real and type(real) == "string" and real ~= "") and real or p
			if target ~= p then
				local r_allowed, r_why, r_policies = check_read_policy(target)
				if not r_allowed then
					return skip(r_why)
				end
				policies = r_policies
			end
			if st.kind == "dir" then
				local budget = math.min(cfg.max_bytes, left)
				local header = ('<directory path="%s">\n'):format(p)
				local footer = "\n</directory>"
				if #header + #footer > left then
					return skip(("the attachments of this message would exceed %d bytes"):format(cfg.max_total_bytes))
				end
				local okl, list, list_err = pcall(mare.fs.list, target, {
					no_follow = true,
					policies = policies,
					cwd = mare.cwd,
					max_entries = 1000,
				})
				if not okl or not list then
					return skip(tostring(okl and list_err or list))
				end
				local names, used = {}, #header + #footer
				local trunc_note = "\n[... truncated]"
				local truncated = list.truncated == true
				for _, e in ipairs(list) do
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
				local block = require("mare_lib").data_block("directory", { path = p }, body)
				return block, #block
			end
			if st.kind ~= "file" then
				return skip("not a regular file")
			end
			if st.size > cfg.max_bytes then
				return skip(("%d bytes, over the %d-byte limit per file"):format(st.size, cfg.max_bytes))
			end
			if st.size > left then
				return skip(("the attachments of this message would exceed %d bytes"):format(cfg.max_total_bytes))
			end
			-- a read the policy denies raises: one bad reference never aborts the message
			local limit = math.min(cfg.max_bytes, left)
			local okr, data, err = pcall(mare.fs.read, target, {
				max_bytes = limit,
				no_follow = true,
				policies = policies,
				cwd = mare.cwd,
			})
			if not okr or not data then
				return skip(tostring(okr and err or data))
			end
			if string.find(string.sub(data, 1, 4000), "\0", 1, true) then
				return skip("binary file")
			end
			if not utf8.len(data) then
				return skip("invalid UTF-8")
			end
			data = require("mare_lib").strip_utf8_bom(data)
			return require("mare_lib").data_block("file", { path = p }, data), #data
		end

		-- attach referenced files' contents to the user message
		local function transform(msg)
			local seen, attached = {}, {}
			local unescape_peer = { quot = '"', apos = "'", lt = "<", gt = ">", amp = "&" }
			local mention_only = msg.source == "peer"
				or msg.source == "untrusted"
				or (msg.source ~= nil and not svc.permissions)
			if mention_only then
				for _, block in ipairs(msg.content or {}) do
					if block.type == "text" and type(block.text) == "string" then
						local texts = {}
						if msg.source == "peer" and msg.peer_message == true then
							for body in string.gmatch(block.text, "<peer%-message [^>]*>(.-)</peer%-message>") do
								texts[#texts + 1] = string.gsub(body, "&([a-z]+);", unescape_peer)
							end
							local outside = string.gsub(block.text, "<peer%-message [^>]*>.-</peer%-message>", " ")
							texts[#texts + 1] = outside
						else
							texts[#texts + 1] = block.text
						end
						for _, t in ipairs(texts) do
							for _, ref in ipairs(refs_of(t)) do
								local p = ref.path
								if p ~= "" and not seen[p] then
									seen[p] = true
									attached[#attached + 1] = { type = "mention", path = p }
								end
							end
						end
					end
				end
				for _, m in ipairs(attached) do
					table.insert(msg.content, m)
				end
				return msg
			end
			local text = msg.content[1] and msg.content[1].text or ""
			local binding = active_binding()
			if binding then
				local attached_remote = require("file-ref.remote").attach_all(
					ctx,
					svc.permissions ~= nil,
					svc.environments,
					binding,
					refs_of(text),
					cfg
				)
				if #attached_remote > 0 then
					table.insert(msg.content, { type = "text", text = table.concat(attached_remote, "\n\n") })
				end
				return msg
			end
			local left = cfg.max_total_bytes
			for _, ref in ipairs(refs_of(text)) do
				local p = ref.path
				if p ~= "" and not seen[p] then
					local block, n = attach(p, left, ref.explicit)
					left = left - n
					if block then
						seen[p] = true
						attached[#attached + 1] = block
					end
				end
			end
			if #attached > 0 then
				table.insert(msg.content, { type = "text", text = table.concat(attached, "\n\n") })
			end
			return msg
		end
		-- input/transform is a bus waterfall (`function(msg, ev)` with `ev.next(msg)`)
		ctx:on("input/transform", function(msg, ev)
			msg = transform(msg)
			return ev.next(msg)
		end)
	end,
}
