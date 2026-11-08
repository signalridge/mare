# Third-party notices

## OpenAI Codex — Apache License 2.0

`crates/mare-edit/src/apply_patch.rs` is derived from Codex's `codex-rs/apply-patch` (the patch grammar
parser and the `seek_sequence` fuzzy line matcher), adapted to mare's API (dry-run
`compute_changes`, absolute-path `FileChange`s, model-facing error messages).

    OpenAI Codex
    Copyright 2025 OpenAI
    Licensed under the Apache License, Version 2.0 (the "License"); you may not use this
    file except in compliance with the License. You may obtain a copy of the License at
    http://www.apache.org/licenses/LICENSE-2.0
    Unless required by applicable law or agreed to in writing, software distributed under
    the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
    KIND, either express or implied.

The OAuth client id and endpoints in `crates/mare-plugin/preset/plugins/provider-openai.lua` follow the public Codex /
pi-ai login flow.

## Sublime Text default packages (sublimehq/Packages)

`crates/mare-tui/assets/syntaxes/*.sublime-syntax` (and the compiled `crates/mare-tui/assets/syntaxes.packdump`) come from
https://github.com/sublimehq/Packages at commit 1ba99a47ee234311f7e87fc9d6153d2d9e4d4d93:

    Permission to copy, use, modify, sell and distribute this software is granted. This
    software is provided "as is" without express or implied warranty, and with no claim as
    to its suitability for any purpose.

## syntect default theme

`crates/mare-tui/assets/theme.themedump` is the `base16-ocean.dark` theme shipped with syntect (MIT), originally
from Chris Kempson's base16 (MIT).

## OpenAI Codex — reverse JSONL scanning (Apache License 2.0)

`crates/mare-store/src/reverse.rs` adapts the idea of Codex's
`codex-rs/rollout/src/reverse_jsonl_scanner.rs` (reading a JSONL rollout backwards in chunks)
and the session listing approach of `codex-rs/rollout/src/list.rs` (bounded head/tail reads,
separate metadata) for `crates/mare-store/src/index.rs`. Copyright 2025 OpenAI, Apache-2.0
(see the notice above).

## OpenAI Codex — command output and process hardening (Apache License 2.0)

`crates/mare-binding/src/headtail.rs` and the head-retaining job buffer in
`crates/mare-binding/src/job.rs` adapt Codex's `codex-rs/core/src/unified_exec/head_tail_buffer.rs`
(keep the beginning and the end of long output, drop the middle, mark the omission).
`crates/mare-cli/src/hardening.rs` follows `codex-rs/process-hardening/src/lib.rs` (no core
dumps, PR_SET_DUMPABLE / PT_DENY_ATTACH, scrubbing `LD_*` / `DYLD_*`). Copyright 2025 OpenAI,
Apache-2.0 (see the first Codex section).

## OpenAI Codex — process sandbox and network proxy (Apache License 2.0)

`crates/mare-binding/src/ossandbox.rs` follows Codex's `codex-rs/sandboxing` (sandbox levels
read-only / workspace-write / full-access, seatbelt rules allowing outbound connections only to the
proxy's loopback port). `crates/mare-binding/src/netproxy.rs` adapts the host policy of
`codex-rs/network-proxy/src/policy.rs` (host normalization, `*.`/`**.` domain patterns, rejecting a
global `*`, and the non-public IPv4/IPv6 ranges blocked unless local access is allowed).
Copyright 2025 OpenAI, Apache-2.0 (see the first Codex section).

Chaining the sandbox proxy to an upstream proxy (`netproxy.rs` `Upstream`, `connect_target`)
follows the design of `codex-rs/network-proxy`'s `UpstreamClient`: when mare itself runs behind a
proxy, allowed connections are tunnelled through it with `CONNECT host:port`, the proxy variables
and `NO_PROXY` matched by reqwest's own `hyper-util` matcher. Copyright 2025 OpenAI, Apache-2.0
(see the first Codex section).

## OpenAI Codex — MCP client (Apache License 2.0)

