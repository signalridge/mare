#!/usr/bin/env python3
"""Streaming and steering example using the official mare Python SDK."""

from __future__ import annotations

import asyncio
import sys
from typing import Any

import mare_sdk


def format_event(ev: dict[str, Any]) -> str | None:
    if mare_sdk.is_event(ev, "item/delta"):
        delta = (ev.get("data") or {}).get("delta")
        return delta if isinstance(delta, str) else None
    if mare_sdk.is_lagged_event(ev):
        return f"\n[lagged seq {ev['from_seq']}..{ev['to_seq']}]\n"
    if mare_sdk.is_event(ev, "turn/completed"):
        status = (ev.get("data") or {}).get("status")
        return f"\n[turn {status}]\n"
    return None


async def main() -> int:
    prompt = sys.argv[1] if len(sys.argv) > 1 else "Write a short summary."
    steer_text = sys.argv[2] if len(sys.argv) > 2 else None

    def deny_approval(req: Any, _ctx: mare_sdk.CallbackContext) -> dict[str, str]:
        print(f"denying approval for {req.get('tool') or req.get('kind')}", file=sys.stderr)
        return {"decision": "deny", "reason": "example denies tool approvals"}

    async with await mare_sdk.spawn(persist=False, on_approval=deny_approval) as mare:
        session = await mare.start_session()
        turn = await session.stream(prompt)

        steered = False
        async for ev in turn:
            chunk = format_event(ev)
            if chunk:
                sys.stdout.write(chunk)
                sys.stdout.flush()
            if not steered and steer_text and mare_sdk.is_event(ev, "turn/started"):
                steered = True
                await turn.steer(steer_text)

        result = await turn.wait()
        if result.get("status") != "completed":
            print(f"turn ended with status={result.get('status')}", file=sys.stderr)
            return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(asyncio.run(main()))
