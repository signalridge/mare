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

Test fixtures under `crates/mare-cli/tests/fixtures/third_party/codex/` come from
`https://github.com/openai/codex` at commit `5cb38e7` (Apache License 2.0,
[`licenses/Codex-Apache-2.0.txt`](licenses/Codex-Apache-2.0.txt),
[`licenses/Codex-NOTICE.txt`](licenses/Codex-NOTICE.txt)).

## Vercel AI SDK — Apache License 2.0

Test fixtures under `crates/mare-cli/tests/fixtures/third_party/vercel-ai/` come from
`https://github.com/vercel/ai` at commit `8ba3940`:

    Copyright 2023 Vercel, Inc.

    Licensed under the Apache License, Version 2.0 (the "License");
    you may not use this file except in compliance with the License.
    You may obtain a copy of the License at

        http://www.apache.org/licenses/LICENSE-2.0

    Unless required by applicable law or agreed to in writing, software
    distributed under the License is distributed on an "AS IS" BASIS,
    WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
    See the License for the specific language governing permissions and
    limitations under the License.

## magpie — MIT License

Test fixtures under `crates/mare-cli/tests/fixtures/third_party/magpie/` come from
`https://github.com/yetone/magpie` at commit `f9807c5`:

    MIT License

    Copyright (c) 2026 yetone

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

## Sublime Text default packages (sublimehq/Packages)

`crates/mare-tui/assets/syntaxes/*.sublime-syntax` (and the compiled `crates/mare-tui/assets/syntaxes.packdump`) come from
https://github.com/sublimehq/Packages at commit 1ba99a47ee234311f7e87fc9d6153d2d9e4d4d93:

    Permission to copy, use, modify, sell and distribute this software is granted. This
    software is provided "as is" without express or implied warranty, and with no claim as
    to its suitability for any purpose.

## syntect default theme

`crates/mare-tui/assets/theme.themedump` is the `base16-ocean.dark` theme shipped with syntect
(MIT, Copyright (c) 2017 Tristan Hume, Keith Hall, Google Inc and other contributors; full text
in [`licenses/syntect-MIT.txt`](licenses/syntect-MIT.txt)), originally from Chris Kempson's base16
(MIT, [`licenses/base16-MIT.txt`](licenses/base16-MIT.txt)).

