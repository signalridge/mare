-- ja: the `agent` plugin. English source text = translation, one entry per line.
return {
	["Concurrency-safe tool calls of one turn run in parallel, at most this many at once."] = "1 ターン内で並行実行可能なツール呼び出しの最大同時実行数。",
	["Consecutive context overflow, compact, retry rounds."] = "連続するコンテキスト超過・圧縮・リトライの最大ラウンド数。",
	["Maximum estimated inline media bytes (images, audio, video) before dropping older clips and offloading images; 0 turns off this size check."] = "古いクリップの破棄や画像のオフロードを行う前の推定インラインメディア（画像、音声、動画）の最大バイト数。0 でこのサイズチェックを無効化。",
	["Most model turns in one run; unset means no limit."] = "1 回の実行におけるモデルの最大ターン数。未設定の場合は無制限。",
}
