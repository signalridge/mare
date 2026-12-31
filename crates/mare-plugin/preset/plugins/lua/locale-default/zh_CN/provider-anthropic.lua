-- zh-CN: the `provider-anthropic` plugin. English source text = translation, one entry per line.
return {
	['"auto", "http" or a transport plugin\'s name (`provider/transport`).'] = '"auto"、"http" 或传输插件名称 (`provider/transport`)。',
	["API endpoint root."] = "API 端点根地址。",
	["Extra request headers."] = "额外请求头。",
	['How reasoning is returned: "summarized" or "omitted".'] = '推理内容的返回方式："summarized" 或 "omitted"。',
	["Output cap when the model declares none."] = "模型未声明输出上限时使用的默认值。",
	['Prompt cache retention tier: "none" | "short" | "long" (nil = global/short).'] = '提示词缓存保留级别："none" | "short" | "long"（nil = 全局/short）。',
	["Reasoning budget per effort for non-adaptive models."] = "非自适应模型各推理强度对应的推理预算。",
	["Room kept for the answer next to the reasoning budget."] = "除推理预算外为回答预留的空间。",
}