`crates/mare-tui/assets/theme-light.themedump` (the light flavor's syntax colors) is the
`InspiredGitHub` theme shipped with syntect (MIT) — also one of `two_face`'s / `bat`'s bundled
light themes — by Seth Lopez (`sethlopez/InspiredGitHub.tmtheme`, MIT,
[`licenses/InspiredGitHub-MIT.txt`](licenses/InspiredGitHub-MIT.txt)).

## theme-default bundled themes — syntect, base16, InspiredGitHub, bat, and DarkNeon

The bundled theme modules under `crates/mare-plugin/preset/plugins/lua/theme-default/bundled*.lua`
separate third-party TextMate syntax themes from Mare's UI palettes and record each upstream
verbatim below (none of these eight themes are OpenAI Codex original works):

- **`base16-eighties-dark`**, **`base16-mocha-dark`**, **`base16-ocean-dark`**,
  **`base16-ocean-light`** (`bundled_base16_eighties.lua`, `bundled_base16_mocha.lua`,
  `bundled_base16_ocean_dark.lua`, `bundled_base16_ocean_light.lua`): Chris Kempson's Base16
  TextMate themes (MIT, [`licenses/base16-MIT.txt`](licenses/base16-MIT.txt)), as distributed by
  `syntect` 5.3.0 (MIT, [`licenses/syntect-MIT.txt`](licenses/syntect-MIT.txt)) and `two_face` /
  `bat`. **Modifications:** Mare added Mare UI semantic `palette` tables and packaged each theme
  as a Lua data module.
- **`inspired-github`** (`bundled_inspired_github_a.lua`, `bundled_inspired_github_b.lua`):
  `InspiredGitHub.tmTheme` by Seth Lopez (`sethlopez/InspiredGitHub.tmtheme`, MIT,
  [`licenses/InspiredGitHub-MIT.txt`](licenses/InspiredGitHub-MIT.txt)), as distributed by `syntect`
  5.3.0 (MIT, [`licenses/syntect-MIT.txt`](licenses/syntect-MIT.txt)) and `two_face` / `bat`.
  **Modifications:** Mare added a Mare UI semantic `palette` table and split the unmodified XML
  plist across two Lua string modules (`bundled_inspired_github_a.lua` and
  `bundled_inspired_github_b.lua`) to stay within the per-file line budget.
- **`ansi`**, **`base16`**, **`base16-256`** (`bundled_ansi.lua`, `bundled_base16_256.lua`):
  Derived from `sharkdp/bat` (`assets/themes/ansi.tmTheme`, `base16.tmTheme`,
  `base16-256.tmTheme`; dual-licensed MIT or Apache-2.0,
  [`licenses/bat-MIT.txt`](licenses/bat-MIT.txt),
  [`licenses/bat-Apache-2.0.txt`](licenses/bat-Apache-2.0.txt); originally Template: Chris Kempson,
  Scheme: Mitchell Kember), using the `#RRGGBB00` / `#00000001` ANSI alpha encoding paired with
  Codex's ANSI alpha conversion (`codex-rs/tui/src/render/highlight.rs`, Apache-2.0).
  **Modifications:** Mare trimmed scopes to built-in dark/light variant pairs with empty palette
  overrides so terminal defaults pass through.
- **`dark-neon`** (`bundled_dark_neon_a.lua`, `bundled_dark_neon_b.lua`): `DarkNeon.tmTheme` by
  RainyDayMedia (`https://github.com/RainyDayMedia/DarkNeon`, commit
  `174bd535dafffd68df7a6a8fd21312aff32600a4`), redistributed by `sharkdp/bat` (`assets/themes/DarkNeon`)
  and `two_face` (bundled in OpenAI Codex `BUILTIN_THEME_NAMES`). Licensed under Creative Commons
  Attribution-ShareAlike 3.0 Unported (`CC-BY-SA-3.0`; upstream notice and legal code in
  [`licenses/DarkNeon-CC-BY-SA-3.0.txt`](licenses/DarkNeon-CC-BY-SA-3.0.txt)).
  **Modifications:** The `.tmTheme` XML payload is unmodified and split across
  `bundled_dark_neon_a.lua` and `bundled_dark_neon_b.lua` only to fit the Lua file line budget;
  Mare UI semantic palette entries in `bundled_dark_neon_b.lua` are derived from the theme's colors.

## OpenAI Codex — reverse JSONL scanning (Apache License 2.0)

`crates/mare-store/src/reverse.rs` adapts the idea of Codex's
`codex-rs/rollout/src/reverse_jsonl_scanner.rs` (reading a JSONL rollout backwards in chunks)
and the session listing approach of `codex-rs/rollout/src/list.rs` and `codex-rs/state`
(metadata kept apart from the rollouts, paged listing) for `crates/mare-store/src/index/`
(no code copied). Copyright 2025 OpenAI, Apache-2.0 (see the notice above).

## OpenAI Codex — command output and process hardening (Apache License 2.0)

`crates/mare-binding/src/headtail.rs` and the head-retaining job buffer in
`crates/mare-binding/src/job.rs` adapt Codex's `codex-rs/core/src/unified_exec/head_tail_buffer.rs`
(keep the beginning and the end of long output, drop the middle, mark the omission).
`crates/mare-cli/src/hardening.rs` follows `codex-rs/process-hardening/src/lib.rs` (no core
dumps, PR_SET_DUMPABLE / PT_DENY_ATTACH, scrubbing `LD_*` / `DYLD_*`). Copyright 2025 OpenAI,
Apache-2.0 (see the first Codex section).

## OpenAI Codex — process sandbox and network proxy (Apache License 2.0)

`crates/mare-binding/src/ossandbox/` follows Codex's `codex-rs/sandboxing` (sandbox levels
read-only / workspace-write / full-access, seatbelt rules allowing outbound connections only to the
proxy's loopback port). `crates/mare-binding/src/netproxy.rs` adapts the host policy of
`codex-rs/network-proxy/src/policy.rs` (host normalization, `*.`/`**.` domain patterns, rejecting a
global `*`, and the non-public IPv4/IPv6 ranges blocked unless local access is allowed).
Its plain-HTTP checks follow `codex-rs/network-proxy/src/mitm.rs` (a request whose `Host` header
names another host than the checked target is refused; the forwarded `Host` is set to the checked
authority). Copyright 2025 OpenAI, Apache-2.0 (see the first Codex section).

Chaining the sandbox proxy to an upstream proxy (`netproxy.rs` `Upstream`, `connect_target`)
follows the design of `codex-rs/network-proxy`'s `UpstreamClient`: when mare itself runs behind a
proxy, allowed connections are tunnelled through it with `CONNECT host:port`, the proxy variables
and `NO_PROXY` matched by reqwest's own `hyper-util` matcher. Copyright 2025 OpenAI, Apache-2.0
(see the first Codex section).

## OpenAI Codex — Responses WebSocket transport (Apache License 2.0)

`crates/mare-binding/src/ws.rs` (`mare.http.websocket`) and the WebSocket path in
`crates/mare-plugin/preset/plugins/provider-openai.lua` follow Codex's
`codex-rs/codex-api/src/endpoint/responses_websocket.rs`: the `wss://…/responses` URL derived
from the HTTPS base, the `openai-beta: responses_websockets=…` header, `response.create` frames
carrying the request body, events as the same JSON as the SSE `data:` lines, wrapped `error`
events (connection-limit / `previous_response_not_found` retryable), one connection reused across
turns, the idle watchdog, and falling back to HTTPS after failures. Copyright 2025 OpenAI,
Apache-2.0 (see the first Codex section).

## OpenAI Codex — MCP client (Apache License 2.0)

`crates/mare-binding/src/mcp/` follows the structure of `codex-rs/rmcp-client` on the official
Rust SDK `rmcp`: stdio servers as child processes started from the scrubbed environment,
streamable HTTP with static headers or a bearer token, OAuth through `rmcp`'s authorization
manager with a loopback redirect listener (`perform_oauth_login.rs` shape) and a file-backed
credential store. `mcp/oauth.rs` keys stored credentials by server name plus a hash of the URL
after `oauth.rs` `compute_store_key`; `mcp/conn.rs` ports the streamable-HTTP initialize retry
(`streamable_http_retry.rs`, the 250 ms / 1 s delays on transient statuses) and disables rmcp's
response cache as `rmcp_client.rs` does. The tool-name hash suffix in
`crates/mare-plugin/preset/plugins/mcp.lua` with `crates/mare-plugin/preset/plugins/lua/mcp/` follows `codex-mcp/src/tools.rs`. Copyright 2025
OpenAI, Apache-2.0 (see the first Codex section).

The same files take design and constants from MIT-licensed projects: the 16-page listing cap
from DeepSeek Harness `packages/mcp/mcp-client/src/probe.ts` (Copyright (c) 2026 DeepSeek, see
the DeepSeek Harness section); configuration rules, OAuth options (`callbackPort`,
`authServerMetadataUrl`, pasting the redirect over SSH), the 20 KB middle cut of long results,
resource tools, server-name collision rule and `mcp.log` rotation from pi
`packages/coding-agent/docs/mcp.md` (Copyright (c) 2025 Mario Zechner, see the pi section).
No code was copied from Cursor; its CLI was consulted for design only (approvals keyed by a
configuration hash, the separate disabled-state file).

`crates/mare-binding/src/winsandbox/` (Windows default sandbox tier) adapts Codex's
`codex-rs/windows-sandbox-rs/src/token.rs` (the write-restricted token with logon + Everyone +
capability restricting SIDs and the permissive default DACL so confined PowerShell pipelines can
create pipes), `process.rs` (`CreateProcessAsUserW` with an explicit `winsta0\default` desktop)
and `winutil.rs` (`quote_windows_arg` / `argv_to_command_line`, in
`crates/mare-binding/src/platform/cmdline.rs`). Copyright 2025 OpenAI,
Apache-2.0 (see the first Codex section).

`crates/mare-binding/src/winsandbox/enhanced.rs` and `enhanced_win.rs` (Windows enhanced
sandbox tier, `mare sandbox setup`) adapt Codex's elevated path in
`codex-rs/windows-sandbox-rs/src`: dedicated sandbox accounts and group, DPAPI-protected
credentials, persisted capability SIDs per writable root (`cap.rs`), deny-read ACLs
(`deny_read_acl.rs`), WFP provider/sublayer/filters limiting the offline account to the local
proxy (`wfp.rs`, `wfp_setup.rs`) and running commands as the sandbox user (`process.rs`); the
sandbox account's own SID among the restricting SIDs (`token.rs`
`create_workspace_write_token_with_caps_and_user_from` / `get_user_sid_bytes`, kept out of the
default DACL) and the fresh SYSTEM / Administrators / read-only DACL on the sandbox and helper
directories (`bin/setup_main/win.rs` `lock_sandbox_dir`).
Copyright 2025 OpenAI, Apache-2.0 (see the first Codex section).

`crates/mare-binding/src/ptybridge.rs` and the PTY mode of the Windows sandbox runner
(`winsandbox/default_win.rs`, `run_pty`) adapt Codex's `codex-rs/windows-sandbox-rs/src/conpty/mod.rs` (the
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

## OpenAI Codex — code review prompts (Apache License 2.0)

`crates/mare-plugin/preset/plugins/review.lua` adapts the review target prompts of Codex's
`codex-rs/prompts/src/review_request.rs` (uncommitted changes, base branch with its merge base,
commit with its title) and condenses the review rubric of `codex-rs/prompts/templates/review/rubric.md`
(when to flag an issue, how to write the comment, P0–P3 priorities, the overall-correctness
verdict; Markdown output instead of Codex's JSON schema). Copyright 2025 OpenAI, Apache-2.0 (see
the first Codex section).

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
- `preset/plugins/lua/agent/tool_exec.lua`: token-budget tool-output truncation (`truncation_policy` in `models.json`).
- `preset/plugins/lua/context/instructions.lua`: AGENTS.md discovery (`core/src/agents_md.rs`: `AGENTS.override.md`
  first, root→cwd walk, byte cap, `--- project-doc ---` separator).
- `preset/plugins/lua/ui/tool_nodes.lua`, `crates/mare-tui/src/render.rs`: exec-cell display strings
  ("Exploring"/"Explored", "Running"/"Ran", "… +N lines (ctrl + t to view transcript)", `  │ `) and
  command classification (`tui/src/exec_cell/`, `core/src/parse_command.rs`).
