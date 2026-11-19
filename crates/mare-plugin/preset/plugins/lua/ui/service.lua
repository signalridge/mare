-- ui.service: the `ui` service (widgets, status segments, keys, renderers, styles), the
-- interface shell options and the `keys` config bindings;
-- part of the `ui` plugin (plugins/ui.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg, U = D.ctx, D.cfg, D.U

	local widgets = {} -- id -> def

	local service = {}

	--- rows currently available to the widget area (re-evaluated on every draw / resize)
	local function widget_max_height()
		local h = U.height()
		return math.max(1, math.floor(h * cfg.widget_area_ratio) - cfg.widget_reserved_rows)
	end

	--- widget(id, {slot="above-editor"|"below-editor", order=,
	---              render=function(width, max_height) -> node})
	function service.widget(_, caller, id, def)
		widgets[id] = def
		def.draw = function()
			local ok, node = pcall(def.render, U.width(), widget_max_height())
			if ok then
				U.set_widget(id, def.slot, node, def.order)
			else
				ctx.logger:warn("widget " .. id .. ": " .. tostring(node))
			end
		end
		def.draw()
		caller:effect(function()
			return function()
				if widgets[id] == def then
					widgets[id] = nil
					U.set_widget(id, def.slot, nil)
				end
			end
		end, "ui widget " .. tostring(id))
	end

	--- status(id, {align="left"|"right", order=, keep=, render=function(width) -> node}) -> release
	local caller_id = require("mare_lib").caller_id
	local status_owners = {}
	function service.status(_, caller, id, def)
		U._validate_status_align(def and def.align)
		local owner = caller_id(caller) or caller
		local cur = status_owners[id]
		assert(not cur or cur.owner == owner, "ui.status: segment '" .. tostring(id) .. "' is owned by another caller")
		local inner = U.status(id, def)
		local token = {}
		status_owners[id] = { owner = owner, token = token }
		local released = false
		local function release()
			if released then
				return
			end
			released = true
			if status_owners[id] and status_owners[id].token == token then
				status_owners[id] = nil
			end
			inner()
		end
		caller:effect(function()
			return release
		end, "ui status " .. tostring(id))
		return release
	end

	--- invalidate(id): re-run render() once and cache the result in the core
	function service.invalidate(_, _, id)
		if widgets[id] then
			widgets[id].draw()
		else
			U.status_redraw(id)
		end
	end

	--- key(key, fn, description) — a plugin-scoped binding; disposing the plugin restores
	--- whatever the key was bound to before (e.g. the user's init.lua binding)
	function service.key(_, caller, key, fn, desc)
		local h = mare.keymap.set("editor", key, fn, { desc = desc })
		caller:effect(function()
			return function()
				mare.keymap.remove(h)
			end
		end, "ui key " .. tostring(key))
	end

	--- action(name, fn, opts) — a plugin-scoped named action (mare.keymap.action), gone when
	--- the plugin is disposed; the keys bound to it stay with whoever bound them
	function service.action(_, caller, name, fn, opts)
		local h = mare.keymap.action(name, fn, opts)
		caller:effect(function()
			return h.remove
		end, "ui action " .. tostring(name))
		return h
	end

	--- context(name, opts) — a plugin-scoped keymap subcontext (mare.keymap.context), gone
	--- along with its descendants and bindings when the plugin is disposed
	function service.context(_, caller, name, opts)
		local h = mare.keymap.context(name, opts)
		caller:effect(function()
			return h.remove
		end, "ui context " .. tostring(name))
		return h
	end

	--- renderer(kind, r) — plugin-scoped mare.ui.renderer
	function service.renderer(_, caller, kind, r)
		local remove = U.renderer(kind, r)
		caller:effect(function()
			return remove
		end, "ui renderer " .. tostring(kind))
	end

	--- register_entry_renderer(kind, r) — plugin- and RPC-scoped entry renderer registration
	function service.register_entry_renderer(_, caller, kind, r)
		local lib = require("mare_lib")
		if type(kind) ~= "string" or not kind:match("%S") then
			lib.fail("invalid_arguments", "entry kind must be a non-empty string")
		end
		local target = r
		if lib.rpc_caller_id(caller) ~= nil then
			if type(r) ~= "table" or type(r.render) ~= "function" then
				lib.fail("invalid_arguments", "entry renderer requires render callback")
			end
			local cb = r.render
			target = function(entry, opts)
				local expanded = type(opts) == "table" and opts.expanded == true or false
				return lib.normalize_render_result(cb(kind, entry, expanded), { wire = true })
			end
		end
		return lib.owned(caller, U.entry_renderer(kind, target), "ui entry renderer " .. tostring(kind))
	end

	--- register_markdown_transform(opts) — plugin- and RPC-scoped Markdown transform registration
	function service.register_markdown_transform(_, caller, opts)
		local lib = require("mare_lib")
		opts = type(opts) == "table" and opts or {}
		local fn = opts.transform
		if type(fn) ~= "function" then
			lib.fail("invalid_arguments", "`transform` callback is required")
		end
		local wrapped = function(text, md_ctx)
			local out = fn(text, md_ctx)
			if type(out) == "table" then
				return out.text
			end
			return out
		end
		return lib.owned(
			caller,
			U.markdown_transform(wrapped, { message_types = opts.message_types }),
			"ui markdown transform"
		)
	end

	--- transform_markdown(text, context?) — run registered markdown transformers
	function service.transform_markdown(_, _, text, context)
		local out = U.transform_markdown(text, context)
		if mare.projection and mare.projection.active() then
			out = mare.projection.project(out, { lossy = true })
		end
		return { text = out }
	end

	--- style(name, spec) — plugin-scoped mare.ui.style; the previous value returns on dispose
	function service.style(_, caller, name, spec)
		local prev = U.style(name)
		U.style(name, spec)
		caller:effect(function()
			return function()
				U.reset_style(name, prev)
			end
		end, "ui style " .. tostring(name))
	end

	--- override(name, fn) — plugin-scoped mare.ui.override; released when caller is disposed
	function service.override(_, caller, name, fn)
		local release = U.override(name, fn)
		caller:effect(function()
			return release
		end, "ui override " .. tostring(name))
		return release
	end

	--- completion_register(spec) — plugin-scoped mare.ui.completion.register; retracted on dispose
	function service.completion_register(_, caller, spec)
		local release = U.completion.register(spec)
		caller:effect(function()
			return release
		end, "ui completion " .. tostring(type(spec) == "table" and spec.name or ""))
		return release
	end

	-- passthrough helpers (dynamic lookup: replaced mare.ui.select etc. are honoured)
	for _, k in ipairs({
		"notify",
		"select",
		"input",
		"confirm",
		"editor",
		"get_editor",
		"editor_state",
		"editor_cursor",
		"set_editor_cursor",
		"editor_selection",
		"set_editor_selection",
		"editor_insert",
		"editor_replace",
		"questions",
		"overlay",
		"print",
		"set_editor",
		"editor_hint",
		"editor_config",
		"transcript",
		"transcript_title",
		"transcript_close",
		"flag",
		"set_queued",
		"set_queue_mode",
		"keymap",
		"theme",
		"clear",
		"exit",
		"exit_guard",
		"render_text",
		"working",
		"width",
	}) do
		service[k] = function(_, _, ...)
			return U[k](...)
		end
	end

	--- card(spec) — emit a durable, reflowable titled markdown card in the transcript.
	---@param spec { title: string, markdown: string, kind?: string, id?: string, persist?: boolean, after_entry_id?: string, meta?: table }
	function service.card(_, _, spec)
		if type(spec) ~= "table" then
			return nil, "ui.card: spec table required"
		end
		local title = type(spec.title) == "string" and spec.title or ""
		local markdown = type(spec.markdown) == "string" and spec.markdown or ""
		local kind = type(spec.kind) == "string" and spec.kind or "info"
		local after_entry_id = spec.after_entry_id
		if spec.persist then
			local sess = ctx:get("session")
			if
				not sess
				or not require("mare_lib").callable(sess.record)
				or not require("mare_lib").callable(sess.info)
			then
				return nil, "ui.card: session service unavailable for persistent card"
			end
			local owner = sess:info()
			if type(owner) ~= "table" or type(owner.id) ~= "string" or type(owner.generation) ~= "string" then
				return nil, "ui.card: active session owner unavailable"
			end
			if after_entry_id == nil and sess.leaf then
				after_entry_id = sess:leaf()
			end
			local ok, err = sess:record("ui/card", {
				id = spec.id,
				title = title,
				markdown = markdown,
				kind = kind,
				after_entry_id = after_entry_id,
				meta = spec.meta,
			}, {
				persist = true,
				sync = true,
				session_id = owner.id,
				generation = owner.generation,
			})
			if not ok then
				return nil, err or "ui.card: failed to persist card"
			end
			local after = sess:info()
			if type(after) ~= "table" or after.id ~= owner.id or after.generation ~= owner.generation then
				return nil, "ui.card: session owner changed before card publication"
			end
		end
		local block_id
		if U.connected and U.connected() then
			block_id = U.push(kind, { title = title, markdown = markdown })
			U.finish(block_id)
		end
		ctx.bus:emit("ui/card", {
			id = spec.id,
			block_id = block_id,
			title = title,
			markdown = markdown,
			kind = kind,
			persistent = spec.persist == true,
			after_entry_id = after_entry_id,
			meta = spec.meta,
		})
		return block_id or true
	end

	--- handler(kind, name, {order}, fn) — an ordered handler of `input/submit` ("submit") or
	--- `key/interrupt` ("interrupt") (§14, ordered chains), ascending `order`, equal orders in
	--- registration order. A submit stops at the first handler that returns true; an interrupt
	--- reaches every handler (one Esc stops everything running) and is handled if any returned
	--- true. None handling, ui's own routing runs. An effect of the caller; returns its removal.
	local chains = { submit = require("mare_lib").ordered(), interrupt = require("mare_lib").ordered() }
	function service.handler(_, caller, kind, name, opts, fn)
		local chain = chains[kind]
		assert(chain, 'ui.handler: kind must be "submit" or "interrupt"')
		assert(type(name) == "string" and name ~= "", "ui.handler: name must be a non-empty string")
		assert(type(opts) == "table" and type(opts.order) == "number", "ui.handler: opts.order must be a number")
		assert(type(fn) == "function", "ui.handler: fn must be a function")
		local remove = chain.add(opts.order, { name = name, fn = fn })
		caller:effect(function()
			return remove
		end, ("ui handler %s %s"):format(kind, name))
		return remove
	end
	--- whether the registered handlers of `kind` handled `ev` (a failing handler is logged and skipped)
	local function run_handlers(kind, ev)
		local traverse = kind == "interrupt" and chains[kind].all or chains[kind].first
		return traverse(function(h)
			local ok, result = pcall(h.fn, ev)
			if not ok then
				ctx.logger:warn(("ui.handler %s %s: %s"):format(kind, h.name, tostring(result)))
				return false
			end
			return result == true
		end) and true or false
	end
	-- the chains run on every frontend, with or without a UI attached (RPC `commands.run` and
	-- headless go through input/submit too); ui's own routing (ui.input, attached UIs only) is
	-- registered after these and sees `ev.handled`
	for kind, event in pairs({ submit = "input/submit", interrupt = "key/interrupt" }) do
		ctx:on(event, function(ev)
			if type(ev) == "table" and not ev.handled and run_handlers(kind, ev) then
				ev.handled = true
			end
		end)
	end

	require("ui.images")(D, service)
	require("ui.presentations")(D, service)

	-- a mare.Service (SPEC 3.2, CK-3): `caller` in a method is the calling plugin's ctx, so a
	-- registration is an effect of the caller's fiber
	require("mare_lib").service(ctx, "ui", service)

	local function redraw_all()
		for _, d in pairs(widgets) do
			d.draw()
		end
		U.status_redraw()
	end
	ctx:on("ui/resize", redraw_all)
	ctx:on("theme/changed", redraw_all)

	-- interface shell options (SPEC §6.3.1): border charset, icon set, glyphs, markdown
	local function apply_shell()
		local o = mare.o or mare.config or {}
		local color_opt = type(o.terminal) == "table" and o.terminal.color or nil
		if U.set_color_mode then
			U.set_color_mode(color_opt)
		end
		local icons = o.icons
		if icons == nil or icons == "auto" then
			icons = U.detect_icons()
		end
		local sp = o.spinner
		if sp == nil then
			sp = false
		elseif type(sp) == "table" and sp.frames == nil then
			sp = { frames = sp }
		end
		U.set_theme_data({
			border = o.border or "rounded",
			icons = icons,
			glyphs = sp,
			markdown = o.markdown or {},
		})
		local term = type(o.terminal) == "table" and o.terminal or nil
		U._set_ambiwidth((term and term.ambiwidth) or "single")
		-- no spinner animation: a static marker and static status text (SPEC §6.5)
		U.flag("reduce_motion", o.reduce_motion == true)
		-- the working line's style (`mare.o.working_indicator`, ui.working; default the spinner),
		-- and whether running tool rows keep their own spinner
		require("ui.working").apply(o)
		-- stacked region layout (`mare.o.ui.layout`, M9 §1.1 / U10)
		local function plain_copy(v)
			if type(v) ~= "table" then
				return v
			end
			local out = {}
			for k, item in pairs(v) do
				out[k] = plain_copy(item)
			end
			return out
		end
		local layout = type(o.ui) == "table" and plain_copy(o.ui.layout) or nil
		local ok, err = pcall(U._apply_layout, layout)
		if not ok then
			mare.log("error", "ui.layout: " .. tostring(err))
			U.notify("ui.layout: " .. tostring(err), "error")
		end
		redraw_all()
	end
	apply_shell()
	local SHELL_OPTS = {
		border = true,
		icons = true,
		markdown = true,
		terminal = true,
		spinner = true,
		reduce_motion = true,
		working_indicator = true,
		terminal = true,
		ui = true,
	}
	ctx:on("option/changed", function(ev)
		if SHELL_OPTS[ev.name] then
			apply_shell()
		end
	end)
	ctx:on("kernel/reloaded", redraw_all)
	-- the capability table arrives after the first frame: a terminal that draws emoji one
	-- cell wide (`emoji_wide = false`) gets the ASCII icons when icons = "auto"
	-- ui/caps is a waterfall: a native listener takes part in its around form (`next` last) and
	-- passes the value on; ui reads the table as the later listeners leave it
	ctx:on("ui/caps", function(caps, next)
		if type(next) == "function" then
			caps = next()
		end
		local o = mare.o or mare.config or {}
		if (o.icons == nil or o.icons == "auto") and type(caps) == "table" then
			local icons = U.detect_icons(caps)
			if icons ~= U.icon_set() then
				U.set_theme_data({ icons = icons })
				redraw_all()
			end
		end
		return caps
	end)

	-- mare.setup { keys = { ["<C-o>"] = "transcript" } } shorthand. Two spellings of one key
	-- with different actions ("<C-o>" and "ctrl+o") are ambiguous — Lua tables have no order,
	-- so which one won would be random: an error at load, and neither is bound (SPEC §8.1)
	local by_key, names = {}, {}
	for key, action in pairs(mare.config.keys or {}) do
		local k = U.normalize_key(key)
		by_key[k] = by_key[k] or {}
		table.insert(by_key[k], { key = key, action = action })
	end
	for k in pairs(by_key) do
		names[#names + 1] = k
	end
	table.sort(names)
	for _, k in ipairs(names) do
		local list = by_key[k]
		local actions = {}
		for _, e in ipairs(list) do
			actions[tostring(e.action)] = true
		end
		if next(actions, next(actions)) ~= nil then
			local spell = {}
			for _, e in ipairs(list) do
				spell[#spell + 1] = ("%s = %s"):format(e.key, tostring(e.action))
			end
			table.sort(spell)
			local msg = ("ambiguous key binding in `keys`: %s are the same key — neither is bound"):format(
				table.concat(spell, ", ")
			)
			mare.log("error", msg)
			U.notify(msg, "error")
		else
			local action = list[1].action
			local ok, err = pcall(function()
				if action == false or action == "none" then
					mare.keymap.set("editor", list[1].key, false)
				else
					mare.keymap.set("editor", list[1].key, action)
				end
			end)
			if not ok then
				local msg = tostring(err)
				mare.log("error", msg)
				U.notify(msg, "error")
			end
		end
	end

	return {
		service = service,
		redraw_status = function()
			U.status_redraw()
		end,
	}
end