`crates/mare-binding/src/mcp.rs` follows the structure of `codex-rs/rmcp-client` on the official
Rust SDK `rmcp`: stdio servers as child processes started from the scrubbed environment,
streamable HTTP with static headers or a bearer token, OAuth through `rmcp`'s authorization
manager with a loopback redirect listener (`perform_oauth_login.rs` shape) and a file-backed
credential store. Copyright 2025 OpenAI, Apache-2.0 (see the first Codex section).

`crates/mare-binding/src/winsandbox.rs` (Windows default sandbox tier) adapts Codex's
`codex-rs/windows-sandbox-rs/src/token.rs` (the write-restricted token with logon + Everyone +
capability restricting SIDs and the permissive default DACL so confined PowerShell pipelines can
create pipes), `process.rs` (`CreateProcessAsUserW` with an explicit `winsta0\default` desktop)
and `winutil.rs` (`quote_windows_arg` / `argv_to_command_line`). Copyright 2025 OpenAI,
Apache-2.0 (see the first Codex section).

`crates/mare-binding/src/winsandbox_user.rs` and `winsandbox_user_win.rs` (Windows enhanced
sandbox tier, `mare sandbox setup`) adapt Codex's elevated path in
`codex-rs/windows-sandbox-rs/src`: dedicated sandbox accounts and group, DPAPI-protected
credentials, persisted capability SIDs per writable root (`cap.rs`), deny-read ACLs
(`deny_read_acl.rs`), WFP provider/sublayer/filters limiting the offline account to the local
proxy (`wfp.rs`, `wfp_setup.rs`) and running commands as the sandbox user (`process.rs`).
Copyright 2025 OpenAI, Apache-2.0 (see the first Codex section).

`crates/mare-binding/src/ptybridge.rs` and the PTY mode of the Windows sandbox runner
(`winsandbox.rs`, `run_pty`) adapt Codex's `codex-rs/windows-sandbox-rs/src/conpty/mod.rs` (the
runner creates the ConPTY and starts the confined command with
`PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`, std handles invalid) and `stdio_bridge.rs` (forwarding the
session over the runner's stdio). Copyright 2025 OpenAI, Apache-2.0 (see the first Codex section).

## OpenAI Codex — shell command parsing (Apache License 2.0)

`crates/mare-binding/src/shellparse.rs` adapts Codex's `codex-rs/shell-command/src/bash.rs`
(tree-sitter-bash word-only command sequences: allowed node kinds and operator tokens,
`parse_plain_command_from_node`, double-quoted / raw string handling, `bash -lc` script
extraction). Copyright 2025 OpenAI, Apache-2.0 (see the first Codex section).

## OpenAI Codex — dangerous-command rules and secret redaction (Apache License 2.0)

`crates/mare-binding/src/danger.rs` ports Codex's
`codex-rs/shell-command/src/command_safety/is_dangerous_command.rs` (forced `rm` through
`sudo` / `env` / `trap` / shell wrappers up to 8 levels, literal commands anywhere in a script via
`parse_shell_lc_literal_commands` / `parse_literal_command_from_node`) and the force-delete rules of
`windows_dangerous_commands.rs` (`has_force_delete_cmdlet`, `del /f`, `rd /s /q`). The token
patterns in `crates/mare-shared/src/redact.rs` (`sk-…`, `AKIA…`, `Bearer …`) come from
`codex-rs/secrets/src/sanitizer.rs`. Copyright 2025 OpenAI, Apache-2.0 (see the first Codex
section).

## Kimi Code — log redaction (MIT License)

`crates/mare-shared/src/redact.rs` translates the key-name set and raw secret patterns of Kimi
Code's `packages/agent-core-v2/src/_base/log/formatter.ts` (`REDACTED_KEYS`,
`RAW_SECRET_PATTERNS`, key normalization).

    MIT License

    Copyright (c) 2026 Moonshot AI

    Permission is hereby granted, free of charge, to any person obtaining a copy of this software
    and associated documentation files (the "Software"), to deal in the Software without
    restriction, including without limitation the rights to use, copy, modify, merge, publish,
    distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the
    Software is furnished to do so, subject to the following conditions:

    The above copyright notice and this permission notice shall be included in all copies or
    substantial portions of the Software.

    THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING
    BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
    NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
    DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
    OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