- `crates/mare-edit/src/apply_patch.rs`: sequential hunk semantics and blank-line skipping between
  chunks (`apply-patch/src/lib.rs`, `parser.rs`).

## OpenAI Codex — protected workspace metadata (Apache License 2.0)

`crates/mare-binding/src/ossandbox/policy.rs` (`protected_subpaths`) and `realpath.rs`
(`gitdir_from_file`) follow Codex
`codex-rs/protocol/src/permissions.rs` (`default_read_only_subpaths_for_writable_root`,
`resolve_gitdir_from_file`): `.git` (or a worktree `.git` pointer file and the gitdir it names)
stays read-only inside writable roots; mare protects `.mare` the way Codex protects `.codex`.
Copyright 2025 OpenAI, Apache-2.0 (see the first Codex section).

## OpenAI Codex — approval keys, rule prefixes, executable normalization, base seccomp (Apache License 2.0)

`crates/mare-plugin/preset/plugins/permissions.lua` with `crates/mare-plugin/preset/plugins/lua/permissions/` follows Codex: the session-approval key on the
full command, directory and requested permissions (`codex-rs/core/src/tools/runtimes/shell.rs`),
the prefixes never offered as "always allow" rules (`codex-rs/core/src/exec_policy.rs`, banned
prefix suggestions), and the executable lookup key — basename, case-folded where the file system
is (`codex-rs/execpolicy/src/policy.rs`, `shell-command/src/command_safety/is_dangerous_command.rs`).
The wrapper table in `crates/mare-binding/src/danger.rs` extends the same port. The base seccomp
set (`ptrace`, `process_vm_readv`, `process_vm_writev`) in `ossandbox/prexec.rs` follows
`codex-rs/linux-sandbox/src/landlock.rs`, and the post-run removal of protected paths a
bubblewrap / Landlock / Windows command created follows `codex-rs/linux-sandbox/src/bwrap.rs`
(protected-path handling). The Linux `net_proxy` bridge (`ossandbox/netns.rs`,
`ossandbox/netns_inner.rs`) follows `codex-rs/linux-sandbox/src/proxy_routing.rs`: the per-run
0700 socket directory and its `sun_path` length rule, the stale-directory sweep by owner pid,
the host bridge (Unix socket → proxy) and the in-namespace loopback bridge (TCP → Unix socket),
and `linux_run_main.rs` / `landlock.rs` ordering (bridge, then a seccomp filter without AF_UNIX,
then exec). Copyright 2025 OpenAI, Apache-2.0 (see the first Codex section).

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
`crates/mare-plugin/preset/plugins/context.lua` with `crates/mare-plugin/preset/plugins/lua/context/` follow pi `coding-agent/docs/security.md` and
`docs/prompt-templates.md` (substitutions `$1`, `$@`, `$ARGUMENTS`, `${1:-default}`, `${@:N}`,
`${@:N:L}`). Copyright (c) 2025 Mario Zechner, MIT License (full text in the compaction section below).

Skills follow the Agent Skills format (agentskills.io) with pi's lenient validation
(`coding-agent/src/core/skills.ts` `validateName` / `validateDescription`, the directory-name
fallback, skipping only a missing description, first-wins collisions reported, symlinked duplicates
skipped silently) and pi `utils/frontmatter.ts` frontmatter splitting
(`crates/mare-binding/src/yaml.rs`). Instruction files: BOM stripping and the read-error warning
from pi `resource-loader.ts` `loadContextFileFromDir`, lossy UTF-8 and skipping blank files from
Codex `core/src/agents_md.rs`, keeping the file nearest the cwd when the budget runs out and
counting one file once by path or content from DeepSeek Harness `context/agent-instructions`
(MIT). `@file` references: quoted paths and the skip notes follow dsh `context/file-reference`
(grammar) and pi `cli/file-processor.ts` (BOM, never silent).

## DeepSeek Harness (dsh) — process sandbox (MIT License)

`crates/mare-binding/src/ossandbox/` adapts the logic of dsh's `packages/sandbox`
(`sandbox/src/escalation.ts`, `sandbox/src/roots.ts`, `sandbox-local/src/profiles.ts`,
`sandbox-policy`): the read-only → workspace-write → danger-full-access ladder and its
one-call escalation rules, the denial marker text, the extra-writable-root validation, the
Seatbelt / bubblewrap / Landlock profiles and the `SANDBOX_UNAVAILABLE` refusal. The
system-prompt sandbox nudge in `crates/mare-plugin/preset/plugins/context.lua` with `crates/mare-plugin/preset/plugins/lua/context/` follows dsh's
finding. Physical path resolution (`ossandbox::resolve`: a symlink is followed before a following `..`,
the way the kernel resolves it) follows dsh `sandbox/src/fs-sandbox/index.ts`, and the
temp/workspace disjointness check in `winsandbox/temp.rs` follows `sandbox-windows-acl/src/path-boundary.ts`.
`crates/mare-binding/src/winsandbox/` adapts `packages/sandbox/sandbox-windows-acl`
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
- Token estimate (`crates/mare-binding/src/text.rs` `tokens` / `estimate_bytes`, used by
  compaction, `/context` and the OpenAI remote trimming): 4 bytes per token from Codex
  `utils/string/src/truncate.rs` `approx_token_count`, inline image payloads replaced by a constant
  as in Codex `context_manager/history.rs` `estimate_response_item_model_visible_bytes`, the
  constant (4800 characters) from pi `compaction.ts` `ESTIMATED_IMAGE_CHARS`; the system prompt and
  tool declarations added to the estimate (Codex `estimate_token_count`).
- Later compaction fixes: earlier kept user messages compete again for the budget (Codex
  `compact.rs` collecting every user message), nothing-new returns without a model call (pi
  `compaction.ts` `prepareCompaction`), the focus reaches the turn-prefix summary (pi
  `customInstructions`), tool results cut to 2000 characters in the summary request before units
  are dropped (pi `utils.ts` `TOOL_RESULT_MAX_CHARS` / `serializeConversation`), per-block pruning
  that keeps images and separates "text pruned" from "images offloaded" (dsh
  `compaction-tool-result-pruner` tests).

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
  (Apache-2.0); clearing the scrollback (`CSI 3J`) and replaying the whole transcript on every
  resize follows Codex `custom_terminal.rs` `clear_scrollback_and_visible_screen_ansi`.
- `crates/mare-cli/src/app.rs` (`run_action`: Esc / Ctrl+C / Ctrl+D per state, SPEC §6.8.1),
  `crates/mare-binding/src/stopping.rs` and the `key/interrupt` handlers in `ui.lua`,
  `shell-mode.lua`, `compact.lua` — behaviour only, no code copied: the layered Ctrl+C and the
  two-press exit after pi `coding-agent/src/modes/interactive/interactive-mode.ts` (MIT, Copyright
  (c) 2025 Mario Zechner; also the queued-messages-back-to-the-editor rule and Esc leaving bash
  mode), Kimi Code `editor-keyboard.ts` (MIT, Copyright (c) 2026 Moonshot AI; double-Esc window,
  undo selector, `cancelCompaction`), jcode `app/input.rs` (MIT, Copyright (c) 2025 Jeremy Huang;
  recoverable clear, Ctrl+C copies a selection), and Codex `chatwidget`, `bottom_pane`,
  `approval_overlay.rs`, `app_backtrack.rs` (Apache-2.0; menus and overlays take Esc first,
  Ctrl+C in an approval cancels the turn, double-Esc only on an empty composer).
