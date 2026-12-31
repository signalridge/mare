# Contributing to mare

## Requirements

- Rust `1.100.0+` (matching `Cargo.toml`)
- `cargo-nextest` (`0.9.138+`), `cargo-deny`, `stylua`, `python3`, and `just`
- `lua-language-server` and `ast-grep` (with Lua support): `just lint` and `just check` run `scripts/check_lua_public_api.py`, which exits without them on every platform (`just accept` skips that check on Windows)
- A Lua 5.4+ interpreter (`lua`): `just docs-check` runs it through `scripts/gen_options.py` and `scripts/gen_docs.py`, and `just accept` requires it on Linux/macOS (on Windows without `lua`, accept marks "generated docs current" n/a)
- Node.js (`>=22.23.4`) and npm (`>=9.6.5`) for `docs-site/` builds, `just sdk`, and `just accept` (required on all three platforms)

CI pins the versions of `stylua`, `lua-language-server`, `ast-grep` and `lua` in `.github/ci-tools.json`. Use the same `stylua` version: a different one can format Lua differently from CI.

## Common Checks

Run the workspace lint, type/schema guards, and test suite before opening a pull request:

```sh
just check       # fmt, clippy -D warnings, stylua, API/schema checks, nextest
just docs-check  # generated options, CLI/RPC/Lua reference docs, SDK types, unit tests
just run         # run the debug binary (reads crates/mare-plugin/preset from disk)
```

For documentation site previews:

```sh
cd docs-site && npm ci && npm run build
```

**Performance.** `just bench` prints reference values for startup, memory, frame time and latency. `just bench-compare [ref]` (Linux) builds `ref` (default: the newest `v*` tag before `HEAD`) and alternates it with this checkout on one machine. A metric is `SLOWER` only when it exceeds both an absolute and a relative margin in 3 of 4 pairs, and again on one retry. Exit status 1 means a possible slowdown (re-run on an idle machine), 2 means a measurement of this checkout is incomplete; an `incomparable` probe failed only on the reference and does not fail the run.

## Guidelines

- Keep process sandboxing, trust checks, session persistence, and credential isolation in Rust; keep high-level agent, tool, provider, and UI behavior in built-in Lua plugins (`crates/mare-plugin/preset/`) using public `mare.*` and service APIs.
- **Plugins first.** Features ship as plugins (built-in Lua plugins or user plugins) that can be disabled or replaced. The core (kernel, host, bindings, TUI, CLI, store, protocol) only gains generic primitives and events, never feature-specific code. A pull request that changes the core says why the change cannot be a plugin.
- **One file, one job.** Put new code in the module it belongs to, or add a focused module. A Rust file over about 1000 lines or a Lua file over about 800 lines needs a stated reason, or a split. A split does not change behavior or tests. `scripts/check_file_size.py` (run by `just lint`, `just accept` and CI) records the files already over the limit in `scripts/file_size_baseline.json` and only lets that list shrink: a listed file may not grow, no other file may cross the limit, and the change that shrinks or splits a listed file runs `python3 scripts/check_file_size.py --update` to lower or remove its entry. The baseline is compared with the one at the merge-base with `origin/main`, so a branch cannot raise or add entries, including by renaming a listed file.
- **Lua uses only the public API, including in tests.** Plugins and the fixture plugins written inside tests use only the public `mare.*` and service APIs: no `require("mare_kernel.*")`, no private fields, and no new public API added only so a test can reach a value. `scripts/check_lua_public_api.py` (run by `just check` and CI) checks the built-in plugins and `crates/mare-plugin/preset/tests/` specs; reviewers check fixtures embedded in Rust tests.
- **Test scope.** Tests cover behavior contracts, safety and permission guarantees, persistence and crash correctness, wire and protocol shapes, and regressions of real bugs. Do not add a test per config value or option; an option is covered once through the generic mechanism it goes through. A new test fails without the change it covers.
- Regenerate schemas/docs (`python3 scripts/gen_options.py`, `python3 scripts/gen_docs.py`) whenever options, CLI flags, RPC methods, or public Lua APIs change.
- Run `just sdk-gen` when RPC methods, callbacks, notifications, events or error codes change: it writes the SDK wire types (`sdk/typescript/src/protocol.gen.ts` and `sdk/python/src/mare_sdk/_protocol_gen.py`) from `mare rpc schema`. `just docs-check` fails when they are stale.
- Interface text that goes through `mare.i18n` (Lua `T"..."`, Rust `tx.tr("...")`) has a zh-CN and a ja entry in `crates/mare-plugin/preset/plugins/lua/locale-default/`, in the same pull request. A translation keeps `{placeholders}`, `/commands` and key hints as they are. `scripts/check_i18n.py` (run by `just lint`, `just accept` and CI) checks this; do not add tests that assert a translation. Text that the model reads is never translated.
- Hand-written pages under `docs/en`, `docs/zh` and `docs/ja` change in all three languages in the same pull request. Generated pages are exempt: `scripts/gen_options.py` and `scripts/gen_docs.py` produce them.
- Run `cargo fmt` and `stylua crates/mare-plugin/preset` before committing.

## Commits and pull requests

Use Conventional Commits for commits and release-input pull request titles. CI reports title drift; temporary WIP titles can be replaced before merge when the title should feed Release Please:

- `feat`
- `fix`
- `perf`
- `refactor`
- `deps`
- `security`
- `revert`
- `docs`
- `style`
- `chore`
- `test`
- `ci`
- `build`