## OpenAI Codex — model-alignment behaviour (Apache License 2.0)

Copyright 2025 OpenAI, licensed under the Apache License, Version 2.0 (see the first Codex section).
The following follow Codex (`openai/codex`, `codex-rs/`) behaviour; text marked *verbatim* is copied:

- `preset/plugins/tools-apply-patch.lua`: the freeform tool grammar (*verbatim* from
  `core/src/tools/handlers/tool_apply_patch.lark`) and its description; the "Editing constraints",
  "General" and "Final answer" prompt sections are excerpted/adapted from `core/gpt_5_codex_prompt.md`.
- `preset/plugins/provider-openai.lua`: custom-tool declaration and `custom_tool_call` streaming
  (`core/src/client_common.rs`, `tools/spec.rs`), history normalization ("aborted" outputs, orphan
  removal, id stripping; `core/src/conversation_history.rs` / `normalize.rs`), request fields from model
  metadata (`core/src/client.rs`), and the `x-codex-*` rate-limit headers (`core/src/rate_limits.rs`).
- `preset/plugins/agent.lua`: token-budget tool-output truncation (`truncation_policy` in `models.json`).
- `preset/plugins/context.lua`: AGENTS.md discovery (`core/src/agents_md.rs`: `AGENTS.override.md`
  first, root→cwd walk, byte cap, `--- project-doc ---` separator).
- `preset/plugins/ui.lua`, `crates/mare-tui/src/render.rs`: exec-cell display strings
  ("Exploring"/"Explored", "Running"/"Ran", "… +N lines (ctrl + t to view transcript)", `  │ `) and
  command classification (`tui/src/exec_cell/`, `core/src/parse_command.rs`).
- `crates/mare-edit/src/apply_patch.rs`: sequential hunk semantics and blank-line skipping between
  chunks (`apply-patch/src/lib.rs`, `parser.rs`).

## OpenAI Codex — protected workspace metadata (Apache License 2.0)

`crates/mare-binding/src/ossandbox.rs` (`protected_subpaths`, `gitdir_from_file`) follows Codex
`codex-rs/protocol/src/permissions.rs` (`default_read_only_subpaths_for_writable_root`,
`resolve_gitdir_from_file`): `.git` (or a worktree `.git` pointer file and the gitdir it names)
stays read-only inside writable roots; mare protects `.mare` the way Codex protects `.codex`.
Copyright 2025 OpenAI, Apache-2.0 (see the first Codex section).

## OpenAI Codex — clipboard copy (Apache License 2.0)

`crates/mare-binding/src/clipboard.rs` (`mare.clipboard.copy`, SPEC §6.5.2) is ported from Codex
`codex-rs/tui/src/clipboard_copy.rs`: the path order (SSH → tmux `load-buffer -w -` or OSC 52;
local → arboard, WSL PowerShell `Set-Clipboard`, terminal), the tmux readiness check
(`set-clipboard`, `Ms` capability), the Linux `ClipboardLease` (the handle kept for the process
lifetime), the macOS stderr suppression around `NSPasteboard`, `OSC52_MAX_RAW_BYTES` and the OSC 52
sequence (tmux-wrapped). mare sends OSC 52 through its single write exit instead of `/dev/tty`
while the TUI runs. Copyright 2025 OpenAI, Apache-2.0 (see the first Codex section).

## pi coding-agent — project trust and prompt templates (MIT License)

`crates/mare-config/src/trust.rs` (the protected-resource list and decision order) and the prompt
templates and `SYSTEM.md` / `APPEND_SYSTEM.md` handling in
`crates/mare-plugin/preset/plugins/context.lua` follow pi `coding-agent/docs/security.md` and
`docs/prompt-templates.md` (substitutions `$1`, `$@`, `$ARGUMENTS`, `${1:-default}`, `${@:N}`,
`${@:N:L}`). Copyright (c) 2025 Mario Zechner, MIT License (full text in the compaction section below).

