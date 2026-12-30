#!/usr/bin/env python3
"""Minimal example using the official mare Python SDK (`Session.run`)."""

from __future__ import annotations

import asyncio
import sys
from typing import Any

import mare_sdk


async def main() -> int:
    prompt = " ".join(sys.argv[1:]) or "Summarize this repository."

    def deny_approval(req: Any, _ctx: mare_sdk.CallbackContext) -> dict[str, str]:
        target = req.get("tool") or req.get("kind") or "action"
        print(f"denying approval for {target}", file=sys.stderr)
        return {"decision": "deny", "reason": "example denies tool approvals"}

    async with await mare_sdk.spawn(persist=False, on_approval=deny_approval) as mare:
        session = await mare.start_session()
        result = await session.run(prompt)
        print(result.get("text") or "")
    return 0


if __name__ == "__main__":
    raise SystemExit(asyncio.run(main()))
