# evals — complex real-model tests (Harbor)

`just eval [own|tbench|dev|swebench|featurebench|polyglot|all]` (SPEC §8; default `all`, one try per task). Needs Docker and `uv tool install harbor`; reads the opencode
Go key from gopass (`opencode-go/api_key`) into `OPENCODE_API_KEY`. Not part of CI.

- `agent/mare_agent.py` — the one Harbor adapter (`BaseInstalledAgent`): uploads a static Linux
  mare matching the container (`uname -m`), writes a minimal `init.lua` (plus a task's
  `/etc/mare-eval/extra.lua`), runs `mare -p --json --approve --permission <p> --model <m>` on the
  instruction with `MARE_HOME=/logs/agent/mare`, and reports tokens from the last `usage/changed`
  event. The key reaches only that one `exec` as an environment variable.
- `tasks/` — mare's own Harbor tasks (`instruction.md`, `task.toml`, `environment/`, `tests/`):
  `qin-shi-huang` and `pompeii` (codexradar, byte-for-byte, see `SOURCE.md`) and `tools-1` … `tools-8`
  (SPEC §8 tool-use cases). Verifiers run in the agent's container (shared mode) and read the files
  and mare's session log; they write `/logs/verifier/reward.txt` and `details.json`.
- `lib/mare_log.py` — the verifier helper; `run.py` copies it into every task's `tests/` (edit it
  here).
- `tasks/dev-*` — development tasks (group `dev`, scored by scripts only): `dev-todo-web` (a
  to-do page plus a CRUD API from scratch; the verifier starts `/app/start.sh` and tests the HTTP
  contract and page ids), `dev-add-feature` (coupons in a shipped `shopcart` repo; hidden tests,
  the pristine original suite, and the agent's own tests must pass on the new code and fail on
  the original commit), `dev-multifile-bug` (an overnight-shift bug spanning validation, parsing
  and invoicing in a shipped `timesheet` repo; hidden regression tests), `dev-sandbox-escalation`
  (a write outside the workspace: the model must take the sandbox refusal and retry with a narrow
  `sandbox_permissions` plus justification; its `eval-approver` plugin plays the user). Each has a
  `solution/solve.sh` reference used to validate the verifier.
- `tbench.txt`, `swebench.txt`, `featurebench.txt`, `polyglot.txt` — the fixed registry subsets
  (`terminal-bench@2.0`, `swe-bench/swe-bench-verified@2`, `featurebench/featurebench-lite@1`,
  `aider/aider-polyglot@1`; selection reasons in the comments), run with
  `permission=full-access` and the dangerous-command guard off (the container is the sandbox).
- A task can ship Lua for the run: `/etc/mare-eval/extra.lua` (appended to `init.lua`) and
  `/etc/mare-eval/plugins/<name>/` (user plugins).
- `run.py` — builds `target/eval-bin/mare-linux-{arm64,amd64}` (static musl, in Docker), runs the
  groups with Harbor into `target/eval-jobs/`, prints pass / time / tokens per trial.

The same tasks can be run with Harbor's built-in Claude Code or Codex adapters for comparison
(run `just eval-sync` first so each task's `tests/mare_log.py` is populated, then
`harbor run -p evals/tasks -a claude-code -m …`); not done by default.
