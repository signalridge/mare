-- ja: the text of the `onboarding` plugin. English source text = translation, one entry per line.
return {
	['  • in init.lua: mare.provider("openai", { api_key = { cmd = { "pass", "show", "openai" } } })'] = '  • init.lua で設定: mare.provider("openai", { api_key = { cmd = { "pass", "show", "openai" } } })',
	["  • set the provider's variable (OPENAI_API_KEY, ANTHROPIC_API_KEY, …), or"] = "  • プロバイダーの環境変数を設定（OPENAI_API_KEY、ANTHROPIC_API_KEY など）、または",
	["Default model"] = "既定モデル",
	["Login failed: {err} — try /login later"] = "ログインに失敗しました: {err} — 後で /login を試してください",
	["New plugins not loaded yet ({err}) — run /reload when ready"] = "新しいプラグインはまだ読み込まれていません（{err}）— 準備ができたら /reload を実行してください",
	["Plugins selection saved — new plugins not loaded yet; run /plugins sync or /reload later"] = "プラグインの選択を保存しました — まだ読み込まれていません。後で /plugins sync または /reload を実行してください",
	["Provide a key without logging in:"] = "ログインせずにキーを指定する方法:",
	["Ready: {ref} — /model and /login change it later"] = "準備完了: {ref} — 後から /model や /login で変更できます",
	["Then restart mare. Status per provider:"] = "その後 mare を再起動してください。プロバイダーごとの状態:",
	["Use an environment variable or a command"] = "環境変数またはコマンドを使う",
	["Welcome to mare — pick a provider to log in"] = "mare へようこそ — ログインするプロバイダーを選んでください",
	["no login stored"] = "ログイン情報を保存しません",
	["reload failed"] = "リロードに失敗しました",
}