## DeepSeek Harness (dsh) — process sandbox (MIT License)

`crates/mare-binding/src/ossandbox.rs` adapts the logic of dsh's `packages/sandbox`
(`sandbox/src/escalation.ts`, `sandbox/src/roots.ts`, `sandbox-local/src/profiles.ts`,
`sandbox-policy`): the read-only → workspace-write → danger-full-access ladder and its
one-call escalation rules, the denial marker text, the extra-writable-root validation, the
Seatbelt / bubblewrap / Landlock profiles and the `SANDBOX_UNAVAILABLE` refusal. The
system-prompt sandbox nudge in `crates/mare-plugin/preset/plugins/context.lua` follows dsh's
finding. `crates/mare-binding/src/winsandbox.rs` adapts `packages/sandbox/sandbox-windows-acl`
(`workspace-sid.ts`: deterministic per-workspace and per-temp-directory capability SIDs;
`acl.ts` `grantWrite`: the inheritable write grant, the Everyone child-delete deny and the Low
mandatory label with an exact-ACE skip; `token.ts`: the write-restricted, Low-integrity token;
`runner.ts`: the separate runner process). Rewritten in Rust/Lua; no source copied verbatim.

    MIT License
    Copyright (c) 2026 DeepSeek
    Permission is hereby granted, free of charge, to any person obtaining a copy of this
    software and associated documentation files (the "Software"), to deal in the Software
    without restriction, including without limitation the rights to use, copy, modify, merge,
    publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons
    to whom the Software is furnished to do so, subject to the following conditions:
    The above copyright notice and this permission notice shall be included in all copies or
    substantial portions of the Software.
    THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED,
    INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR
    PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE
    FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
    OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
    DEALINGS IN THE SOFTWARE.

## Compaction (`crates/mare-plugin/preset/plugins/compact.lua`) — pi, Codex, DeepSeek Harness, Kimi Code

The staged compaction (SPEC §5.5.1) is translated to Lua from these projects; sources are marked in
the code comments:

- **pi** (`earendil-works/pi-mono`, MIT): the summary prompts are *verbatim* or near-verbatim from
  `packages/coding-agent/src/core/compaction/compaction.ts` (`SUMMARIZATION_PROMPT`, the update
  prompt, the turn-prefix prompt, the system prompt), the incremental summary (previous summary +
  newer messages merged with the update prompt), the cumulative read/modified file lists, the
  split-turn handling and the cut-point rules.
- **OpenAI Codex** (`openai/codex`, Apache-2.0, see the first Codex section): the remote compaction
  call and replay (`codex-api/src/endpoint/compact.rs`, `core/src/compact_remote.rs`: `/responses/compact`
  request shape; `should_keep_compacted_history_item`: only user / assistant messages and compaction
  items of the compacted history are kept; `trim_function_call_history_to_fit_context_window`: the
  newest tool outputs are rewritten to a fixed note while the input exceeds the window), the
  recent-user-message budget, order and truncation of the one that doesn't fit (`core/src/compact.rs`
  `COMPACT_USER_MESSAGE_MAX_TOKENS`, `build_compacted_history`: user messages first, summary last),
  and dropping the oldest protocol units when a summary request is too long (`compact.rs`
  `ContextWindowExceeded` handling, `context_manager/history.rs` `remove_first_item` /
  `remove_corresponding_for`: a tool call and its results go together).
- **DeepSeek Harness** (`deepseek-ai/deepseek-harness`, MIT, license text in the dsh section above):
  `packages/compaction/compaction-tool-result-pruner` (head/tail defaults 8192 / 4096 / 1024 code
  points and the "tool result middle pruned" marker), `compaction-image-offload` (oldest input-message
  images first, assistant output untouched), prune-then-remeasure, the threshold
  (`compaction-basic`: min(0.8 × window, window − output reserve − headroom 65536)) and its
  configuration checks (message / pressure budget ≤ 0, retained tokens below the threshold), the
  prefix-replay summary request and the "summary longer than its input" check.
