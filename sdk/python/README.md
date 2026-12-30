# mare-sdk (Python)

Official Python asyncio client SDK for [mare RPC 3.3](../../docs/en/integrate/rpc.md), with wire types generated from `mare rpc schema` (`scripts/gen_sdk.py`). Zero runtime dependencies; requires Python >= 3.11.

This package is currently in the repository and not yet published to PyPI. Host tools, hooks, WebSocket transport, the synchronous facade, and packaging are planned follow-up steps.

## Quickstart

From the repository root, `just sdk` runs the generator check, generator tests, TypeScript build and tests, and the Python SDK `unittest` suite against the debug binary (`target/debug/mare` or `$MARE_BIN`).

To run only the Python SDK tests:

```sh
PYTHONPATH=sdk/python/src python3 -X dev -W error -m unittest discover -s sdk/python/tests
```

```python
import asyncio
import mare_sdk


async def main() -> None:
    async with await mare_sdk.spawn(
        persist=False,
        on_approval=lambda _req, _ctx: {"decision": "deny"},
    ) as mare:
        session = await mare.start_session()
        result = await session.run("Summarize this repository.")
        print(result.get("text") or "")


asyncio.run(main())
```

See [`examples/basic.py`](examples/basic.py) and [`examples/stream_steer.py`](examples/stream_steer.py) for runnable examples.

## Documentation

- [English](../../docs/en/integrate/sdk.md)
- [简体中文](../../docs/zh/integrate/sdk.md)
- [日本語](../../docs/ja/integrate/sdk.md)
