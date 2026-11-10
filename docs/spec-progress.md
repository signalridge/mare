# SPEC progress and evidence

This is a checkpoint against the current, uncommitted worktree, not a release or a claim that
every requirement has been audited. SPEC §7 contains 11 coarse core milestone groups (six in
stage one and five in stage two). All 11 have corresponding implementation surfaces in this
tree. That is a **presence count**, not a percentage of project completion: each group contains
many requirements with different costs and verification needs.

Performance values in this checkpoint are diagnostic references, not completion or commit gates,
per the user's 2026-11-10 decision. Earlier references to a `--check` failure describe that
command's historical behavior; it now fails only when measurements are incomplete or invalid.

| SPEC §7 group | Current evidence | What remains to establish completion |
|---|---|---|
| 1.1 primitives | `crates/mare-binding/src/` contains process, filesystem, HTTP/SSE, task and UI bindings; `mare-store` implements storage | Verify the complete API and failure matrix on each supported OS. |
| 1.2 kernel and execution pipeline | `mare-kernel`, built-in `tools.lua`, and `suite::policy` cover dispatch, reload and guarded execution | Configuration and plugin state are not one atomic transaction; Lua agent/tools replacements can bypass their contracts. |
| 1.3 permissions and sandbox | Built-in `permissions.lua`, `ossandbox.rs`, and permission/policy tests include VM isolation and inheritance cases | Complete Linux and Windows execution tests and review platform-specific limitations in SPEC §3.6. |
| 1.4 TUI | `mare-tui`, `mare-cli/src/app.rs`, and TUI/render/PTY tests exist | Confirm the full visual and terminal compatibility matrix on target terminals and platforms. |
| 1.5 stage-one plugins | Built-in agent, provider, tools, session, context, status and other entries exist under `preset/plugins` | Audit every behavior in SPEC §5.2; presence of a plugin file does not prove its full contract. |
| 1.6 headless | `headless.rs`, protocol definitions and frontend tests cover text/JSON and exit outcomes | Run complete acceptance with a real provider only after the requested stop point. |
| 2.1 stage-two plugins | Compaction and the Anthropic, OpenAI-compatible and Google provider plugins exist; fixture tests exercise their wire protocols | Verify actual providers and all listed plugin requirements; continue assessing the remaining compaction implementation by responsibility. |
| 2.2 selection and dialogs | `ui_components.lua` and TUI tests contain selection and approval components | Complete interactive and terminal-specific acceptance. |
| 2.3 child agent and restricted Lua | `mare-host/src/agent.rs` and `mare-binding/src/sandbox.rs` implement separate agent and restricted VMs | Review the remaining API and lifecycle contract across platforms and third-party integrations. |
| 2.4 packages and trust | `mare-pkg`, `mare-config/src/trust.rs`, package and trust tests exist | Complete the full package lifecycle and project-trust acceptance, including failure and platform cases. |
| 2.5 RPC, ACP and process sandbox | `mare-cli/src/rpc.rs`, `acp.rs`, and the platform sandbox bindings exist; frontend tests exercise local transports | Validate all protocol and platform requirements, including external client interoperability. |

## Local verification recorded in this checkpoint

- On Darwin, a later offline `mare-cli` run passed **522** tests (4 skipped), excluding the live
  model suite; a separate offline `--workspace --exclude mare-cli` run passed **351** tests
  (3 skipped). These are disjoint crate selections, not cross-platform or real-provider acceptance.
- After the session-browser split and redaction fix, a further Darwin `mare-cli` run passed
  **523** tests (4 skipped), and workspace Clippy passed with warnings denied.
- After the persistent-agent acknowledgement fix, another Darwin `mare-cli` run passed **528**
  tests (4 skipped), including the missing-listener, ephemeral and third-party provider scenarios.
