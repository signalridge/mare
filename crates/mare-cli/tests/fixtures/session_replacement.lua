return {
  name = "session", override = true, provide = { "session" },
  apply = function(ctx)
    local all, cur, n = {}, nil, 0
    local function open(prefix)
      n = n + 1
      cur = { id = prefix .. n, path = "/stub/" .. prefix .. n .. ".jsonl" }
      all[#all + 1] = cur
    end
    open("stub-")
    if mare.mode == "child" then
      cur.id = mare.args.session_id or "missing-child-session-id"
    end
    local impl = {
      record = function() return true end,
      commit = function() return true end,
      append_compaction = function() return true end,
      append_prune = function() return true end,
      records = function() return {} end,
      set_sandbox_mode = function(_, spec) return mare.proc.sandbox.set_current(spec) end,
      info = function() return { id = cur.id, session_epoch = cur.id .. "#0:0", path = cur.path, count = 0 } end,
      available = function() return true end,
      switching = function() return false end,
      child = function() return nil end,
      children = function() return {} end,
      short_id = function(_, id) return id end,
      load_transcript = function() end,
      create = function()
        open("stub-")
        return { session_id = cur.id, session_epoch = cur.id .. "#0:0", cwd = mare.cwd, path = cur.path, loaded = true, created_at = 0, updated_at = 0 }
      end,
      close = function() return {} end,
      get = function()
        return { session_id = cur.id, session_epoch = cur.id .. "#0:0", cwd = mare.cwd, path = cur.path, loaded = true, created_at = 0, updated_at = 0 }
      end,
      list = function()
        local out = {}
        for i, s in ipairs(all) do
          out[i] = {
            session_id = s.id,
            session_epoch = (s.id == cur.id) and (s.id .. "#0:0") or nil,
            cwd = mare.cwd,
            path = s.path,
            loaded = (s.id == cur.id),
            created_at = 0,
            updated_at = 0,
          }
        end
        return { data = out }
      end,
      load = function(_, opts)
        for _, s in ipairs(all) do
          if s.id == (opts and opts.session_id) or s.path == (opts and opts.path) then cur = s end
        end
        return { session_id = cur.id, session_epoch = cur.id .. "#0:0", cwd = mare.cwd, path = cur.path, loaded = true, created_at = 0, updated_at = 0 }
      end,
      fork = function()
        open("fork-")
        return { session_id = cur.id, session_epoch = cur.id .. "#0:0", cwd = mare.cwd, path = cur.path, loaded = true, created_at = 0, updated_at = 0 }
      end,
      entries = function() return { { id = "e1", type = "message", from = cur.id } } end,
      list_items = function() return { data = { { item_id = "e1", entry_id = "e1", type = "assistant_message", session_id = cur.id } }, leaf_id = "e1" } end,
      add_record = function() return { record_id = "r1", durable = false } end,
      list_records = function() return { data = {} } end,
      leaf = function() return "e1" end,
      entry_id = function() return nil end,
      id_of = function() return nil end,
      file_changes = function() return {} end,
      path_to = function() return {} end,
      set_leaf = function() return true end,
      hold = function() return function() end end,
      switching = function() return false end,
      set_name = function() return true end,
      update = function(_, name)
        cur.name = name
        return { session_id = cur.id, session_epoch = cur.id .. "#0:0", name = cur.name, cwd = mare.cwd, path = cur.path, loaded = true, created_at = 0, updated_at = 0 }
      end,
      label_item = function() return { item_id = "e1" } end,
      archive = function() return {} end,
      unarchive = function() return {} end,
      delete = function() return {} end,
      rewind = function() return { session_id = cur.id, session_epoch = cur.id .. "#0:0", cwd = mare.cwd, path = cur.path, loaded = true, leaf_id = "e1", created_at = 0, updated_at = 0 } end,
      rewind_conversation = function() return true end,
      transition = function() return { status = "rejected", error = "unsupported" } end,
      persist_message = function() return "mock-msg" end,
      record_tool_state = function() return "mock-ts" end,
      record_request = function() return "mock-req" end,
      record_request_end = function() return "mock-req-end" end,
      record_request_aborted = function() return "mock-req-abort" end,
      baseline_cut = function() return { parts = {} } end,
      snapshot = function() return { session_id = cur.id, path = cur.path, leaf = "e1" } end,
      snapshot_context = function() return { entries = {}, message_count = 0 } end,
      search = function() return { data = {}, generation = "g0", incomplete = false } end,
      search_items = function() return { data = {}, generation = "g0", incomplete = false } end,
      get_item = function() return {} end,
      trace = function() return {} end,
      trace_item = function() return {} end,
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
