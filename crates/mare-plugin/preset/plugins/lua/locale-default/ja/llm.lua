-- ja: the `llm` plugin. English source text = translation, one entry per line.
return {
	["A server asking to wait longer than this fails at once."] = "サーバーがこれより長い待機を要求した場合は即座に失敗します。",
	["Age after which a provider's cached model list is refreshed in the background."] = "プロバイダーのキャッシュ済みモデル一覧をバックグラウンド更新する経過時間。",
	["First retry backoff."] = "初回のリトライバックオフ時間。",
	["Largest retry backoff."] = "最大リトライバックオフ時間。",
	["Longest SSE event (its lines together); longer is a malformed_response."] = "SSE イベントの最大長（全行合計）。超過すると malformed_response。",
	["Longest SSE line; longer is a malformed_response."] = "SSE の最大行長。超過すると malformed_response。",
	["Merge models.dev metadata (price, modalities, reasoning, limits) into listed models."] = "models.dev メタデータ（価格、モダリティ、推論、制限）を一覧モデルにマージ。",
	["Model ref or alias for side tasks set to `auxiliary`: `compact.summary_model`, `approval-review-model.model`, `fallback_models`. Unset: the conversation model."] = "`auxiliary` に設定された補助タスク用のモデル参照またはエイリアス: `compact.summary_model`、`approval-review-model.model`、`fallback_models`。未設定時は会話モデル。",
	["No bytes at all for this long (heartbeats count) is a transport error."] = "この時間バイトを受信しない（ハートビート含む）とトランスポートエラー。",
	["Opening /model refreshes the configured providers' lists older than this."] = "/model を開く際、これより古い設定済みプロバイダーの一覧を更新。",
	["Retries of a 529 / overloaded response."] = "529 / 過負荷レスポンスのリトライ回数。",
	["Retries of a failed request."] = "失敗リクエストのリトライ回数。",
	["Where the models.dev metadata is fetched from."] = "models.dev メタデータの取得元。",
}
