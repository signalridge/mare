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
  prompt, the turn-prefix prompt, the system prompt), plus the conversation serialization, the
  cumulative read/modified file lists, the split-turn handling and the cut-point rules.
- **OpenAI Codex** (`openai/codex`, Apache-2.0, see the first Codex section): the remote compaction
  call and replay (`codex-api/src/endpoint/compact.rs`, `core/src/compact_remote.rs`: `/responses/compact`
  request shape, developer items dropped from the compacted history), the recent-user-message budget
  and order (`core/src/compact.rs` `COMPACT_USER_MESSAGE_MAX_TOKENS`, `build_compacted_history`: user
  messages first, summary last), the 0.9 × window trigger cap and the long-session warning.
- **DeepSeek Harness** (`deepseek-ai/deepseek-harness`, MIT, license text in the dsh section above):
  `packages/compaction/compaction-tool-result-pruner` (head/tail defaults 8192 / 4096 / 1024 code
  points and the "tool result middle pruned" marker), `compaction-image-offload` (oldest input-message
  images first, assistant output untouched), prune-then-remeasure, the prefix-replay summary request
  and the "summary longer than its input" check.
- **Kimi Code** (`MoonshotAI/kimi-code`, MIT): the context-recovery footer
  (`packages/agent-core-v2/src/agent/fullCompaction/context-recovery-footer.md`, adapted to mare's
  session log), the image placeholder wording (`contextProjector/mediaProjection.ts`), at most 3
  consecutive overflow compactions, the live todo list appended to the summary, and discarding a
  summary when the history changed meanwhile.
- **oh-my-pi** (`can1357/oh-my-pi`): design reference only (windowed folding, hysteresis band, pruning
  after the cache boundary); no code copied.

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
  handoff, the exit reset list and terminal liveness polling: jcode `jcode-tui/src/tui/mod.rs`,
  `app/commands.rs`, `docs/TERMINAL_CAPABILITIES.md`, `terminal_liveness.rs` (MIT).
- `crates/mare-tui/src/out.rs` — label cleaning for the window title and the 100 KB OSC 52 cap:
  Codex `terminal_title.rs`, `clipboard_copy.rs`.
- `crates/mare-shared/src/ansi.rs` — the streaming filter's rule set merges pi
  `coding-agent/src/utils/ansi.ts` (MIT, Copyright (c) 2025 Mario Zechner), DeepSeek Harness
  `terminal/terminal-bash/src/sanitize.ts` (MIT), Kimi Code `tui/utils/shell-output.ts` (MIT,
  Copyright (c) 2026 Moonshot AI) and Codex `ansi-escape` / `terminal_hyperlinks.rs`.
- `crates/mare-shared/src/profile.rs` (slow-frame ring) — jcode `TUI_SLOW_FRAME`.