Accepted forms are `<type>: <description>` and `<type>(<scope>): <description>`, for example `feat: add session export` or `fix(rpc): reject missing session_id`. Mark a breaking change with `!` (such as `feat!: unify service contracts`) and explain it with a `BREAKING CHANGE:` footer when the pull request body needs more detail.

Keep pull requests focused and squash-merge through `main` with a Conventional Commit title. A title is release input, not only style: Release Please classifies it into the changelog and version proposal.

A fix for a user-reported bug includes a daily scenario in `crates/mare-cli/tests/suite/daily_scenarios/post_release_bugs.rs` that replays the steps from the issue and fails without the fix. Say so in the pull request when a bug fix is not user-reported or a daily scenario does not apply.

## Bug reports

Bug reports use the issue form (`.github/ISSUE_TEMPLATE/bug-report.yml`); when an issue lacks its diagnostics, ask the reporter for a `/report` file (or version, platform, model and `mare doctor --json` if mare does not start).

## Release automation

Release Please owns `CHANGELOG.md`, `.release-please-manifest.json`, workspace versions in `Cargo.toml` / `Cargo.lock`, the release pull request, and `v*` tags. Do not hand-edit release versions or create release tags as part of an ordinary contribution.

After changes reach `main`, Release Please opens or updates one release pull request (`chore: release <version>`). Before merging, ensure `crates/mare-plugin/preset/NEWS.md` has a matching `## <version>` section (checked by CI on the release PR), run `just presets-drift` locally (a networked developer check intentionally excluded from CI) to verify built-in provider seed models and `models_dev` IDs have not drifted from upstream catalogs, and review `CHANGELOG.md` and the version bump together.

A daily platform sweep (`.github/workflows/sweep.yml`, `Platform sweep`) runs the full workspace suite on macOS and Windows (four shards each, with doctests and the Windows sandbox checks on shard 1) at `18:37 UTC`, skipping when `main` has not moved since the last successful scheduled run. It is not a merge gate and is not checked by `check_release_gate.py`. GitHub notifies the cron's last editor on failure (and disables scheduled workflows after 60 days without repository activity). Triage a red sweep by bisecting between the last green sweep and the failing commit before the next release candidate, and file issues for real failures rather than ignoring tests.

Three-platform release acceptance runs manually on the frozen release candidate via `.github/workflows/release-candidate.yml` (`Release Candidate`, `workflow_dispatch` only):

1. Trigger `release-candidate.yml` with the release PR number (`pr`) and its expected full 40-character commit SHA (`sha`) (or, for a release without a release PR, an explicitly chosen frozen `main` SHA).
2. Record the `Release Candidate` run link on the release PR.
3. Re-run rules: a failed platform job may be re-run in place for the same candidate SHA (concurrency group `rc-<sha>`, no cancellation); any new commit or changed tree requires a fresh three-platform run.
4. Before merging the release PR, briefly freeze `main` and confirm all three platforms passed (`PASS`), the PR head SHA still equals the RC SHA, and `git merge-base --is-ancestor <frozen-main-tip> <rc-sha>` succeeds (the RC head already contains the frozen `main` tip, so the resulting merge tree matches the RC-validated tree), then merge so Release Please creates the `v*` tag (`force-tag-creation: true`) and draft GitHub Release using `GH_PAT`. If either check fails, update the release PR (rebase or let Release Please rebuild it) and re-run the three-platform RC against the new head before merging. If `main` cannot be frozen, stop and do not merge: merging immediately tags and triggers `release.yaml`, so running RC on an unfrozen PR head cannot guarantee the merged tree matches. (Decoupling tag creation from the release PR merge so RC can run directly on the merged `main` commit before tagging requires a separate Release Please config/workflow change.)
5. For local reproduction on one platform, run `just accept --release` (which records clean checkout status, full commit/tree SHA, platform, and tool versions); a local-only pass never stands in for the other two platforms. On Linux and macOS, release acceptance also runs `plugins suite` (`scripts/plugins-suite.sh`) against the newest semver tag of `mare-plugins` (`n/a` on Windows). On Linux only, release acceptance also runs `bench compare` (`scripts/bench.py --compare`) against the newest `v*` tag before `HEAD^`, building the faux candidate binary into a temporary target directory so the verified non-faux release binary is left untouched; `pass` means exit `0` (no slowdown; a probe that fails only on the reference prints `incomparable` and exits `0`), `FAIL` means exit `1` (possible slowdown — re-run on an idle machine), and `FAIL (cannot compare)` means exit `2` (incomplete candidate measurement or missing/unbuildable reference, neither a pass nor a regression).
6. Run the manual pre-release exploratory check against the frozen candidate (`python3 scripts/prerelease_explore.py`, following `docs/prerelease-exploratory-checklist.md`) and record its findings. This is a manual release-candidate step, not a CI gate.

For a deliberate public Lua API break, the plugin manager still installs the newest semver tag regardless of `requires`: the `mare-plugins` tag that unblocks the new core must also keep working on the previous core by feature-detecting the new public API (`if mare.x.new_fn then ... else ... end`) and must not raise `requires` above the previous core. `mare-plugins` CI checks that tag against `.mare-version` (previous core) while release acceptance checks it against the new core; raise `requires` only in a later `mare-plugins` release once the new core has shipped.

The tag-triggered `release.yaml` workflow does not re-run acceptance: it validates the version, blocks on the same-commit `ci.yml` gate (`event=push`, `branch=main`) with all required jobs, then builds, signs, uploads assets, and publishes the release. A missing tag or GitHub Release for the manifest version is an operational metadata mismatch to reconcile.
