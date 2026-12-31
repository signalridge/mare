#!/usr/bin/env python3
"""Host tool and runtime-mode hook example using the official mare Python SDK."""

from __future__ import annotations

import asyncio
import sys
from typing import Any

import mare_sdk


async def main() -> int:
    prompt = " ".join(sys.argv[1:]) or "Call the echo_note tool with hello."

    def allow_echo_note(req: Any, _ctx: mare_sdk.CallbackContext) -> dict[str, str]:
        if req.get("tool") == "echo_note":
            return {"decision": "allow"}
        return {"decision": "deny", "reason": "example allows only echo_note"}

    async with await mare_sdk.spawn(persist=False, on_approval=allow_echo_note) as mare:
        # Host tools run in this Python process, outside mare's sandbox.
        async def echo_note(
            args: dict[str, Any], ctx: mare_sdk.ToolExecutionContext
        ) -> str:
            ctx.progress({"output": "formatting note"})
            return f"host:{args.get('note', '')}"

        tool_reg = await mare.tool(
            name="echo_note",
            description="Return the supplied note prefixed with host:.",
            side_effect="read",
            parameters={
                "type": "object",
                "properties": {"note": {"type": "string"}},
                "required": ["note"],
                "additionalProperties": False,
            },
            execute=echo_note,
        )

        def before_tool(args: list[Any], _ctx: mare_sdk.HookContext) -> dict[str, str] | None:
            call = args[0] if args and isinstance(args[0], dict) else None
            if call and call.get("name") == "echo_note":
                return {"decision": "allow"}
            return None

        hook_reg = await mare.hook("tool/before", before_tool)
        try:
            session = await mare.start_session()
            result = await session.run(prompt)
            print(result.get("text") or "")
        finally:
            await hook_reg.release()
            await tool_reg.release()
    return 0


if __name__ == "__main__":
    raise SystemExit(asyncio.run(main()))
