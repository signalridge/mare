# mare-sdk (Python)

Official Python client SDK for [mare RPC 3.3](../../docs/en/integrate/rpc.md), with wire types generated from `mare rpc schema` (`scripts/gen_sdk.py`). Zero runtime dependencies for the asyncio core and synchronous facade (`mare_sdk.sync`); requires Python >= 3.11. WebSocket support is an optional extra: `pip install "mare-sdk[ws]"` (`websockets>=15,<18`).

This package is currently in the repository and not yet published to PyPI. Packaging and publishing are planned follow-up steps.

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

See [`examples/basic.py`](examples/basic.py), [`examples/stream_steer.py`](examples/stream_steer.py), [`examples/tools_and_hooks.py`](examples/tools_and_hooks.py), [`examples/websocket_connect.py`](examples/websocket_connect.py), and [`examples/sync_basic.py`](examples/sync_basic.py) for runnable examples.

To run the Python SDK tests in parallel with the pinned WebSocket extra:

```sh
python3 -m pip install --require-hashes -r sdk/python/requirements-ws.txt
MARE_REQUIRE_WS_TESTS=1 python3 sdk/python/tests/run_suite.py --dev
```

Live WebSocket tests skip with install instructions when `websockets` is missing; CI installs the pinned, hashed `sdk/python/requirements-ws.txt` and sets `MARE_REQUIRE_WS_TESTS=1` so tests never skip.

## Documentation

- [English](../../docs/en/integrate/sdk.md)
- [简体中文](../../docs/zh/integrate/sdk.md)
- [日本語](../../docs/ja/integrate/sdk.md)