- **DeepSeek Harness** `packages/guard/repeat-tool-reminder` (MIT): `repeat-guard.lua` — thresholds
  3 / 5 / 8, the gentle and detailed reminder texts (*verbatim*), canonical arguments, reset on a user
  message, advisory only (never refuses).
- **Kimi Code** (`MoonshotAI/kimi-code`, MIT): the context-recovery footer
  (`packages/agent-core-v2/src/agent/fullCompaction/context-recovery-footer.md`, adapted to mare's
  session log), the image placeholder wording (`contextProjector/mediaProjection.ts`), at most 3
  consecutive overflow compactions, the live todo list appended to the summary, and discarding a
  summary when the history changed meanwhile.
- **oh-my-pi** (`can1357/oh-my-pi`): design reference only (pruning after the cache boundary); no
  code copied.

    MIT License
    Copyright (c) 2025 Mario Zechner
    Copyright (c) 2026 Moonshot AI
    Permission is hereby granted, free of charge, to any person obtaining a copy of this
    software and associated documentation files (the "Software"), to deal in the Software
    without restriction, including without limitation the rights to use, copy, modify, merge,
    publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons
    to whom the Software is furnished to do so, subject to the following conditions:
    The above copyright notice and this permission notice shall be included in all copies or
    substantial portions of the Software.
    THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED,
    INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR
    PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE
    FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
    OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
    DEALINGS IN THE SOFTWARE.

## Renderer, terminal modes and the control-sequence trust boundary — Codex, jcode, OpenTUI, Bubble Tea, pi, DeepSeek Harness, Kimi Code

These files follow the named designs; the code is a reimplementation in mare's structure, not a
verbatim copy (constants and rules are taken from the sources as noted in the module docs):

- `crates/mare-tui/src/term.rs` — scrollback insertion through a DECSTBM scroll region above the
  live area, with a non-scroll-region fallback for Zellij: OpenAI Codex `tui/src/insert_history.rs`
  (Apache-2.0, see the first Codex section). Row-then-cell diffing with merged same-style runs and
  zero output for an unchanged frame: OpenTUI `packages/core/src/native/src/renderer.zig`
  (MIT, Copyright (c) 2025 opentui).
- `crates/mare-tui/src/schedule.rs` — frame limit / input-first / backpressure: OpenTUI
  `renderer.ts`; idle wakeup intervals (250ms, 5s after 30s, unfocused = deep idle): jcode
  `redraw_schedule.rs` (MIT, Copyright (c) 2025 1jehuang).
- `crates/mare-tui/src/term_input.rs` (`probe_query`, `parse_probe`) — DECRQM 2026/2027 and
  XTGETTCAP on known terminals: Bubble Tea `tea.go`, `termcap.go` (MIT, Copyright (c) 2020-2025
  Charmbracelet, Inc); one batched probe with a 100ms deadline: Codex `terminal_probe.rs`.
- `crates/mare-tui/src/modes.rs` — kitty keyboard push/pop with an ownership flag, editor
  handoff and the exit reset list: jcode `jcode-tui/src/tui/mod.rs`, `app/commands.rs`,
  `docs/TERMINAL_CAPABILITIES.md` (MIT).
- `crates/mare-tui/src/out.rs` — label cleaning for the window title and the 100 KB OSC 52 cap:
  Codex `terminal_title.rs`, `clipboard_copy.rs`.
- `crates/mare-shared/src/ansi.rs` — the streaming filter's rule set merges pi
  `coding-agent/src/utils/ansi.ts` (MIT, Copyright (c) 2025 Mario Zechner), DeepSeek Harness
  `terminal/terminal-bash/src/sanitize.ts` (MIT), Kimi Code `tui/utils/shell-output.ts` (MIT,
  Copyright (c) 2026 Moonshot AI) and Codex `ansi-escape` / `terminal_hyperlinks.rs`.
