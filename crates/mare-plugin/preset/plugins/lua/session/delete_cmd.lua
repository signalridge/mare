-- session.delete_cmd: implementation of /delete; extracted from session.commands.
local T = mare.i18n.bind("session")

return function(D, args, session_svc, error_message, refuse_busy)
	local ctx, S, session = D.ctx, D.S, D.session
	local function rollback_delete(path, err)
		local msg = tostring(type(err) == "table" and err.message or err)
		local rok, rerr = pcall(D.lifecycle.load_file, path, nil, { skip_policy = true })
		if not rok then
			ui.notify(
				T("Session not deleted: {err} (rollback failed: {rollback_err})", {
					err = msg,
					rollback_err = tostring(rerr),
				}),
				"warning"
			)
		else
			ui.notify(T("Session not fully deleted: {err}", { err = msg }), "warning")
		end
	end
	ctx:spawn(function()
		local requested = (args or ""):match("^%s*(.-)%s*$")
		if requested ~= "" then
			local ok, resolved = pcall(mare.fs.resolve, requested)
			local path = ok and resolved and mare.store.resolve_path(resolved) or nil
			if not path then
				ui.notify(T("Session file not found: {path}", { path = requested }), "warning")
				return
			end
			local current = S.path and mare.store.resolve_path(mare.fs.resolve(S.path))
			if not current or mare.store.plain_path(path) ~= mare.store.plain_path(current) then
				if
					not ui.confirm(T("Delete session file {path} permanently?", { path = ("%q"):format(path) }), false)
				then
					return
				end
				local deleted, err = pcall(session.delete, session, ctx, path)
				if deleted then
					ui.notify(T("Deleted session file {path}", { path = path }))
				else
					ui.notify(
						T("Session not fully deleted: {err}", {
							err = tostring(type(err) == "table" and err.message or err),
						}),
						"warning"
					)
				end
				return
			end
		end
		if not S.path or not mare.fs.exists(S.path) then
			ui.notify(T("Nothing saved to delete"))
			return
		end
		local p, id = S.path, S.id
		local was_busy = ctx.agent:activity().busy or D.store.turn_active()
		if was_busy and not ui.connected() then
			refuse_busy("/delete")
			return
		end
		local prompt = was_busy and T("A turn is running. Interrupt it and delete this session permanently?")
			or T("Delete this session permanently?")
		if not ui.confirm(prompt, false) then
			return
		end
		local now_busy = ctx.agent:activity().busy or D.store.turn_active()
		if not was_busy and now_busy then
			refuse_busy("/delete")
			return
		end
		local pending_ok, pending_res = pcall(D.store.requests_pending, id)
		if not pending_ok then
			ui.notify(T("Session not deleted: {err}", { err = error_message(pending_res) }), "warning")
			return
		end
		if now_busy or pending_res or (D.store.has_active_writes and D.store.has_active_writes()) then
			if ctx.agent:activity().busy then
				local aborted, abort_err = pcall(ctx.agent.cancel, ctx.agent)
				if not aborted then
					ui.notify(T("Session not deleted: {err}", { err = error_message(abort_err) }), "warning")
					return
				end
			end
			local dok, drained, why = pcall(D.store.drain_side, function()
				return D.store.turn_active()
			end, id, false)
			if not dok then
				ui.notify(T("Session not deleted: {err}", { err = error_message(drained) }), "warning")
				return
			end
			if not drained then
				ui.notify(T("Session not deleted: {err}", { err = tostring(why) }), "warning")
				return
			end
			if D.store.drain_accepted_writes then
				D.store.drain_accepted_writes()
			end
			if S.id ~= id or S.path ~= p then
				ui.notify(T("Session not deleted: the active session changed"), "warning")
				return
			end
			if D.store.turn_active() then
				ui.notify(T("Session not deleted: a turn is still running or ending"), "warning")
				return
			end
		end
		local svc = session_svc()
		if ctx.kernel:session_capacity() == "multi" then
			-- In multi-runtime mode, `svc:close(id)` shuts down this host/VM, so require
			-- an idle session, arm the delete barrier while holding the switch lease, and
			-- remove the files while the VM is still alive. Failed deletes disarm the
			-- barrier and roll back cleanly without destroying the active runtime.
			local ok, err
			do
				local lease_ok, lease = pcall(D.store.begin_switch)
				if not lease_ok then
					ui.notify(
						T("Session not deleted: {err}", {
							err = tostring(type(lease) == "table" and lease.message or lease),
						}),
						"warning"
					)
					return
				end
				local _lease_guard <close> = lease
				local prep_ok, prepared, prep_err = pcall(D.store.begin_delete, id)
				if not prep_ok or not prepared then
					local msg = not prep_ok and prepared or prep_err
					ui.notify(
						T("Session not deleted: {err}", {
							err = tostring(type(msg) == "table" and msg.message or msg),
						}),
						"warning"
					)
					return
				end
				local del_ok, del_res, del_err = pcall(D.metadata.delete_and_emit, p, id)
				if del_ok and del_res then
					ok = true
				else
					ok = false
					err = not del_ok and del_res or del_err
				end
			end
			if ok then
				ui.clear()
				ui.notify(T("Deleted session"))
				local close_ok, close_err = pcall(svc.close, svc, id)
				if not close_ok then
					ui.notify(
						T("Deleted session, but failed to unload runtime: {err}", {
							err = tostring(type(close_err) == "table" and close_err.message or close_err),
						}),
						"warning"
					)
				end
			else
				D.store.cancel_delete()
				rollback_delete(p, err)
			end
			return
		end
		-- Explicitly close first via the session service / orchestrator: `session.delete`
		-- never switches implicitly and cannot remove an open session journal while this
		-- process holds its lock.
		local switched, serr = pcall(svc.close, svc, id)
		if not switched then
			ui.notify(
				T("Session not deleted: {err}", {
					err = tostring(type(serr) == "table" and serr.message or serr),
				}),
				"warning"
			)
			return
		end
		local ok, err = pcall(session.delete, session, ctx, p or id)
		if ok then
			ui.notify(T("Deleted session"))
		else
			-- Rollback bypasses `session/before-switch` policy (`skip_policy` is internal to
			-- the built-in session provider and intentionally not exposed on `session.load`).
			rollback_delete(p, err)
		end
	end)
end
