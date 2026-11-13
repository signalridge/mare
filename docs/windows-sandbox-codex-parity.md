# Enhanced Windows sandbox launch parity

Reference: OpenAI Codex commit `5548c95d66e29aeb994a982db8a378d9453694b0`.
All upstream paths below are relative to `codex-rs/windows-sandbox-rs/src/`.

| Step | Codex source | mare implementation |
| --- | --- | --- |
| Start dedicated-account runner without loading a profile | `elevated/runner_client.rs:310-375` | `enhanced_win.rs::run_as`, logon flags zero |
| Acquire account token and add its identity to restricting SIDs | `bin/command_runner/win.rs:269-287`, `token.rs:435-445` | `default_win.rs::restricted_token`, verified account SID |
| Find login SID, including linked-token fallback | `token.rs:194-276` | `default_win.rs::logon_sid` |
| Order capability, extra identity, login, Everyone; disable privileges; LUA and write restriction | `token.rs:448-494` | `default_win.rs::restricted_token` |
| Default DACL excludes account identity; enable change-notify privilege | `token.rs:496-505`, `token.rs:319-347` | `default_win.rs::restricted_token`, adapted `enable_single_privilege` |
| Create randomly named desktop, replace DACL with full-access login SID ACE, close on failure and on owner drop | `desktop.rs:95-212` | `desktop_win.rs::LaunchDesktop::enhanced`, 128-bit random suffix |
| Select WinSta0 private desktop explicitly | `desktop.rs:67-85`, `process.rs:105-125`, `conpty/mod.rs:125-137` | both pipe and ConPTY calls use `launch_desktop` and `STARTUPINFOEXW.lpDesktop` |
| Limit inherited handles to stdio | `process.rs:116-150` | pipe launch uses `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` |
| Preserve owner for child lifetime | `process.rs:182-187`, `conpty/mod.rs:137` | runner retains `LaunchDesktop` through child wait |

The adapted privilege helper retains upstream code structure. Desktop and launch integration translate
upstream Win32 calls into mare's existing `String` errors, `windows-sys` 0.61 pointer handles,
shared runner and PTY bridge. Source headers, the Apache-2.0 license, and the complete upstream
NOTICE are included; the exact source files and modifications are registered in THIRD_PARTY_NOTICES.md.

The default sandbox retains its existing low-integrity, service-station desktop support.
The enhanced sandbox inherits its dedicated account's integrity, as Codex does; it does not apply
the default tier's additional low-integrity lowering. Enhanced startup requires the runner to be
attached to WinSta0 and fails explicitly otherwise. No failure falls back to Default or an
unconfined process. The station precondition prevents claiming WinSta0 while actually creating
a desktop in a noninteractive service station (CreateDesktopW creates in the caller's station).

mare retains its existing outer runner, stdio transport, suspended creation, and kill-on-close job:
account-runner job assignment precedes resume, resume failure terminates it, and the outer owner
retains the job until the account runner exits. Codex's named-pipe SpawnRequest protocol and its
public API types are not compatible with mare's RunnerArgs/stdio bridge; replacing that protocol
is outside this launch parity change. Codex's process job attribute maps to mare's existing inherited
runner job, including ConPTY children. Windows behavior tests must verify this integration before merge.

Validation added:

- Real Win32 desktop test: unique names, WinSta0 selection, one full-access login SID ACE,
  destruction after owner drop, and explicit refusal on another station.
- Real Win32 token test: capability/account/login/Everyone restricted SID membership and order.
- Enhanced CLI regression: query the actual confined PowerShell desktop through user32 in two
  pipe executions and one ConPTY execution; all require private WinSta0 names and unique desktops.
- Existing enhanced enforcement probes remain: workspace write allowed; helper, sandbox directory,
  and real user profile writes denied; helper DACL and bytes preserved.

Windows execution is pending the end of the separately running final acceptance. No shared Windows
checkout or target was changed during implementation. Linux tests and Windows Rust type checking
cannot establish actual Windows desktop, account-logon, and ConPTY behavior.
