# evals — complex real-model tests (Harbor)

`just eval [own|tbench|all]` (SPEC §8). Needs Docker and `uv tool install harbor`; reads the opencode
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
- `tbench.txt` — the fixed Terminal-Bench 2.0 subset (`terminal-bench@2.0`), run with
  `permission=full-access`.
- `run.py` — builds `target/eval-bin/mare-linux-{arm64,amd64}` (static musl, in Docker), runs the
  groups with Harbor into `target/eval-jobs/`, prints pass / time / tokens per trial.

The same tasks can be run with Harbor's built-in Claude Code or Codex adapters for comparison
(`harbor run -p evals/tasks -a claude-code -m …`); not done by default.
