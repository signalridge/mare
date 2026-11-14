-- Independent approval policy. Sandbox policy still determines what requires approval.
return {
	name = "approvals",
	provide = { "approvals" },
	optional = { "session", "commands", "context" },
	config_types = { policy = { "string", "table" } },
	config = { policy = "ask", reviewer = "user", review_timeout_ms = 30000, fallback = false, review_all = false },
	apply = function(ctx, cfg)
		local copy = require("mare_lib").copy_deep
		local policy, revision, reviewers = nil, 0, {}
		local incarnation = mare.crypto.random_hex(16)
		local selected_reviewer = mare.mode == "child" and "user" or cfg.reviewer
		local review_required = cfg.review_all or (mare.args and mare.args.approval_review_required) == true
		assert(
			math.type(cfg.review_timeout_ms) == "integer"
				and cfg.review_timeout_ms > 0
				and cfg.review_timeout_ms <= 3600000,
			"review timeout must be positive"
		)
		local function validate(value)
			if value == "ask" or value == "never" or value == "untrusted" then
				return copy(value)
			end
			if type(value) ~= "table" or value.mode ~= "granular" or type(value.categories) ~= "table" then
				error("approval policy must be ask, never, untrusted, or {mode='granular', categories={...}}")
			end
			for key in pairs(value) do
				if key ~= "mode" and key ~= "categories" then
					error("unknown approval policy field: " .. tostring(key))
				end
			end
			for key, allowed in pairs(value.categories) do
				if type(key) ~= "string" or key == "" or type(allowed) ~= "boolean" then
					error("invalid approval category")
				end
			end
			return copy(value)
		end
		local ceilings = copy(mare.args and mare.args.approval_policy_ceilings or {})
		for i, value in ipairs(ceilings) do
			ceilings[i] = validate(value)
		end
		local inherited_untrusted, inherited_never = false, false
		for _, value in ipairs(ceilings) do
			inherited_untrusted = inherited_untrusted or value == "untrusted"
			inherited_never = inherited_never or value == "never"
		end
		local default =
			validate((mare.args and mare.args.approval_policy) or rawget(mare.config, "approval_policy") or cfg.policy)
		local function changed()
			revision = revision + 1
			ctx:emit("approval/changed", { policy = copy(policy), revision = revision })
		end
		local function restore()
			local records = ctx.session and ctx.session:records("approval/policy") or {}
			local last = records[#records]
			policy = validate((mare.args and mare.args.approval_policy) or (last and last.policy) or default)
			changed()
		end
		local function set(value)
			value = validate(value)
			-- Commit before changing effective state. Failed writes cannot authorize anything.
			if ctx.session then
				local ok, err = ctx.session:record("approval/policy", { policy = value }, { persist = true })
				if not ok then
					error("approval policy could not be saved: " .. tostring(err))
				end
			end
			policy = value
			changed()
			return copy(policy)
		end
		restore()
		ctx:on("session/loaded", restore)
		ctx:on("session/new", function()
			policy = copy(default)
			changed()
		end)
		ctx:on("option/changed", function(ev)
			if ev.name == "approval_policy" then
				set(ev.value)
			end
		end)
		local function gate(category)
			for _, ceiling in ipairs(ceilings) do
				if ceiling == "never" or (type(ceiling) == "table" and ceiling.categories[category] ~= true) then
					return {
						decision = "deny",
						reason = "inherited approval policy rejects this category",
						source = "approval-policy",
					}
				end
			end
			if policy == "never" then
				return {
					decision = "deny",
					reason = "approval policy never rejects this request",
					source = "approval-policy",
				}
			end
			if type(policy) == "table" and policy.categories[category] ~= true then
				return {
					decision = "deny",
					reason = "approval policy disables category " .. category,
					source = "approval-policy",
				}
			end
		end
		local function valid_review(value)
			if type(value) ~= "table" or (value.decision ~= "allow" and value.decision ~= "deny") then
				return false
			end
			if value.reason ~= nil and type(value.reason) ~= "string" then
				return false
			end
			for key in pairs(value) do
				if key ~= "decision" and key ~= "reason" then
					return false
				end
			end
			return true
		end
		local function check_admission(cancel)
			if selected_reviewer == "user" then
				return true
			end
			local entry = reviewers[selected_reviewer]
			if not entry then
				return nil, "automatic approval reviewer unavailable"
			end
			if entry.admit then
				local ok, admitted, reason = pcall(entry.admit, cancel)
				if not ok then
					return nil, tostring(admitted)
				end
				if admitted ~= true then
					return nil, tostring(reason or "automatic approval reviewer admission failed")
				end
			end
			return true
		end
		local function deadline(cancel)
			if not mare.task.sleep(cfg.review_timeout_ms, cancel) then
				return "cancelled"
			end
			return "timeout"
		end
		local function admit(cancel)
			if cancel and cancel:is_cancelled() then
				return nil, "automatic approval admission cancelled"
			end
			local _, ok, reason = mare.task.select(function()
				return check_admission(cancel)
			end, function()
				return nil, "automatic approval admission " .. deadline(cancel)
			end)
			if cancel and cancel:is_cancelled() then
				return nil, "automatic approval admission cancelled"
			end
			return ok, reason
		end
		local function decide(category, action, answer, cancel)
			assert(type(category) == "string" and category ~= "", "approval category required")
			if cancel and cancel:is_cancelled() then
				return { decision = "deny", reason = "approval cancelled", source = "cancelled", outcome = "cancelled" }
			end
			local blocked = gate(category)
			if action.info and action.info.permission_request then
				blocked = blocked or gate("request_permissions")
			end
			for _, extra in ipairs(action.verdict and action.verdict.categories or {}) do
				blocked = blocked or gate(extra)
			end
			if blocked then
				return blocked
			end
			if selected_reviewer == "user" then
				return answer()
			end
			local entry = reviewers[selected_reviewer]
			local reviewed_at = revision
			local result
			if not entry then
				result = {
					decision = "unavailable",
					reason = "automatic approval reviewer unavailable",
					source = "reviewer",
				}
			else
				-- Each reviewer gets a detached snapshot, never the pipeline's execution arguments.
				local which, ok, value = mare.task.select(function()
					local admitted, reason = check_admission(cancel)
					if not admitted then
						return false, reason
					end
					if cancel and cancel:is_cancelled() then
						return false, "approval cancelled"
					end
					if reviewers[selected_reviewer] ~= entry or revision ~= reviewed_at then
						return false, "approval policy or reviewer changed during admission"
					end
					return pcall(entry.review, copy(action), cancel)
				end, function()
					return deadline(cancel)
				end)
				if which == 2 then
					result = {
						decision = "deny",
						reason = "automatic approval review " .. tostring(ok),
						source = "reviewer",
						outcome = ok,
					}
				elseif not ok or not valid_review(value) then
					result = {
						decision = "unavailable",
						reason = "invalid automatic approval review result",
						source = "reviewer",
					}
				else
					result = { decision = value.decision, reason = value.reason, source = "reviewer" }
				end
				if reviewers[selected_reviewer] ~= entry or revision ~= reviewed_at then
					result = {
						decision = "deny",
						reason = "approval policy or reviewer changed during review",
						source = "reviewer",
					}
				end
			end
			if cancel and cancel:is_cancelled() then
				return { decision = "deny", reason = "approval cancelled", source = "cancelled", outcome = "cancelled" }
			end
			ctx:emit("approval/review-result", {
				category = category,
				snapshot = action.call and action.call.snapshot,
				result = mare.text.redact(copy(result)),
			})
			-- Fallback is only for reviewer unavailability, never for a rejection or timeout.
			if result.decision == "unavailable" and cfg.fallback then
				return answer()
			end
			return result
		end
		local function request(category, action, answer, cancel)
			local captured = revision
			local function record(kind, value)
				if ctx.session then
					local ok, err = ctx.session:record(kind, value)
					if not ok then
						error("approval audit could not be saved: " .. tostring(err))
					end
				end
			end
			local id = mare.crypto.random_hex(16)
			record("approval/asked", {
				id = id,
				category = category,
				call_id = action.call and action.call.id,
				snapshot = action.call and action.call.snapshot,
			})
			local ok, result = pcall(decide, category, action, answer, cancel)
			if not ok then
				result = { decision = "unavailable", reason = tostring(result), source = "error" }
			end
			local outcomes = {
				allow = true,
				allow_session = true,
				allow_amend = true,
				deny = true,
				abort = true,
				unavailable = true,
			}
			if type(result) ~= "table" or not outcomes[result.decision] then
				result = { decision = "unavailable", reason = "invalid approval answer", source = "error" }
			end
			if captured ~= revision then
				result =
					{ decision = "deny", reason = "approval policy changed while waiting", source = "approval-policy" }
			end
			if cancel and cancel:is_cancelled() then
				result =
					{ decision = "deny", reason = "approval cancelled", source = "cancelled", outcome = "cancelled" }
			end
			record("approval/decided", { id = id, category = category, result = result })
			return result
		end
		ctx:provide("approvals", {
			delegation_services = function()
				return { "approvals" }
			end,
			review_required = function()
				return review_required
			end,
			inheritance = function()
				local out = copy(ceilings)
				out[#out + 1] = copy(policy)
				return out
			end,
			policy = function()
				return copy(policy)
			end,
			version = function()
				return incarnation .. ":" .. tostring(revision)
			end,
			revision = function()
				return revision
			end,
			set = function(_, _, value)
				return set(value)
			end,
			gate = function(_, _, category)
				return gate(category)
			end,
			request = function(_, _, category, action, answer, cancel)
				return request(category, action, answer, cancel)
			end,
			admit = function(_, _, cancel)
				return admit(cancel)
			end,
			register_reviewer = function(_, caller, name, review, opts)
				assert(type(name) == "string" and name ~= "user" and type(review) == "function", "invalid reviewer")
				assert(not reviewers[name], "reviewer already registered")
				assert(
					not opts or not opts.admit or type(opts.admit) == "function",
					"reviewer admission must be a function"
				)
				local entry = { review = review, admit = opts and opts.admit }
				reviewers[name] = entry
				changed()
				local function remove()
					if reviewers[name] == entry then
						reviewers[name] = nil
						changed()
					end
				end
				caller:on_dispose(remove)
				return remove
			end,
		})
		-- Untrusted is conservative: only declared read operations bypass an extra ask.
		-- Explicit deny votes elsewhere still win; no tool/provider names are special.
		ctx:on("tool/before", function(_, info)
			if
				(review_required or policy == "untrusted" or inherited_untrusted)
				and (review_required or not info or info.side_effect ~= "read" or info.unconfined)
			then
				return { decision = "ask", reason = "approval policy requires review" }
			end
		end)
		ctx:on("request/ready", function()
			if review_required then
				local ok, reason = admit()
				if not ok then
					return { decision = "deny", reason = reason }
				end
			end
		end)
		require("mare_lib").prompt_section(ctx, {
			name = "approval-policy",
			order = 10011,
			interpolate = false,
			text = function()
				local name = type(policy) == "table" and "granular" or policy
				return "Approval policy: "
					.. name
					.. (#ceilings > 0 and ("; inherited constraints: " .. mare.json.encode(ceilings)) or "")
					.. (review_required and "; every tool call requires review" or "")
					.. ". "
					.. (
						(policy == "never" or inherited_never)
							and "Prompts are disabled; operations requiring approval are rejected. Do not request sandbox escalation."
						or "Approval requests require an available answerer and may be refused."
					)
			end,
		})
		ctx:with_service("commands", function(commands)
			commands:register("approval", {
				description = "Independent approval policy: ask / never / untrusted",
				run = function(args)
					args = (args or ""):match("^%s*(.-)%s*$")
					if args == "" then
						mare.ui.notify("Approval policy: " .. mare.json.encode(policy), "info")
					else
						set(args)
					end
				end,
			})
		end)
	end,
}
