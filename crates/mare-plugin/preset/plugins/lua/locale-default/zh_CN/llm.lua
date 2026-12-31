-- zh-CN: the `llm` plugin. English source text = translation, one entry per line.
return {
	["A server asking to wait longer than this fails at once."] = "服务端要求等待超过此时间时立即失败。",
	["Age after which a provider's cached model list is refreshed in the background."] = "提供商缓存的模型列表超过此时长后在后台刷新。",
	["First retry backoff."] = "首次重试退避时间。",
	["Largest retry backoff."] = "最大重试退避时间。",
	["Longest SSE event (its lines together); longer is a malformed_response."] = "最长 SSE 事件（所有行合并）；超过则视为 malformed_response。",
	["Longest SSE line; longer is a malformed_response."] = "最长 SSE 行；超过则视为 malformed_response。",
	["Merge models.dev metadata (price, modalities, reasoning, limits) into listed models."] = "将 models.dev 元数据（价格、模态、推理、限制）合并到已列出模型中。",
	["Model ref or alias for side tasks set to `auxiliary`: `compact.summary_model`, `approval-review-model.model`, `fallback_models`. Unset: the conversation model."] = "设为 `auxiliary` 的辅助任务使用的模型引用或别名：`compact.summary_model`、`approval-review-model.model`、`fallback_models`。未设置时使用对话模型。",
	["No bytes at all for this long (heartbeats count) is a transport error."] = "超过此时间未收到任何字节（计入心跳）即视为传输错误。",
	["Opening /model refreshes the configured providers' lists older than this."] = "打开 /model 时刷新超过此时长的已配置提供商列表。",
	["Retries of a 529 / overloaded response."] = "529 / 过载响应的重试次数。",
	["Retries of a failed request."] = "失败请求的重试次数。",
	["Where the models.dev metadata is fetched from."] = "获取 models.dev 元数据的来源地址。",
}
