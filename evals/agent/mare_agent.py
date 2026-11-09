"""Harbor installed-agent adapter for mare (SPEC §8, "复杂测试统一用 Harbor").

Installs a static Linux mare into the task container and runs the task instruction headless:

    mare -p --json --approve --permission <preset> --model <model> "<instruction>"

* Binaries come from the host directory in ``MARE_EVAL_BIN_DIR`` (``mare-linux-arm64`` /
  ``mare-linux-amd64``, static musl builds made by ``just eval``); the one matching the
  container's ``uname -m`` is uploaded to ``/installed-agent/mare``.
* The model is Harbor's ``-m`` value (default ``opencode-go/glm-5.3-flash``).
* The key is read from the host process environment (``OPENCODE_API_KEY``) and passed to the
  single ``exec`` that runs mare — never baked into an image, written to a file or put on a
  command line (Harbor redacts ``*KEY*`` names in its exec logs).
* ``MARE_HOME=/logs/agent/mare``: the session log lands under ``/logs/agent`` so the task's
  verifier can read it in the container, and Harbor syncs it to the host afterwards.
* Outputs: ``/logs/agent/mare.jsonl`` (headless event stream), ``mare.stderr``, ``exit_code``.
* A task can add Lua to the run's ``init.lua`` by shipping ``/etc/mare-eval/extra.lua`` in its
  image (e.g. ``mare.plugin("tools", { stall_ms = 3000 })``), and user plugins by shipping
  ``/etc/mare-eval/plugins/<name>/init.lua`` (copied to ``$MARE_HOME/config/plugins``).

Agent kwargs (``--ak``): ``permission`` (``auto`` default; Terminal-Bench uses ``full-access``
because the container itself is the sandbox), ``dangerous_guard`` (``on`` default; ``off``
disables mare's dangerous-command reminder in throwaway containers), ``mare_timeout`` (mare ``--timeout``, default ``20m``).
"""

from __future__ import annotations

import json
import os
import shlex
import tempfile
from pathlib import Path

from harbor.agents.installed.base import BaseInstalledAgent, with_prompt_template
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext

DEFAULT_MODEL = "opencode-go/glm-5.3-flash"
KEY_ENV = "OPENCODE_API_KEY"
REMOTE_BIN = "/installed-agent/mare"
LOGS = "/logs/agent"


class MareAgent(BaseInstalledAgent):
    def __init__(self, *args, permission: str = "auto", mare_timeout: str = "20m", dangerous_guard: str = "on", **kwargs):
        super().__init__(*args, **kwargs)
        self._permission = permission
        self._timeout = mare_timeout
        self._dangerous_guard = dangerous_guard != "off"

    @staticmethod
    def name() -> str:
        return "mare"

    def version(self) -> str | None:
        return os.environ.get("MARE_EVAL_VERSION") or None

    async def install(self, environment: BaseEnvironment) -> None:
        bin_dir = Path(os.environ.get("MARE_EVAL_BIN_DIR", ""))
        arch = (await environment.exec(command="uname -m")).stdout.strip()
        name = {
            "x86_64": "mare-linux-amd64",
            "amd64": "mare-linux-amd64",
            "aarch64": "mare-linux-arm64",
            "arm64": "mare-linux-arm64",
        }.get(arch)
        if name is None:
            raise RuntimeError(f"mare: unsupported container architecture {arch!r}")
        local = bin_dir / name
        if not local.is_file():
            raise RuntimeError(
                f"mare: {local} not found (MARE_EVAL_BIN_DIR; build with `just eval`)"
            )
        await self.exec_as_root(environment, command="mkdir -p /installed-agent")
        await environment.upload_file(local, REMOTE_BIN)
        await self.exec_as_root(
            environment, command=f"chmod 755 {REMOTE_BIN} && {REMOTE_BIN} --version"
        )

    def populate_context_post_run(self, context: AgentContext) -> None:
        """Token totals from the last `usage/changed` event (falling back to `settled.usage`)."""
        usage = None
        path = self.logs_dir / "mare.jsonl"
        if path.is_file():
            for line in path.read_text(errors="replace").splitlines():
                try:
                    ev = json.loads(line)
                except ValueError:
                    continue
                if ev.get("type") == "usage/changed" and isinstance(
                    ev.get("data"), dict
                ):
                    usage = ev["data"]
                elif ev.get("type") == "settled" and usage is None:
                    usage = (ev.get("data") or {}).get("usage")
        if isinstance(usage, dict):
            context.n_input_tokens = int(usage.get("input") or 0) + int(
                usage.get("cache_read") or 0
            )
            context.n_cache_tokens = int(usage.get("cache_read") or 0)
            context.n_output_tokens = int(usage.get("output") or 0)
            context.cost_usd = float(usage.get("cost") or 0.0)

    @with_prompt_template
    async def run(
        self, instruction: str, environment: BaseEnvironment, context: AgentContext
    ) -> None:
        key = os.environ.get(KEY_ENV, "")
        if not key:
            raise RuntimeError(
                f"mare: {KEY_ENV} is not set in the Harbor process environment"
            )
        model = self.model_name or os.environ.get("MARE_LIVE_MODEL") or DEFAULT_MODEL
        # the instruction travels as a file: no length limits, no quoting surprises
        with tempfile.TemporaryDirectory(prefix="mare-eval-") as tmp:
            p = Path(tmp) / "instruction.md"
            p.write_text(instruction)
            await environment.upload_file(p, f"{LOGS}/instruction.md")
        init = f"mare.setup {{ model = {json.dumps(model)} }}\n"
        if not self._dangerous_guard:
            # throwaway task container: the dangerous-command reminder (headless: refuse) only
            # measures the guard, not the agent; Harbor's own agents run fully permissive here
            init += 'mare.plugin("permissions", { dangerous = { enabled = false } })\n'
        script = (
            f"mkdir -p {LOGS}/mare/config && "
            f"printf '%s' {shlex.quote(init)} > {LOGS}/mare/config/init.lua && "
            f"{{ cat /etc/mare-eval/extra.lua >> {LOGS}/mare/config/init.lua 2>/dev/null || true; }}; "
            f"{{ cp -r /etc/mare-eval/plugins {LOGS}/mare/config/ 2>/dev/null || true; }}; "
            f"MARE_HOME={LOGS}/mare {REMOTE_BIN} -p --json --approve "
            f"--permission {shlex.quote(self._permission)} --timeout {shlex.quote(self._timeout)} "
            f'--model {shlex.quote(model)} "$(cat {LOGS}/instruction.md)" '
            f"> {LOGS}/mare.jsonl 2> {LOGS}/mare.stderr; "
            f"echo $? > {LOGS}/exit_code; exit 0"
        )
        await self.exec_as_agent(environment, command=script, env={KEY_ENV: key})
