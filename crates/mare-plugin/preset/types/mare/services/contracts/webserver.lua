---@meta _
-- The `webserver` service contract: host-level HTTP/WebSocket
-- listener status, dynamic route registrations, and static plugin web asset mounts (`web = { dir }`).
local S = ...
local object, integer, string, boolean, list_of, map = S.object, S.integer, S.string, S.boolean, S.list_of, S.map

local route_info = object({
	route_id = string,
	method = string,
	path = string,
	owner_session_id = string,
	plugin = string,
}, { "route_id", "method", "path" })

local asset_info = object({
	asset_id = string,
	asset_epoch = string,
	prefix = string,
	dir = {
		type = "string",
		description = "Safe logical/relative asset directory label (physical host path is not exposed).",
	},
	plugin = string,
	index = string,
	fallback = string,
	dist_digest = string,
	content_hash = string,
	content_hash_status = { type = "string", enum = { "matched", "mismatch", "skipped", "absent" } },
	commit = string,
	locked_commit = string,
	branch = string,
	["local"] = boolean,
	dirty = boolean,
	source_commit = string,
	release_tag = string,
	provenance_status = {
		type = "string",
		enum = { "release_verified", "commit_pin", "local_dev", "unverified", "mismatch" },
	},
}, { "asset_id", "asset_epoch", "prefix", "dir", "content_hash_status", "provenance_status" })
asset_info.title = "mare.WebAssetInfo"

local provenance_info = object({
	status = {
		type = "string",
		description = "Verified provenance state: release_verified | commit_pin | local_dev | unverified | mismatch",
	},
	commit = string,
	locked_commit = string,
	branch = string,
	["local"] = boolean,
	dirty = boolean,
	source_commit = string,
	release_tag = string,
}, { "status" })
provenance_info.title = "mare.WebProvenanceInfo"

local panel_info = object({
	panel_id = string,
	plugin = string,
	title = string,
	icon = string,
	slot = string,
	entry = string,
	entry_url = string,
	scope = { type = "string", enum = { "session", "host" } },
	requires_services = { type = "array", items = S.panel_service_requirement },
	methods = { type = "array", items = string },
	requires_remote_admin = boolean,
	order = integer,
	asset_epoch = string,
	dist_digest = string,
	provenance = provenance_info,
	ready = boolean,
	unavailable_reason = string,
}, {
	"panel_id",
	"plugin",
	"title",
	"slot",
	"entry",
	"entry_url",
	"scope",
	"requires_services",
	"methods",
	"requires_remote_admin",
	"order",
	"ready",
})
panel_info.title = "mare.WebPanelInfo"

local http_method = {
	type = "string",
	enum = { "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "ANY" },
}

return {
	["webserver"] = {
		doc = "Host-level HTTP/WebSocket listener, named routes, and static plugin asset mounts.",
		capabilities = {
			panel = {
				method = "list_panels",
				doc = "Host web panel registry discovery and capability gating.",
			},
		},
		types = {
			panel_spec_v1 = {
				class = "mare.PanelSpecV1",
				schema = S.panel_spec_v1,
				required = { "panel_id", "title", "slot", "entry" },
			},
			web_asset_info = {
				class = "mare.WebAssetInfo",
				schema = asset_info,
				required = { "asset_id", "asset_epoch", "prefix", "dir", "content_hash_status", "provenance_status" },
			},
			web_provenance_info = {
				class = "mare.WebProvenanceInfo",
				schema = provenance_info,
				required = { "status" },
			},
			web_panel_info = {
				class = "mare.WebPanelInfo",
				schema = panel_info,
				required = {
					"panel_id",
					"plugin",
					"title",
					"slot",
					"entry",
					"entry_url",
					"scope",
					"requires_services",
					"methods",
					"requires_remote_admin",
					"order",
					"ready",
				},
			},
		},
		errors = {
			unknown_route = { doc = "no route with that route_id" },
			route_conflict = { doc = "a route for that method and path is already registered" },
			invalid_route = { doc = "route path must start with `/` and must not collide with reserved endpoints" },
			route_limit_reached = { doc = "maximum number of registered HTTP routes reached" },
			asset_conflict = { doc = "an asset mount already uses that URL prefix" },
			invalid_asset_dir = { doc = "asset directory is missing, not a directory, or escapes its root" },
			panel_conflict = {
				doc = "two declarations for the same panel key differ in their normalized specification",
			},
			invalid_panel = { doc = "panel specification is invalid" },
			panel_limit_reached = { doc = "maximum number of registered panels reached" },
			stale_mount = { doc = "the referenced panel mount generation or asset snapshot is no longer active" },
		},
		methods = {
			get = {
				doc = "Status and bound endpoints of the host webserver listener.",
				expose = "both",
				access = "peer",
				scope = "host",
				order = {},
				result = object({
					running = boolean,
					url = string,
					ws_url = string,
					host = string,
					port = integer,
					tls = boolean,
					trusted_hosts = { type = "array", items = string },
				}, { "running" }),
			},
			list_routes = {
				doc = "Registered HTTP routes on the host webserver.",
				expose = "both",
				access = "peer",
				scope = "host",
				order = {},
				result = list_of(route_info),
			},
			list_assets = {
				doc = "Registered static asset mounts on the host webserver.",
				expose = "both",
				access = "peer",
				scope = "host",
				order = {},
				result = list_of(asset_info),
			},
			list_panels = {
				doc = "Registered declarative and runtime web panels with capability gating (fails with `unknown_session` when an unknown session_id is supplied).",
				expose = "both",
				access = "peer",
				scope = "host",
				params = object({ session_id = string }),
				order = { "..." },
				result = list_of(panel_info),
			},
			register_panel = {
				doc = "Register a runtime web panel on the host webserver backed by the caller's web assets.",
				expose = "both",
				access = "primary",
				admin = true,
				scope = "host",
				registration = true,
				host_local = true,
				params = S.panel_spec_v1,
				order = { "..." },
				errors = { "panel_conflict", "invalid_asset_dir", "invalid_panel", "panel_limit_reached" },
			},
			register_route = {
				doc = "Register a named HTTP route on the host webserver. Requests are forwarded to the caller handler.",
				expose = "both",
				access = "primary",
				admin = true,
				scope = "host",
				registration = true,
				host_local = true,
				params = object({
					path = string,
					method = http_method,
				}, { "path" }),
				order = { "path", "..." },
				callbacks = {
					handle = {
						type = "fun(req: table): table",
						params = object({
							req = object({
								method = string,
								path = string,
								query = map(string),
								headers = map(string),
								body = string,
							}, { "method", "path" }, true),
						}, { "req" }),
						order = { "req" },
						result = object({
							status = integer,
							headers = map(string),
							body = string,
						}, { "status" }, true),
					},
				},
				errors = { "route_conflict", "invalid_route", "route_limit_reached" },
			},
			register_assets = {
				doc = "Register a static asset directory served under a URL prefix on the host webserver.",
				expose = "both",
				access = "primary",
				admin = true,
				scope = "host",
				registration = true,
				host_local = true,
				params = object({
					dir = string,
					prefix = string,
					index = string,
					fallback = string,
				}, { "dir" }),
				order = { "dir", "..." },
				errors = { "asset_conflict", "invalid_asset_dir" },
			},
		},
	},
}
