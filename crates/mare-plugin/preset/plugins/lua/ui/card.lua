-- ui.card: the `ui` service's `card` method (a durable, reflowable titled markdown card in the
-- transcript, optionally persisted as a `ui/card` session record that replay.lua redraws);
-- part of the `ui` plugin, installed by ui.service.
return function(D, service)
	local ctx, U = D.ctx, D.U

	--- card(spec) — emit a durable, reflowable titled markdown card in the transcript.
	---@param spec { title: string, markdown: string, kind?: string, card_id?: string, persist?: boolean, after_entry_id?: string, meta?: table }
	function service.card(_, caller, spec)
		if type(spec) ~= "table" then
			return nil, "ui.card: spec table required"
		end
		local lib = require("mare_lib")
		local ns = lib.rpc_caller_id(caller) == nil and lib.caller_name(caller) or nil
		if ns == "" then
			ns = nil
		end
		local title = type(spec.title) == "string" and spec.title or ""
		local markdown = type(spec.markdown) == "string" and spec.markdown or ""
		local kind = type(spec.kind) == "string" and spec.kind or "info"
		local card_id = spec.card_id
		local after_entry_id = spec.after_entry_id
		if spec.persist then
			local sess = ctx:get("session")
			if not sess or not lib.callable(sess.add_record) or not lib.callable(sess.identity) then
				return nil, "ui.card: session service unavailable for persistent card"
			end
			local owner = sess:identity()
			if type(owner) ~= "string" or owner == "" then
				return nil, "ui.card: active session owner unavailable"
			end
			if after_entry_id == nil and sess.leaf then
				after_entry_id = sess:leaf()
			end
			local ok, err = pcall(sess.add_record, sess, "ui/card", {
				card_id = card_id,
				ns = ns,
				title = title,
				markdown = markdown,
				kind = kind,
				after_entry_id = after_entry_id,
				meta = spec.meta,
			}, {
				persist = true,
				sync = true,
				owner = owner,
			})
			if not ok then
				return nil, (type(err) == "table" and err.message) or err or "ui.card: failed to persist card"
			end
			local after = sess:identity()
			if after ~= owner then
				return nil, "ui.card: session owner changed before card publication"
			end
		end
		local display_title = ns and mare.i18n.t(ns, title) or title
		local block_id
		if U.connected and U.connected() then
			block_id = U.push(kind, { title = display_title, markdown = markdown })
			U.finish(block_id)
		end
		ctx.bus:emit("ui/card", {
			card_id = card_id,
			block_id = block_id,
			ns = ns,
			title = title,
			markdown = markdown,
			kind = kind,
			persistent = spec.persist == true,
			after_entry_id = after_entry_id,
			meta = spec.meta,
		})
		return block_id or true
	end
end