- `crates/mare-tui/src/paste.rs` — the paste-burst thresholds and the "direct insert" Enter rule
  are ported from Codex `codex-rs/tui/src/bottom_pane/paste_burst.rs` (Apache-2.0); the 150 ms
  stray-Enter guard follows jcode `app/input/paste_guard.rs` (MIT).
- `crates/mare-tui/src/winprobe.rs` — the Windows console probe (virtual-terminal input, the
  batched probe read under a deadline, console color-table fallback) is ported from Codex
  `codex-rs/tui/src/terminal_probe.rs` (`#[cfg(windows)] mod imp`, Apache-2.0).
- `crates/mare-tui/src/termcaps.rs` (`width_method`) and `crates/mare-shared/src/style.rs`
  (`WidthMethod`) — choosing a grapheme-cluster or per-code-point (`wcwidth`) width rule per
  terminal, the mode 2027 reply and an environment override: behaviour after OpenTUI
  `packages/native/src/terminal.zig` (`WidthMethod`, `OPENTUI_FORCE_WCWIDTH` /
  `OPENTUI_FORCE_UNICODE`; MIT, Copyright (c) 2025 opentui); no code copied.
- `crates/mare-tui/src/capture.rs` — capturing stdout/stderr while the TUI owns the terminal,
  `\r` resetting the current line and at most 8 lines per frame: OpenTUI `renderer.ts`
  capture-stdout (MIT, Copyright (c) 2025 opentui).
