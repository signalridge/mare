-- A replacement `session` service whose listing fails with a secret-looking message (peers.rs).
-- MARKER (a path) is prepended by the test.
return {
	name = "session",
	override = true,
	provide = { "session" },
	apply = function(ctx)
		local all = {
			{
				id = "11111111-0000-0000-0000-000000000001",
				path = "/stub/first.jsonl",
				title = "22222222-0000-0000-0000-000000000002",
			},
			{ id = "22222222-0000-0000-0000-000000000002", path = "/stub/second.jsonl", title = "shared-name" },
			{ id = "11111111-9999-0000-0000-000000000003", path = "/stub/third.jsonl", title = "other" },
		}
		local cur = all[1]
		local impl = {
			record = function()
				return true
			end,
			commit = function()
				return true
			end,
			append_compaction = function()
				return true
			end,
			append_prune = function()
				return true
			end,
			records = function()
				return {}
			end,
			set_sandbox_mode = function(_, spec)
				return mare.proc.sandbox.set_current(spec)
			end,
			info = function()
				return { id = cur.id, path = cur.path, count = 0 }
			end,
			available = function()
				return true
			end,
			switching = function()
				return false
			end,
			child = function()
				return nil
			end,
			children = function()
				return {}
			end,
			short_id = function(_, id)
				return id
			end,
			open_transcript = function() end,
			new = function()
				return cur
			end,
			list = function()
				mare.fs.write(MARKER, "hit")
				error("SECRET-MARKER-7f3 at /secret/index/path", 0)
			end,
			load = function(_, path)
				for _, s in ipairs(all) do
					if s.path == path then
						cur = s
					end
				end
			end,
			fork = function()
				return cur
			end,
			entries = function()
				return {}
			end,
			leaf = function()
				return nil
			end,
			path_to = function()
				return {}
			end,
			set_leaf = function()
				return true
			end,
			set_name = function()
				return true
			end,
			rename = function()
				return cur
			end,
			label = function()
				return cur
			end,
			archive = function()
				return cur
			end,
			unarchive = function(_, id)
				return { id = id, archived = false }
			end,
			delete = function(_, id)
				return { deleted_id = id }
			end,
			rewind = function()
				return cur
			end,
			rewind_conversation = function()
				return true
			end,
			transition = function()
				return { status = "rejected", error = "unsupported" }
			end,
			persist_message = function()
				return "mock-msg"
			end,
			record_tool_state = function()
				return "mock-ts"
			end,
			record_request = function()
				return "mock-req"
			end,
			record_request_end = function()
				return "mock-req-end"
			end,
			record_request_aborted = function()
				return "mock-req-abort"
			end,
		}
		local Session = require("cordis").class("Session", mare.Service)
		function Session:constructor(c)
			Session.super.constructor(self, c, "session")
		end
		-- every contract method on the class, `new` included (cordis-lua constructs a class whose
		-- method is named `new`, b74525e9)
		for name, fn in pairs(impl) do
			Session[name] = fn
		end
		ctx:plugin(Session)
	end,
}
