#!/usr/bin/env python3
"""WebSocket client example connecting to a running `mare --web` server (`mare-sdk[ws]`)."""

from __future__ import annotations

import asyncio
import os
import sys
from typing import Any

import mare_sdk


async def main() -> int:
    url = os.environ.get("MARE_WS_URL")
    token_file = os.environ.get("MARE_TOKEN_FILE")
    prompt = " ".join(sys.argv[1:]) or "Summarize this repository."

    if not url or not token_file:
        print(
            "Set MARE_WS_URL (e.g. ws://127.0.0.1:7432/rpc) and MARE_TOKEN_FILE.",
            file=sys.stderr,
        )
        return 1

    def deny_approval(req: Any, _ctx: mare_sdk.CallbackContext) -> dict[str, str]:
        print(f"denying approval for {req.get('tool') or req.get('kind')}", file=sys.stderr)
        return {"decision": "deny", "reason": "example denies tool approvals"}

    async with await mare_sdk.connect(
        url=url,
        token_file=token_file,
        on_approval=deny_approval,
    ) as mare:
        session = await mare.start_session()
        result = await session.run(prompt)
        print(result.get("text") or "")
    return 0


if __name__ == "__main__":
    raise SystemExit(asyncio.run(main()))