- `crates/mare-shared/src/profile.rs` (slow-frame ring) — jcode `TUI_SLOW_FRAME`.
- `crates/mare-tui/src/stream.rs` — the adaptive chunking policy (smooth / catch-up with
  hysteresis, its thresholds and tests) is **ported** from OpenAI Codex
  `codex-rs/tui/src/streaming/chunking.rs` (Apache-2.0, see the first Codex section); the commit
  queue around it is mare's.
- `crates/mare-tui/src/reflow.rs` — the 75 ms resize debounce and the per-terminal replay row
  caps are ported from Codex `codex-rs/tui/src/transcript_reflow.rs` and `resize_reflow_cap.rs`
  (Apache-2.0); keeping `CSI 3J` optional follows Ink `ink.tsx` (MIT, Copyright (c) Vadim Demedes).
- `crates/mare-tui/src/paste.rs` — the paste-burst thresholds and the "direct insert" Enter rule
  are ported from Codex `codex-rs/tui/src/bottom_pane/paste_burst.rs` (Apache-2.0); the 150 ms
  stray-Enter guard follows jcode `app/input/paste_guard.rs` (MIT).
- `crates/mare-tui/src/winprobe.rs` — the Windows console probe (virtual-terminal input, OSC 10/11
  read under a deadline, console color-table fallback) is ported from Codex
  `codex-rs/tui/src/terminal_probe.rs` (`#[cfg(windows)] mod imp`, Apache-2.0).
- `crates/mare-tui/src/capture.rs` — capturing stdout/stderr while the TUI owns the terminal,
  `\r` resetting the current line and at most 8 lines per frame: OpenTUI `renderer.ts`
  capture-stdout (MIT, Copyright (c) 2025 opentui).