- In a network-disconnected ARM64 Linux container (OrbStack kernel 7.2.12), **7** sandbox unit
  tests, **36** permissions tests, and **24** process tests passed (one 123-second manual test
  ignored). The sandbox integration suite reported **12** passes, including two Seatbelt-only
  tests which return early on Linux. `mare doctor` reported the Landlock backend; bubblewrap could
  not create a namespace in this container. Tests ran with an
  init subreaper because the original container PID 1 left dead orphan processes as zombies;
  test paths outside the sandbox were placed outside the writable `/tmp` root. The container was
  disconnected from the network after fetching locked build dependencies and test packages.
- A separate network-isolated ARM64 Linux container with `SYS_ADMIN` and `NET_ADMIN` enabled
  allowed bubblewrap to create its mount and network namespaces. Doctor reported `bwrap` with
  filesystem-write, network-block and Unix-socket enforcement; its sandbox suite reported **12**
  passes (including two Seatbelt-only early returns) and all **36** permission tests passed. An
  additional loopback test verified that both bubblewrap and Landlock start a sandboxed command
  but prevent it connecting to a local listener that was reachable without the sandbox. These
  results cover this container and kernel, not the full range of Linux hosts or capabilities.
- A subsequent offline run of the complete `mare-cli` integration binary in that bubblewrap
  container passed **524** tests, with **3** ignored (including live-model and long-duration
  acceptance tests). Platform-specific tests that return early count as passed by the harness.
- `cargo check --offline --workspace --all-targets --target x86_64-pc-windows-gnu` passed in
  a Linux cross-compilation container after installing the target and locked dependencies. This
  checks compilation only: it does not verify MSVC linking or execute Windows sandbox, ConPTY,
  ACL, WFP, or other Windows behavior.
- A recent agent/config/policy/plugins/MCP run passed 114 tests on Darwin. It used local faux or
  test fixtures; it did not cover every test or platform.
- A subsequent providers/frontends/compaction/status run passed 94 tests on Darwin. Provider
  endpoints in that suite use local scripted servers. One PTY test took about 33 seconds.
- Other targeted suites have passed during development, but counts from overlapping runs must
  not be added and presented as independent coverage of the full SPEC.
- Compaction pruning and image-offload projection now load as a module on first use; the 25 local
  compaction tests pass, including persistence and failure cases. Three targeted tests also pass
  in an offline release build using embedded bytecode.
- A fake-token regression test reproduced a `/config` preview leak when a URL embedded in text
  used token-only userinfo. The config view and common text redactor now mask that form; four
  targeted redaction tests pass. Arbitrary plugin messages remain best-effort redaction.
- Doctor identifies the selected permissions service's plugin and origin, reports the current
  sandbox separately, and does not claim the replacement provider has been verified. The local
  replacement-provider and no-service diagnostic tests pass.
- A local faux-provider regression reproduced an unlogged file write when the default agent ran
  with the session plugin disabled and no replacement persistence listener. Persistent sessions
  now require an explicit acknowledgement before tools can run; explicitly ephemeral sessions
  retain their documented exception. The agent, session, policy and plugin suites passed 89 tests;
  a third-party acknowledgement probe passed on Darwin and Linux. Isolated release-mode faux
  checks refused the persistent case and allowed the explicitly ephemeral case.
- After the doctor and logo changes, **71** targeted Darwin render, operability, and permissions
  tests passed. The full-logo top margin and unchanged compact form are checked explicitly.
- Shell-mode execution and image rendering now use lazily loaded built-in modules while their
  registrations remain available at startup. Targeted debug tests cover shell interruption,
  image rendering and module reload; the shell interruption and image tests also pass in an
  offline release build using embedded bytecode. This does not establish a startup-budget improvement.
- Session browsing now loads separately on demand while session services and commands remain
  registered at startup. Local session/resume tests passed on Darwin and Linux, and three targeted
  release tests passed with embedded bytecode.
- `suite::live` is explicitly ignored and uses a real model. It has not been run in this
  checkpoint. The user requested a pause and notification before a real external API test.
