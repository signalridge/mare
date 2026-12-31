return {
	name = "sdk-hook-probe",
	inject = { "bus" },
	provide = { "sdkprobe" },
	contracts = {
		sdkprobe = {
			methods = {
				emit_notify = {
					doc = "Emit sdkprobe/notify for SDK hook testing.",
					expose = "both",
					access = "primary",
					scope = "host",
					params = {
						type = "object",
						properties = {
							text = { type = "string" },
						},
						required = { "text" },
						additionalProperties = false,
					},
					result = {
						type = "object",
						properties = {
							ok = { type = "boolean" },
						},
						required = { "ok" },
						additionalProperties = false,
					},
					order = { "text" },
				},
				run_transform = {
					doc = "Run sdkprobe/transform waterfall for SDK hook testing.",
					expose = "both",
					access = "primary",
					scope = "host",
					params = {
						type = "object",
						properties = {
							text = { type = "string" },
						},
						required = { "text" },
						additionalProperties = false,
					},
					result = {
						type = "object",
						properties = {
							text = { type = "string" },
						},
						required = { "text" },
						additionalProperties = false,
					},
					order = { "text" },
				},
			},
			events = {
				notify = {
					doc = "Plugin-defined emit event outside the --clean catalog.",
					mode = "emit",
					expose = "both",
					delivery = "required",
					ignorable = true,
					data = { type = "object", additionalProperties = true },
					example = { text = "hi" },
				},
				transform = {
					doc = "Plugin-defined waterfall event outside the --clean catalog.",
					mode = "waterfall",
					expose = "both",
					delivery = "required",
					ignorable = true,
					data = { type = "object", additionalProperties = true },
					example = { text = "hi" },
				},
			},
		},
	},
	apply = function(ctx)
		local SdkProbe = require("cordis").class("SdkProbeService", mare.Service)
		function SdkProbe:constructor(owner)
			SdkProbe.super.constructor(self, owner, "sdkprobe")
		end
		function SdkProbe:emit_notify(text)
			ctx.bus:emit("sdkprobe/notify", { text = text })
			return { ok = true }
		end
		function SdkProbe:run_transform(text)
			local out = ctx.bus:waterfall("sdkprobe/transform", { text = text })
			if type(out) == "table" and type(out.text) == "string" then
				return { text = out.text }
			end
			return { text = tostring(text) }
		end
		ctx:plugin(SdkProbe)
	end,
}
