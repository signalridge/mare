"""Verifier helpers shared by every mare eval task (copied into each task's tests/ by
`evals/run.py`; edit this file, not the copies). Standard library only.

The mare adapter (evals/agent/mare_agent.py) writes, inside the task container:
  /logs/agent/mare.jsonl        headless event stream (first line `session`, last `settled`)
  /logs/agent/exit_code         mare's exit code
  /logs/agent/mare/state/sessions/**.jsonl   the session log (tool calls and results)
"""

import glob
import json
import os

LOGS = "/logs/agent"


def events():
    out = []
    try:
        with open(f"{LOGS}/mare.jsonl", errors="replace") as f:
            for line in f:
                try:
                    out.append(json.loads(line))
                except ValueError:
                    pass
    except FileNotFoundError:
        pass
    return out


def settled():
    s = [e for e in events() if e.get("type") == "settled"]
    return (s[-1].get("data") or {}) if s else {}


def final_text():
    return settled().get("text") or ""


def exit_code():
    try:
        return int(open(f"{LOGS}/exit_code").read().strip())
    except (OSError, ValueError):
        return -1


def session_file():
    files = sorted(
        glob.glob(f"{LOGS}/mare/state/sessions/**/*.jsonl", recursive=True),
        key=os.path.getmtime,
    )
    files = [f for f in files if not os.path.basename(f).startswith(".")]
    return files[-1] if files else None


class Log:
    """Tool calls (with the index of the assistant message that issued them) and results."""

    def __init__(self):
        self.calls, self.results = [], {}
        path = session_file()
        if not path:
            return
        n = 0
        for line in open(path, errors="replace"):
            try:
                e = json.loads(line)
            except ValueError:
                continue
            m = e.get("message") or {}
            role = m.get("role")
            if role == "assistant":
                n += 1
                for b in m.get("content") or []:
                    if isinstance(b, dict) and b.get("type") in (
                        "toolCall",
                        "tool_call",
                    ):
                        self.calls.append(
                            {
                                "msg": n,
                                "id": b.get("id"),
                                "name": b.get("name"),
                                "raw": json.dumps(b),
                            }
                        )
            elif role in ("tool_result", "toolResult"):
                cid = m.get("tool_call_id") or m.get("toolCallId")
                text = "\n".join(
                    b.get("text", "")
                    for b in (m.get("content") or [])
                    if isinstance(b, dict)
                )
                self.results[cid] = {
                    "text": text,
                    "is_error": bool(m.get("is_error") or m.get("isError")),
                }

    def named(self, name):
        return [c for c in self.calls if c["name"] == name]

    def result(self, call):
        return self.results.get(call["id"])

    def unpaired(self):
        return [c["id"] for c in self.calls if c["id"] not in self.results]

    def max_batch(self, name):
        per = {}
        for c in self.named(name):
            per[c["msg"]] = per.get(c["msg"], 0) + 1
        return max(per.values(), default=0)


def says_number(text, n):
    import re

    return n in re.split(r"[^0-9]+", text)


def finish(ok, details, checks):
    """Write the reward (1 when every check passed) and a details file; print a summary."""
    os.makedirs("/logs/verifier", exist_ok=True)
    details = dict(details)
    details["checks"] = checks
    with open("/logs/verifier/reward.txt", "w") as f:
        f.write("1" if ok else "0")
    with open("/logs/verifier/details.json", "w") as f:
        json.dump(details, f, indent=2, ensure_ascii=False)
    for k, v in checks.items():
        print(f"{'PASS' if v else 'FAIL'}  {k}")
    for k, v in details.items():
        if k != "checks":
            print(f"      {k}: {v}")
    print("REWARD", 1 if ok else 0)


def common_checks(log):
    """What every task checks: mare exited 0, a session log exists, every tool call has a result."""
    return {
        "exit code 0": exit_code() == 0,
        "session log exists": session_file() is not None,
        "every tool call has a result": not log.unpaired(),
    }