- `crates/mare-tui/src/keyconflict.rs` — known terminal key conflicts, warned once per distinct
  set: jcode `docs/KEYMAP_CONFLICTS.md` (MIT; mare keeps a static table and doesn't scan configs).
- `crates/mare-shared/src/style.rs` (`cluster_width`) — grapheme-cluster width rules translated
  from pi `packages/tui/src/utils.ts` `graphemeWidth` (MIT, Copyright (c) 2025 Mario Zechner).

## Provider error handling and streaming boundaries (SPEC §8.1 part one)

`crates/mare-plugin/preset/plugins/llm.lua` (shared error classifier, retry policy, history
conversion), `provider-anthropic.lua`, `provider-openai-compat.lua`, `provider-google.lua`,
`provider-openai.lua`, and `crates/mare-binding/src/{http.rs,crashguard.rs,filelock.rs,proxyenv.rs}`:

- **pi** (`packages/ai/src/utils/retry.ts`, `provider-retry.ts`, `api/transform-messages.ts`,
  `auth/resolve.ts`; `packages/durable`), Copyright (c) 2025 Mario Zechner, MIT: the ordered error
  classifier and its wording lists (translated), Retry-After parsing and failing past the limit,
  the history conversion on a model switch, refresh under a lock with a re-check inside it, the
  request crash guard.
- **Kimi Code** (`packages/agent-core-v2/src/kosong/provider/bases/tool-call-id.ts`,
  `chat-completions-stream.ts`, `anthropic.ts`, `errors.ts`), Copyright (c) 2026 Moonshot AI, MIT:
  tool call id normalization (translated), buffering of compat tool-call arguments, stop-reason
  mapping, retryable statuses and quota codes.
- **jcode** (`crates/jcode-base/src/provider/stream_timeout.rs`,
  `crates/jcode-provider-core/src/transport.rs`), Copyright (c) 2025 Jeremy Huang, MIT: idle budget
  per effort, header timeout, fresh connections after transport failures.
- **Codex** (`codex-rs/http-client/src/custom_ca.rs`, `login/src/auth/manager.rs`,
  `login/src/auth/external_bearer.rs`, `codex-api/src/sse/responses.rs`), Copyright 2025 OpenAI,
  Apache-2.0 (see the first Codex section): custom CA precedence and hints, refresh-token failure
  messages, key-helper refresh, retry-after from rate-limit text.
- **DeepSeek Harness** (`llm-retry`, `llm-deepseek/src/adapter.ts`, `sse.ts`, `translate.ts`,
  `util/http-proxy`), MIT: transport wrapping that never wraps a user cancel, heartbeat-aware idle
  watchdog, malformed typed streams, strict tool blocks, child-process proxy variables.


## Tools, shell and session boundaries (SPEC §8.1 part three) — DeepSeek Harness, Codex, pi-rust, pi, jcode

- `crates/mare-binding/src/subenv.rs` translates DeepSeek Harness
  `subprocess/subprocess/src/index.ts` (`SENSITIVE_ENV_PATTERN`, `scrubbedParentEnv`). MIT License,
  Copyright (c) DeepSeek (see the DeepSeek Harness section).
- The persistent bash shell in `crates/mare-plugin/preset/plugins/tools.lua` (`run_persistent`:
  nonce markers around `eval -- $'…'`, exit code in the end marker, "reset, don't repair") follows
  DeepSeek Harness `shell/tool-bash-persistent/src/index.ts`. MIT License, same notice.
- `crates/mare-binding/src/platform.rs` `isolate` ports Codex `utils/pty/src/process_group.rs`
  (`set_parent_death_signal`, `detach_from_tty`). Copyright 2025 OpenAI, Apache-2.0 (see the first
  Codex section).
- `crates/mare-binding/src/outdecode.rs` is ported from pi-rust
  `crates/rpi-tools/src/output_decode.rs`. Its non-Windows encoding guess (`guess_encoding`) ports Codex
  `protocol/src/exec_output.rs` (`detect_encoding`, `looks_like_windows_1252_punctuation`;
  Apache-2.0).

```
MIT License

Copyright (c) 2025 Mario Zechner (https://github.com/earendil-works/pi)
Copyright (c) 2026 pi-rust contributors

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

- Behaviour only (no code copied): pi `bash-executor.ts` `sanitizeBinaryOutput` and `bash.ts`
  (don't wait for pipes held by background children); pi `ansi.ts` `splitIncompleteAnsiSuffix`
  (the head/tail cut in `crates/mare-binding/src/headtail.rs`); jcode `edit.rs` (the
  "only whitespace differs" hint); Codex `session_resume.rs` / `cwd_prompt.rs` (`resume_cwd`); dsh
  fs (binary refusal with type and size, file-identity keys).

## Markdown styles and terminal images (SPEC §6.5.1, §6.5.3)

- `crates/mare-tui/src/image.rs`: protocol detection by environment and the Kitty / iTerm2
  encoders follow pi `packages/tui/src/terminal-image.ts` (`detectCapabilitiesFromEnvironment`,
  `encodeKitty`, `encodeITerm2`, `calculateImageRows`); MIT, Copyright (c) 2025 Mario Zechner. The
  sixel encoder is adapted from Yazi `yazi-adapter/src/drivers/sixel.rs` (MIT, Copyright (c) 2023
  sxyazi), with quantization by the `quantette` crate; XTVERSION / DA1 detection follows Yazi
  `yazi-emulator`.
- `crates/mare-tui/src/markdown.rs`: element styles follow the sources named in SPEC §6.5.3 —
  Codex `tui/src/markdown_render.rs` and `table_key_value.rs` (Apache-2.0, see the first Codex
  section), pi `components/markdown.ts` (MIT, as above), Crush `internal/ui/styles` (MIT,
  Copyright (c) Charmbracelet, Inc.), render-markdown.nvim `settings.lua` (MIT, Copyright (c)
  MeanderingProgrammer), jcode `jcode-tui-markdown` (MIT). Designs only; no code copied verbatim
  except the callout icon code points.
- `crates/mare-cli/src/app.rs` `hyperlinks_by_env`: pi's OSC 8 terminal list (MIT, as above).
