-- zh-CN: the `agent` plugin. English source text = translation, one entry per line.
return {
	["Concurrency-safe tool calls of one turn run in parallel, at most this many at once."] = "单回合内并发安全的工具调用可并行执行，单次最多同时运行此数量。",
	["Consecutive context overflow, compact, retry rounds."] = "连续上下文溢出、压缩与重试的轮次上限。",
	["Maximum estimated inline media bytes (images, audio, video) before dropping older clips and offloading images; 0 turns off this size check."] = "在丢弃较早片段并转存图片前，内联媒体（图片、音频、视频）的最大估算字节数；设为 0 则关闭此大小检查。",
	["Most model turns in one run; unset means no limit."] = "单次运行中的最大模型回合数；未设置表示无限制。",
}