- `crates/mare-tui/src/keyconflict.rs` — known terminal key conflicts, warned once per distinct
  set: jcode `docs/KEYMAP_CONFLICTS.md` (MIT; mare keeps a static table and doesn't scan configs).
- `crates/mare-tui/src/termcaps.rs` — per-terminal capability table (truecolor, emoji width,
  kitty keyboard, known quirks; Terminal.app before macOS Tahoe draws many emoji one cell wide):
  jcode `docs/TERMINAL_CAPABILITIES.md` (MIT, Copyright (c) 2025 Jeremy Huang); data only,
  restated as a Rust table.
- `crates/mare-shared/src/style.rs` (`cluster_width`) — grapheme-cluster width rules translated
  from pi `packages/tui/src/utils.ts` `graphemeWidth` (MIT, Copyright (c) 2025 Mario Zechner).

## Provider error handling and streaming boundaries (SPEC §8.1 part one)

`crates/mare-plugin/preset/plugins/llm.lua` with `crates/mare-plugin/preset/plugins/lua/llm/` (shared error classifier, retry policy, history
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
- The persistent bash shell in `crates/mare-plugin/preset/plugins/lua/tools/bash_run.lua` (`run_persistent`:
  nonce markers around `eval -- $'…'`, exit code in the end marker, "reset, don't repair") follows
  DeepSeek Harness `shell/tool-bash-persistent/src/index.ts`. MIT License, same notice.
- `crates/mare-binding/src/platform/process.rs` `isolate` ports Codex `utils/pty/src/process_group.rs`
  (`set_parent_death_signal`, `detach_from_tty`). Copyright 2025 OpenAI, Apache-2.0 (see the first
  Codex section).
- `crates/mare-binding/src/platform/` `Terminal` (PTY children mare starts itself, SPEC §2.2 /
  §8.1): the Unix side ports Codex `utils/pty/src/pty.rs` (`spawn_process_preserving_fds`:
  `std::process::Command` with a pre-exec hook — signal reset, `setsid`, `TIOCSCTTY` — and
  `open_unix_pty` with close-on-exec ends; `close_inherited_fds_except`) plus `process_group.rs`
  (`PR_SET_PDEATHSIG` with the parent re-check; mare sends SIGKILL). The Windows side follows Codex
  `utils/pty/src/win` (`psuedocon.rs` `CreatePseudoConsole` / `CreateProcessW` with
  `STARTF_USESTDHANDLES` and invalid std handles, the resize-quirk flag and the child-`PATH` /
  `PATHEXT` program search; `procthreadattr.rs` attribute list; `job.rs`), with the process
  started `CREATE_SUSPENDED`, put in its Job Object and resumed through its main-thread handle
  instead of Codex's job attribute. Copyright 2025 OpenAI, Apache-2.0 (see the first Codex
  section). Codex took those Windows files from WezTerm (`pty` crate, MIT License, Copyright (c)
  2018-Present Wez Furlong; same MIT text as the pi-rust notice below with that copyright line).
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
- `crates/mare-edit/src/lib.rs` `line_ending_at` and the CR-seam handling in
  `crates/mare-edit/src/replace.rs` `splice` port pi `edit-diff.ts` (`getLineEndingAt`,
  `applyReplacementsToOriginal`); MIT License, same notice as above. `crates/mare-edit/src/apply_patch.rs`
  follows Codex `apply-patch` for end-of-file hunks (searched only from the end, no mid-file
  fallback) and for pure additions (inserted before a trailing empty line); Apache-2.0.
- The writer thread for terminal input in `crates/mare-binding/src/pty.rs` follows Codex
  `utils/pty/src/process.rs` (input through a channel to a dedicated writer); the bounded persistent-
  shell output in `crates/mare-plugin/preset/plugins/lua/tools/bash_output.lua` (`new_output_acc`) adapts Codex
  `unified_exec/head_tail_buffer.rs`; the UTF-8 locale and `GH_PAGER` defaults in `process_env`
  follow Codex `unified_exec` `UNIFIED_EXEC_ENV`. Apache-2.0 (see the first Codex section).
- Behaviour only: dsh `fs-local/src/fsio.ts` and `tool-fs/src/read.ts` (`FS_NOT_TEXT`,
  `FS_TOO_LARGE` checked by size and while reading, streamed reads from 10 MiB, content hash in the
  staleness check); pi `bash.ts` (timeout message with the limit and elapsed time; a detached
  group stays registered until it is empty).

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

## Package sources and git (SPEC §3.3 part one)

- `crates/mare-pkg/src/git.rs`: the git environment is ported from lazy.nvim
  `lua/lazy/manage/process.lua` `Process:env` (`GIT_TERMINAL_PROMPT=0`,
  `GIT_SSH_COMMAND="ssh -oBatchMode=yes"`, clearing `GIT_DIR` / `GIT_WORK_TREE` /
  `GIT_INDEX_FILE`) and the kill-on-timeout of `Process:guard`; local changes are counted as in
  `lua/lazy/manage/task/git.lua` `status` (`git ls-files -d -m`). `crates/mare-pkg/src/source.rs`:
  `DEFAULT_URL_FORMAT` and the 120 s default timeout come from lazy.nvim `lua/lazy/core/config.lua`
  (`git.url_format`, `git.timeout`). lazy.nvim is Apache-2.0 (github.com/folke/lazy.nvim; its LICENSE names no copyright line). Address
  classification follows git's own rules (`transport.c`, `connect.c` `url_is_local_not_ssh`,
  GPL-2.0), reimplemented from the documented behaviour; no git code was copied. Unlike lazy.nvim,
  a `core.sshCommand` from the user's git config is kept (batch mode appended), not overridden,
  and a lone `GIT_SSH` (git's precedence: `GIT_SSH_COMMAND` > `core.sshCommand` > `GIT_SSH`) is left alone.
  The Windows timeout kill (git started suspended, put in a Job Object, then resumed) follows the
  same scheme as `crates/mare-binding/src/platform/`: DeepSeek Harness
  `packages/subprocess/win32-process` (MIT, see the DeepSeek Harness section) and Codex
  `windows-sandbox-rs` `process.rs` (Apache-2.0, see the first Codex section); no code was copied.

## Package declarations, management and kernel conveniences (SPEC §3.3 "对照后补齐的部分")

- `crates/mare-config/src/lib.rs` (`mare.packages`): the opts merge of repeated declarations
  (`pkg_values`: a function transforms the opts so far, a table deep-merges with the last write
  winning, `opts_extend` paths concatenate lists) is ported from lazy.nvim
  `lua/lazy/core/plugin.lua` `M._values`; the files an `import` reads (`<mod>.lua`,
  `<mod>/init.lua`, `<mod>/*.lua`, `<mod>/<dir>/init.lua`, each module once) follow
  `lua/lazy/core/util.lua` `lsmod` and `Spec:import`. lazy.nvim is Apache-2.0
  (github.com/folke/lazy.nvim).
- `crates/mare-pkg/src/lib.rs`: the clone flags (`--filter=blob:none`, `--recurse-submodules`
  unless `submodules = false`, `--origin=origin`, `-c core.autocrlf=false`) and the default
  concurrency 8 come from lazy.nvim `lua/lazy/manage/task/git.lua` and `lua/lazy/core/config.lua`;
  keeping disabled packages' lock entries and recording the branch follow `lua/lazy/manage/lock.lua`;
  listing new commits after an upgrade follows `task/git.lua` `log`. Installing each package on its
  own and writing the lock after each one follows the design of Yazi `yazi-cli/src/package/package.rs`
  (MIT, github.com/sxyazi/yazi); no Yazi code was copied.
- Extras dependencies, "not managed by the panel", sorted saving and `/news` follow LazyVim
  `lua/lazyvim/util/extras.lua`, `plugins/xtras.lua` and `util/news.lua` (Apache-2.0,
  github.com/LazyVim/LazyVim) — design only.
- `mare.keymap.set` options (`desc`, `unique`, several modes, an undo handle), `mare.deprecate` and
  `mare.loader.reset` follow the documented behaviour of Neovim's `vim.keymap.set`,
  `vim.deprecate` and `vim.loader` (Apache-2.0, github.com/neovim/neovim); no Neovim code was
  copied. `ctx:once`, `ctx:after` and `ctx:every` follow Cordis `events.ts` / `timer` (MIT) by
  design.

## cordis-lua (vendored, MIT) — Lua port of Cordis (MIT)

- `crates/mare-kernel/lua/cordis/` is a byte-for-byte copy of cordis-lua (github.com/signalridge/cordis-lua,
  MIT, the revision in `crates/mare-kernel/lua/cordis/VENDOR`), itself a port of Cordis
  (github.com/cordiverse/cordis, MIT, Copyright (c) 2021-present Shigma). Its `LICENSE` and `NOTICE`
  are kept next to it; `scripts/vendor-cordis.sh` refreshes and checks the copy.

## Input editor and TUI performance (Codex Apache-2.0, pi MIT)

- `crates/mare-tui/src/editor.rs`: word motion ports Codex `codex-rs/tui/src/bottom_pane/textarea.rs`
  (`WORD_SEPARATORS`, `split_word_pieces`, `beginning_of_previous_word`, `end_of_next_word`: Unicode
  word bounds split further at ASCII punctuation); the history gate follows
  `chat_composer_history.rs` `should_handle_navigation` (empty input, or the untouched recalled entry
  with the cursor at its start or end); placeholders expand in one pass over their positions, as in
  `chat_composer.rs` `expand_pending_pastes`; per-line wrap results are cached as in the textarea's
  wrap cache. Copyright 2025 OpenAI, Apache-2.0 (see the first Codex section).
- `crates/mare-tui/src/editor.rs`: the kill ring (consecutive kills accumulate, backward kills
  prepend, Alt+Y yank-pop rotates) ports pi `packages/tui/src/kill-ring.ts` and the kill/yank logic
  of `packages/tui/src/components/editor.ts`; undo units start at whitespace (`insertCharacter`);
  Up-recall puts the cursor at the start and Up on a draft's first row jumps to its start
  (`navigateHistory`, `moveToLineStart`). `crates/mare-tui/src/term_input.rs` `EscJoin`: the 10 ms
  escape timeout of pi `packages/tui/src/stdin-buffer.ts` (itself based on OpenTUI, MIT,
  Copyright (c) 2025 opentui). Copyright (c) 2025 Mario Zechner, MIT License (full text in the
  compaction section above).

## URL-preserving wrap and UI details (SPEC N3; Codex Apache-2.0)

- `crates/mare-shared/src/style.rs` `is_url_like` and the never-break-a-URL rule in
  `wrap_line_indent` port Codex `codex-rs/tui/src/wrapping.rs` (`is_url_like_token`,
  `is_absolute_url_like`, `is_bare_url_like`, `url_preserving_wrap_options`), rewritten without
  the `url` crate. Copyright 2025 OpenAI, Apache-2.0 (see the first Codex section).
- `crates/mare-tui/src/keyconflict.rs` `ambiguous` follows the load-time check of Codex
  `codex-rs/tui/src/keymap.rs` `validate_conflicts` (rejecting bindings that can never fire); the
  code is mare's own (Codex's keymap is action → keys, mare's key → action).

## Providers and streaming (pi MIT, Codex Apache-2.0)

- `crates/mare-plugin/preset/plugins/provider-openai-compat.lua`: `parse_usage` translates pi
  `packages/ai/src/api/openai-completions.ts` `parseChunkUsage` (cache reads from
  `prompt_tokens_details.cached_tokens` / `prompt_cache_hit_tokens` / Kimi's top-level
  `cached_tokens`, cache writes from `cache_write_tokens`, input clamped at 0, reasoning tokens);
  tool-call deltas are matched by index, then id, as in `ensureToolCallBlock` there.
- `provider-openai.lua`: Responses usage with `cache_write_tokens` and the input clamp follow pi
  `openai-responses-shared.ts`; `server_is_overloaded` / `slow_down` → overloaded follows Codex
  `codex-rs/codex-api/src/sse/responses.rs` `is_server_overloaded_error`.
- `provider-anthropic.lua`: `message_delta` usage fields override only when present, as in pi
  `anthropic-messages.ts`.
- `provider-google.lua`: fallback tool-call ids from name, time and a counter, as in pi
  `google-generative-ai.ts`.
- `lua/llm/api_errors.lua`: `with_response` closes provider responses on every exit path, after Codex
  `sse/responses.rs` `process_sse`; `stream_error` classifies mid-stream error events by code as
  Codex does for `response.failed`; the 0.5 s → 8 s backoff follows pi `utils/provider-retry.ts`.

Copyright (c) 2025 Mario Zechner, MIT License (full text in the compaction section above);
Copyright 2025 OpenAI, Apache-2.0 (see the first Codex section).

## OpenAI Codex — headless prompt from stdin (Apache License 2.0)

`read_stdin_prompt` / `prompt_with_stdin` in `crates/mare-cli/src/main.rs` follow Codex's
`codex-rs/exec/src/lib.rs` (`read_prompt_from_stdin`, `prompt_with_stdin_context`, `resolve_prompt`:
`-` forces stdin, a missing prompt reads piped stdin, a prompt argument gets piped stdin appended as
a `<stdin>…</stdin>` block); the tests in `crates/mare-cli/tests/suite/cli.rs` follow
`codex-rs/exec/tests/suite/prompt_stdin.rs`. Copyright 2025 OpenAI, Apache-2.0 (see the first Codex
section).

## Login and provider management (SPEC §3.3.2) — Codex (Apache-2.0), pi (MIT)

- `login_device` in `crates/mare-plugin/preset/plugins/provider-openai.lua` ports Codex
  `codex-rs/login/src/device_code_auth.rs` (the `/api/accounts/deviceauth/usercode` and `/token`
  endpoints, 403/404 = still pending, the 15-minute limit, the code exchange with the
  `{issuer}/deviceauth/callback` redirect URI and the anti-phishing note);
- `revoke` there ports Codex `codex-rs/login/src/auth/revoke.rs` (revoke the refresh token, else the
  access token, at `/oauth/revoke` with `token_type_hint`; a failure doesn't keep the login);
- the refresh-failure classification in `token_request` follows Codex
  `codex-rs/login/src/auth/manager.rs` (`classify_refresh_token_failure`: only a 401 or a known
  `refresh_token_*` code is permanent);
- the callback fallback port (1455, then 1457) follows Codex `codex-rs/login/src/server.rs`;
- `mare login [--with-api-key | --device-auth]`, `mare login status`, `mare logout`
  (`crates/mare-cli/src/login_cmd.rs`) follow Codex `codex-rs/cli/src/login.rs`;
- `mare.state` (`crates/mare-binding/src/statefile.rs`) follows the design of pi
  `packages/coding-agent/src/core/settings-manager.ts` (locked atomic read-modify-write, an
  unparseable file is never overwritten).

Copyright 2025 OpenAI, Apache-2.0 (see the first Codex section); Copyright (c) 2025 Mario Zechner, MIT (full text in the compaction section).

## Session storage and the session UI (SPEC §3.6, §5.3.2) — Codex (Apache-2.0), pi (MIT), DeepSeek Harness (MIT)

Behaviour and structure ported, no code copied verbatim:

- `crates/mare-store/src/reverse.rs`: the reverse line iterator yields `Result` so a failed read
  ends the scan as an error instead of looking like the start of the file (Codex
  `codex-rs/rollout/src/reverse_jsonl_scanner.rs`); `crates/mare-store/src/lib.rs` streams the
  strict validation and parse in bounded chunks the same way;
- `crates/mare-store/src/lib.rs` `delete_session`: delete under the session's lock, refuse while
  it is open elsewhere, take the sub-agent sessions along, and drop the index row instead
  of rebuilding the index (Codex `codex-rs/thread-store/src/local/delete_thread.rs`); `open_existing`: a resumed
  path must exist, never re-created headerless (pi `session-manager.ts` setSessionFile, Codex
  `rollout/src/session_index_tests.rs`); the parent-directory fsync after creating a session file (dsh
  `generation.ts`);
- `crates/mare-store/src/index/scan.rs`: a torn last line is never indexed and waits for the
  next catch-up (Codex `session_index_tests.rs`);
- `crates/mare-plugin/preset/plugins/lua/session/fork.lua`: fork copies labels and prunes with the entries
  (pi `session-manager.ts` createBranchedSession, `labels.test.ts`); `set_leaf` refuses an unknown
  id (pi `branch()`); explicit lock release when a resume fails half-way (dsh `lease.ts`); a
  missing session directory is reported, not silently replaced (pi `session-cwd.ts`); the tree
  view's node kinds, filters, folding, labels and the three-way branch-summary question (pi
  `tree-selector.ts`, `interactive-mode.ts`); the /resume picker's sort / named-only / rename /
  delete-with-confirmation / lazy preview / fork nesting (Codex `tui/src/resume_picker.rs`, pi
  `session-selector.ts`); a draft is never overwritten (pi `interactive-mode.ts`);
- `crates/mare-plugin/preset/plugins/ui.lua` with `crates/mare-plugin/preset/plugins/lua/ui/`, `crates/mare-cli/src/app.rs`: Esc Esc rewinds only
  with an empty input (Codex `tui/src/app_backtrack.rs` composer_is_empty).

Copyright 2025 OpenAI, Apache-2.0 (see the first Codex section); Copyright (c) 2025 Mario Zechner,
MIT (full text in the compaction section); DeepSeek Harness, MIT (license text in the dsh section).

## SQLite (public domain) and rusqlite (MIT)

The session metadata index (`crates/mare-store/src/index/`, SPEC §6.7) is an SQLite database
accessed through rusqlite (https://github.com/rusqlite/rusqlite), a regular crates.io dependency
of `mare-store`, with its `bundled` feature: libsqlite3-sys compiles the SQLite amalgamation
(https://sqlite.org) into the mare binary.

SQLite is in the public domain:

    The author disclaims copyright to this source code. In place of a legal notice, here is a
    blessing:
        May you do good and not evil.
        May you find forgiveness for yourself and forgive others.
        May you share freely, never taking more than you give.

rusqlite and libsqlite3-sys: Copyright (c) 2014-2021 The rusqlite developers. MIT License (full
text as in the compaction section).

## termina (MIT OR MPL-2.0, used under MIT)

termina (https://github.com/helix-editor/termina) is a regular crates.io dependency of `mare-tui`
(terminal input, raw mode, window size). `crates/mare-tui/src/tty.rs` (`Events`) follows the shape
of termina's `EventStream` (a helper thread that waits on the shared reader only while the stream
is polled) and changes it so a failed read (EOF / EIO) is handed to the stream instead of retried.

Copyright (c) 2025 Michael Davis. MIT License (full text as in the compaction section).

## Background jobs and notifications (SPEC §5.7, §6.8) — DeepSeek Harness, Codex, Kimi Code

- `crates/mare-plugin/preset/plugins/lua/tools/bash_run.lua` (`command_handle`): a command moved to the
  background is tracked as its own job that ends on its end marker, never the persistent shell,
  after DeepSeek Harness `shell/tool-bash/src/index.ts` (the command's own execution is promoted).
  MIT License, Copyright (c) DeepSeek (license text in the dsh section).
- `crates/mare-plugin/preset/plugins/notify.lua` `cmd`: an external program told about a finished
  turn with a JSON object whose kebab-case fields (`type = "agent-turn-complete"`, `turn-id`, `cwd`,
  `last-assistant-message`) follow Codex `hooks/src/legacy_notify.rs` (config `notify`); mare sends
  it on stdin instead of argv. Copyright 2025 OpenAI, Apache-2.0 (see the first Codex section).
- Ctrl+B moving every running foreground command to the background follows Kimi Code
  `apps/kimi-code/src/tui/utils/foreground-task.ts` (`pickForegroundTasks`: detach them all).
  Behaviour only, no code taken. MIT License, Copyright (c) Moonshot AI.

## SSE decoder — sse-stream 0.3.0 (MIT OR Apache-2.0), eventsource-parser (MIT)

`crates/mare-binding/src/sse/parser.rs`, `sse/parser/scan.rs`, `sse/parser/data.rs` and the
stream adapter `Blocks` in `sse/mod.rs` are ported from sse-stream 0.3.0
(https://github.com/4t145/sse-stream, `src/stream/parser.rs`, `parser/scan.rs`, `parser/data.rs`,
`src/stream.rs`): the line state machine, the memchr line-end scan, fragmented data values
appended straight into the data buffer, the 64 KiB retained-scratch bound. mare's changes: comments
go to a callback (feeding the idle watchdog) instead of DEBUG tracing, no `strict-fields`, std-only
UTF-8 validation, size caps per line and per event, and WHATWG dispatch (last event ID buffer, no
event for a block without data) on top of the raw blocks. The server-side body / keep-alive and
the encoder are not ported. `sse/parser/data_tests.rs` and the `[sse-stream]` cases in
`sse/tests.rs` are ported from its `src/stream/parser/data/tests.rs`, `src/body/tests.rs` (decode
half) and `tests/` (`test_bytes_parse/*`, `test_data_capacity.rs`, `test_utf8.rs`). Used under
the MIT License:

    MIT License

    Copyright (c) 2024 4t145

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

The `[eventsource-parser]` cases in `crates/mare-binding/src/sse/tests.rs` are translated from
eventsource-parser 4.1.3 (https://github.com/rexxars/eventsource-parser, commit
f46b5575f72682527ed936763983bdda0e1283f5, `test/parse.test.ts`, `test/fixtures.ts`).
Copyright (c) 2026 Espen Hovlandsdal, MIT License (same text as above).

## Kimi Code — default system prompt (MIT License)

The default system prompt sections `approach`, `rules` and `output` of
`crates/mare-plugin/preset/plugins/` (the prompt text registered by `lua/context/persona.lua` and
`lua/context/rules.lua`) reuse, verbatim or lightly adapted, sentences of Kimi Code's
`packages/agent-core-v2/src/app/agentProfileCatalog/system.md` (lines 9, 13, 15, 17, 21, 23, 25,
41, 45, 47, 49; the verification sentence at line 47 is shortened) and of
`packages/agent-core-v2/src/app/agentProfileCatalog/profile-shared.ts` (`DEFAULT_REPLY_STYLE_GUIDE`,
line 110). The compaction sentence in `output` is reworded after `system.md` line 55.
Copyright (c) 2026 Moonshot AI, MIT License (full text in the Kimi Code log-redaction section above).

## DeepSeek Harness (dsh) — default persona sentence (MIT License)

The persona sentence of the default system prompt ("You are a coding agent powered by the {{model}}
model, running in mare.", `crates/mare-plugin/preset/plugins/lua/context/persona.lua`) adapts the
`personaPrefix` of dsh's `packages/bundle/headless/cordis.patch.yml` (lines 9-12), with "running
in mare" added.
Copyright (c) 2026 DeepSeek, MIT License (license text in the dsh section above).

## OpenAI Codex — default system prompt (Apache License 2.0)

The `approach` and `deliverables` sections of mare's default system prompt, and one sentence of
`output` (`crates/mare-plugin/preset/plugins/lua/context/persona.lua`, `lua/context/rules.lua`),
are adapted from the `base_instructions` of the gpt-5.5 entry in Codex's
`codex-rs/models-manager/models.json` (sections "Autonomy and persistence", "Frontend guidance" and
"Working with the user"). The text was modified: rewritten from first person into imperative
sentences, shortened and merged, the sentence about `exec_command` removed.
Copyright 2025 OpenAI, Apache-2.0 (see the first Codex section).

## OpenAI Codex — enhanced Windows private desktop and token launch

Upstream: https://github.com/openai/codex at
`5548c95d66e29aeb994a982db8a378d9453694b0` (Apache-2.0).
The enhanced launch behavior in `crates/mare-binding/src/winsandbox/desktop_win.rs`,
`default_win.rs`, and `enhanced_win.rs` adapts
`codex-rs/windows-sandbox-rs/src/desktop.rs`, `token.rs`, `process.rs`,
`elevated/runner_client.rs`, and `bin/command_runner/win.rs`.
Modifications: mare error/handle types, shared default/enhanced runner,
per-login private desktop, restricted-token privilege handling, and existing mare stdio/job lifecycle.
See [the full Apache-2.0 license](licenses/Codex-Apache-2.0.txt) and
[the unchanged upstream NOTICE](licenses/Codex-NOTICE.txt), including OpenAI and Ratatui notices.

## OpenAI Codex — Windows NUL capability grants and process startup

`crates/mare-binding/src/winsandbox/default_win.rs` adapts
`codex-rs/windows-sandbox-rs/src/acl.rs::allow_null_device`, the capability grant
call sequence in `src/bin/command_runner/win.rs`, and the Unicode environment
block and console-mode handling in `src/process.rs`, from `openai/codex` commit
`5548c95d66e29aeb994a982db8a378d9453694b0`. Modified for mare: batch the selected
capability SIDs into a noninheritable NUL DACL update using the canonical Win32
device path, carry lossless UTF-16 environment pairs from the launch request to
both pipe and ConPTY children, and retain mare's existing outer job ownership.
Copyright 2025 OpenAI, Apache-2.0. See
[the full license](licenses/Codex-Apache-2.0.txt) and
[the upstream NOTICE](licenses/Codex-NOTICE.txt).
## OpenAI Codex — enhanced account-runner IPC framing

Upstream: https://github.com/openai/codex at
`5548c95d66e29aeb994a982db8a378d9453694b0` (Apache-2.0).
`crates/mare-binding/src/winsandbox/runner_ipc.rs` adapts
`codex-rs/windows-sandbox-rs/src/elevated/ipc_framed.rs`.
Modifications: mare RunnerArgs and lossless UTF-16 environment payload, bounded framing
and mare stdio frame kinds. See [Apache-2.0](licenses/Codex-Apache-2.0.txt) and the
[unchanged upstream NOTICE](licenses/Codex-NOTICE.txt), including OpenAI and Ratatui notices.

## OpenAI Codex — enhanced account-runner IPC

Upstream: https://github.com/openai/codex at
`5548c95d66e29aeb994a982db8a378d9453694b0` (Apache-2.0).
`crates/mare-binding/src/winsandbox/enhanced_ipc_win.rs`, `runner_ipc.rs`,
and the account launch in `enhanced_win.rs` adapt
`codex-rs/windows-sandbox-rs/src/elevated/runner_client.rs`, `runner_pipe.rs`, and `ipc_framed.rs`.
Modifications: mare RunnerArgs and lossless UTF-16 environment payload, bounded framing,
local nonce pipe pairs with process-ID authentication, existing stdio/ConPTY byte bridges,
and suspended creation followed by job assignment before resume. The logon command line
contains only transport names; request payload is sent over IPC. Error-mode flags and
restoration follow upstream. See [Apache-2.0](licenses/Codex-Apache-2.0.txt) and the
[unchanged upstream NOTICE](licenses/Codex-NOTICE.txt), including OpenAI and Ratatui notices.

The WFP adaptation also resides in `crates/mare-binding/src/winsandbox/enhanced_wfp_win.rs`,
from Codex `codex-rs/windows-sandbox-rs/src/wfp.rs` at the same commit. IPC pipe DACLs
follow `elevated/runner_pipe.rs:55` (only the target sandbox account); no SYSTEM ACE is added.

The bounded startup adaptation also lives in `crates/mare-binding/src/winsandbox/ipc_io_win.rs`:
Codex `elevated/runner_client.rs:159-166,443-476` supplies the complete SpawnReady deadline
contract; mare uses owned Win32 overlapped operations and drains cancellation rather than
leaving helper threads. `default_win.rs` calls the readiness acknowledgement after actual
process creation; self-test stdin follows Codex `process.rs:302-310` closed-input handling.
Enhanced read-only selection follows `spawn_prep.rs:169-173` and
`bin/command_runner/win.rs:269-287` with a distinct ungranted capability identity.

## Codex — bounded headless stdout I/O

`crates/mare-cli/src/headless_output.rs` adapts
`codex-rs/app-server-transport/src/transport/stdio.rs:79-99,136-149` at
`336b19ab26e0d4e36b16d8a21d668632cd800207` (Apache-2.0; Copyright 2025 OpenAI).
Modifications: owned platform stdout duplicate instead of the global stdio lock,
capacity-one records with explicit complete-line flush acknowledgements and I/O error delivery.
The existing full [Apache license](licenses/Codex-Apache-2.0.txt) and
[Codex NOTICE](licenses/Codex-NOTICE.txt) remain applicable.
Flush ordering also follows dsh `packages/sdk/protocol/src/transport.ts:168-178` at
`39163dd30f703a79079e2d2446545cff3c453738` (MIT; see DeepSeek Harness section).

## OpenAI Codex — bundled model themes (Apache License 2.0)

`crates/mare-plugin/preset/plugins/lua/theme-default/bundled_codex_models.lua` includes the six
model-named TextMate themes (`ada`, `babbage`, `curie`, `cushman`, `dali`, `davinci`) from OpenAI
Codex (`openai/codex@336b19ab26`, originally added in `907b751eab`),
`codex-rs/tui/assets/themes/*.tmTheme` and `codex-rs/tui/src/render/model_themes.rs`.
**Modifications:** Packaged as Mare Lua theme tables with each theme's `codex.accent` mapped to
the Mare palette `accent` slot and bundled via `bundled.lua`.

OpenAI Codex
Copyright 2025 OpenAI

Licensed under the Apache License, Version 2.0 ([`licenses/Codex-Apache-2.0.txt`](licenses/Codex-Apache-2.0.txt)
and the first Codex section above). Upstream `NOTICE` attribution retained in
[`licenses/Codex-NOTICE.txt`](licenses/Codex-NOTICE.txt):

    This project includes code derived from Ratatui (https://github.com/ratatui/ratatui), licensed under the MIT license.
    Copyright (c) 2016-2022 Florian Dehau
    Copyright (c) 2023-2025 The Ratatui Developers

## Vercel AI SDK — test stream fixtures (Apache License 2.0)

`crates/mare-cli/tests/fixtures/third_party/vercel-ai/*.chunks.txt` are unmodified stream
fixtures from Vercel AI SDK (`vercel/ai@8ba3940`):
- `packages/openai-compatible/src/chat/__fixtures__/placeholder-first-chunk.chunks.txt`
- `packages/anthropic/src/__fixtures__/anthropic-message-delta-input-tokens.chunks.txt`
- `packages/anthropic/src/__fixtures__/anthropic-fallback-mid-output.chunks.txt`
- `packages/openai/src/responses/__fixtures__/github-copilot-id-rotation.1.chunks.txt`
- `packages/google/src/__fixtures__/google-stream-tool-call-array-arguments-missing-terminal-function-call.chunks.txt`

    Copyright 2023 Vercel, Inc.
    Licensed under the Apache License, Version 2.0
    ([`licenses/vercel-ai-Apache-2.0.txt`](licenses/vercel-ai-Apache-2.0.txt)).

## DeepSeek Harness (dsh) — bounded recurrence arithmetic (MIT License)

`crates/mare-binding/src/time/recurrence.rs` translates the bounded UTC-shaped wall-period
algorithm, DTSTART defaults, actual-instant COUNT, DST gap/fold rules and validation profile
from dsh `packages/util/time/src/rrule.ts` (commit fcc0ad4621, lines 270-410 and 500-634).
`time/cron.rs` follows the five-field Vixie matching/validation contract in
`packages/util/time/src/cron.ts` (lines 18-110, 145-244). Adapted to Rust, jiff and the public pure
`mare.time.query` API; the Rust `rrule` dependency only enumerates bounded UTC periods.
Copyright (c) 2026 DeepSeek. Full MIT license: `crates/mare-binding/src/time/LICENSE.dsh`
(and the dsh MIT section above).

## Magpie — MIT License

`crates/mare-binding/src/netauth.rs` adapts special-range IPv6 checks (NAT64 `64:ff9b::/96`,
6to4 `2002::/16`, Teredo `2001::/32`, `64:ff9b:1::/48`, `2001:2::/48`, `100::/64`, `fec0::/10`,
`::/96`) and fake-IP resolution shape / local-proxy routing logic from Magpie
(`internal/netguard/netguard.go` and `internal/gateway/image_fetch_guard.go`, commit
`923cc8747fd09dddd0e6f9e227cf62bdb522d1b5`):

    MIT License

    Copyright (c) 2026 yetone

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

## Third-party provider test fixtures (pi-mono, oh-my-pi, opencode, docker-agent, Codex)

Additional provider replay fixtures under `crates/mare-cli/tests/fixtures/third_party/`:

- `crates/mare-cli/tests/fixtures/third_party/pi-mono/` (`earendil-works/pi-mono@7ce13c0`, MIT License, `Copyright (c) 2025 Mario Zechner`, [`licenses/pi-mono-MIT.txt`](licenses/pi-mono-MIT.txt)).
- `crates/mare-cli/tests/fixtures/third_party/oh-my-pi/` (`can1357/oh-my-pi@4193d01`, MIT License, `Copyright (c) 2025 Mario Zechner`, `Copyright (c) 2025-2026 Can Bölük`, `Copyright (c) 2026 Stencil Labs, Inc.`, [`licenses/oh-my-pi-MIT.txt`](licenses/oh-my-pi-MIT.txt)).
- `crates/mare-cli/tests/fixtures/third_party/opencode/` (`anomalyco/opencode@367d24b`, MIT License, `Copyright (c) 2025 opencode`, [`licenses/opencode-MIT.txt`](licenses/opencode-MIT.txt)).
- `crates/mare-cli/tests/fixtures/cassettes/opencode/` (`anomalyco/opencode@0e447fc`, cassettes copied unchanged; MIT License, `Copyright (c) 2025 opencode`, [`licenses/opencode-MIT.txt`](licenses/opencode-MIT.txt)).
- `crates/mare-cli/tests/fixtures/third_party/docker-agent/` (`docker/docker-agent@e4d121b`, Apache License 2.0, [`licenses/docker-agent-Apache-2.0.txt`](licenses/docker-agent-Apache-2.0.txt); upstream repository has no `NOTICE` file).
- `crates/mare-cli/tests/fixtures/third_party/codex/` (`openai/codex@5cb38e7`, Apache License 2.0, `Copyright 2025 OpenAI`, [`licenses/Codex-Apache-2.0.txt`](licenses/Codex-Apache-2.0.txt), [`licenses/Codex-NOTICE.txt`](licenses/Codex-NOTICE.txt)).

See each directory's `SOURCES.md` for per-file upstream paths, commits, and any extraction/modification notes.