- Two release benchmark runs on Darwin used ten startup samples each, the faux provider, an
  isolated home, disabled update checks and external model-catalog discovery. Startup medians
  were 27.5 ms and 37.4 ms (budget 30 ms). The old streaming workload produced only five
  frame samples in a retained diagnostic run, so its reported 18–19 ms "p99" is not a reliable
  streaming percentile. The benchmark now streams a longer delayed response, excludes startup
  frames, and requires at least 100 samples and a completed response. Idle RSS was 24.7/24.4 MB
  and 100-turn replay RSS was 35.6/35.8 MB in the first two runs.
  Both old `--check` runs failed; these are measurements of one machine under its then-current load,
  not a cross-platform result. The three proposed startup configurations and long-session
  memory/latency comparisons have not all been benchmarked.
- After correcting the streaming workload, a further Darwin release run collected **338** frames:
  frame p99 was **1.72 ms**, below 16 ms. Startup median was **34.4 ms**, above 30 ms; idle RSS
  was **24.5 MB**, 100-turn replay RSS **35.7 MB**, idle CPU **10 ms/10 s**, and slowest plugin
  load **4.26 ms**. `--check` still failed on startup. In the ten startup traces, median `init.lua`
  evaluation was 4.57 ms and median plugin loading 9.10 ms; these timings identify areas to
  investigate, not a proven cause of the startup miss. Measurements use the intentionally
  offline faux configuration and do not establish the budget under all environments.
- After restricting frame samples to the interval after streaming output becomes visible, a
  second corrected run collected **332** frames: p99 **2.31 ms**, startup median **36.7 ms**,
  idle RSS **24.7 MB**, replay RSS **35.8 MB**, idle CPU **10 ms/10 s**, and slowest plugin
  load **5.31 ms**. `--check` failed on startup and slowest plugin load. Machine load and the
  offline benchmark configuration limit comparisons with the SPEC's default-configuration target.
- After splitting the compact projection module, another isolated faux release run measured startup
  median **41.5 ms**, streaming frame p99 **2.20 ms** across **331** frames, idle RSS **24.7 MB**,
  replay RSS **35.7 MB**, idle CPU **0 ms/10 s**, and slowest plugin load **4.80 ms**. The check
  failed the 30 ms startup budget. Different machine load and the small sample prevent attributing
  the change in startup time to this refactor.
- A later isolated faux release run added timing within configuration loading. Its ten traces had
  median plugin-API discovery **0.075 ms**, plugin-definition evaluation **2.839 ms**, all plugin
  API setup **3.009 ms**, init files **0.751 ms**, overall `init.lua` **5.679 ms**, plugin loading
  **11.938 ms**, session plugin **4.170 ms**, and permissions plugin **2.089 ms**. Startup median
  was **46.8 ms** and slowest plugin load was **6.01 ms**, exceeding their respective 30 ms and
  5 ms budgets; frame p99 was **2.07 ms** across **335** frames. The external startup measurement
  also includes process creation and scheduling, so these stage timings identify investigation
  targets but do not prove a single cause or a regression.

## SPEC §7 daily-use acceptance

| Scenario | Evidence available | Remaining evidence |
|---|---|---|
| Long session and compaction | Local scripted compaction and resume tests | A sustained real usage session with a real model. |
| Interrupt a long command | Local faux and TUI interruption tests | The complete manual scenario with the actual provider and terminal. |
| Kill and resume a side-effecting tool | Local tests kill a real child process at several persistence windows | Manual end-to-end confirmation in the intended deployment environment. |
| Command longer than 120 seconds | A local faux-provider test ran a real shell command for 123 seconds, verified the default 120-second foreground handoff, completion notification and agent wake-up | Manual confirmation with the intended terminal, permissions and real provider remains. |
| Herdr integration | Local status hook and RPC tests | Verify the actual Herdr integration and restart/resume flow. |
| Subscription login and refresh | Local mock login/provider tests | Real subscription authorization and expiry/refresh, after the user's API-test stop point. |

The inventory intentionally does not assign equal weights to these groups or extrapolate a
completion percentage from test counts. A defensible percentage requires item-level evidence,
including actual platform, provider and daily-use acceptance results; performance measurements
provide context but are not a completion gate.
