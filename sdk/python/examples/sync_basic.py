#!/usr/bin/env python3
"""Minimal synchronous example using `mare_sdk.sync`."""

from __future__ import annotations

import sys
from typing import Any

from mare_sdk import CallbackContext, sync


def main() -> int:
    prompt = " ".join(sys.argv[1:]) or "Summarize this repository."

    def deny_approval(req: Any, _ctx: CallbackContext) -> dict[str, str]:
        target = req.get("tool") or req.get("kind") or "action"
        print(f"denying approval for {target}", file=sys.stderr)
        return {"decision": "deny", "reason": "example denies tool approvals"}

    with sync.spawn(persist=False, on_approval=deny_approval) as mare:
        session = mare.start_session()
        result = session.run(prompt)
        print(result.get("text") or "")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
