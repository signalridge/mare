#!/usr/bin/env python3
"""Real RPC binary output: bytes, bounded pages, owner/fork/reopen, release and invalid wire."""

import base64
import json
import os
import sys
import tempfile
from pathlib import Path

from rpc_client import Client


def rejected(client, method, params):
    try:
        client.call(method, params)
    except RuntimeError:
        return
    raise AssertionError(f"accepted invalid {method}: {params}")


def main():
    mare = os.path.abspath(sys.argv[1])
    with tempfile.TemporaryDirectory() as tmp:
        work = os.path.join(tmp, "work")
        os.makedirs(work)
        script = os.path.join(tmp, "faux.json")
        with open(script, "w", encoding="utf-8") as stream:
            json.dump([{"text": "durable owner"}], stream)
        env = dict(
            os.environ, MARE_HOME=os.path.join(tmp, "home"), MARE_FAUX_SCRIPT=script
        )
        config = Path(env["MARE_HOME"]) / "config"
        config.mkdir(parents=True)
        output_root = Path(tmp) / "configured-output"
        (config / "init.lua").write_text(
            'mare.plugin("output", {root=' + json.dumps(str(output_root)) + ',cleanup_period_days=0})\n'
        )
        client = Client([mare, "--rpc", "--yolo", "--model", "faux/echo"], env, work)
        try:
            client.call("initialize", {"protocolVersion": "2.0"})
            client.call("prompt", {"text": "create persistent session", "wait": True})
            assert client.call("output.backends") == [{"name": "local", "selected": True}]
            rejected(client, "output.spill", {"content": "x", "backend": "missing"})
            original = client.call("session.fork")
            assert original.get("id") and original.get("path"), original
            data = bytes(range(256)) * 511 + b"\x00\xff\x89PNG\r\n\x1a\n"
            saved = client.call(
                "output.spillBytes", {"data": base64.b64encode(data).decode("ascii"), "backend": "local"}
            )
            assert saved["size"] == len(data) and "path" not in saved, saved
            assert any(path.read_bytes() == data for path in output_root.rglob("*.txt"))
            types = list(Path(env["MARE_HOME"]).rglob("types/mare/services/output.lua"))
            assert types and "mare.OutputService" in types[0].read_text()
            recovered, cursor = bytearray(), 0
            while True:
                page = client.call(
                    "output.readBytes",
                    {"handle": saved["handle"], "cursor": cursor, "limit": 999},
                )
                recovered.extend(base64.b64decode(page["data"], validate=True))
                assert page["size"] == len(data) and page["nextByte"] > cursor
                cursor = page["nextByte"]
                if not page["more"]:
                    break
            assert bytes(recovered) == data
            for encoded in ["!", "AA", "AA==\n", "AB=="]:
                rejected(client, "output.spillBytes", {"data": encoded})
            rejected(
                client, "output.readBytes", {"handle": saved["handle"], "limit": 0}
            )
            rejected(
                client,
                "output.readBytes",
                {"handle": saved["handle"], "cursor": len(data) + 1},
            )
            rejected(
                client,
                "output.readBytes",
                {"handle": saved["handle"], "path": "/secret"},
            )
            fork = client.call("session.fork")
            assert fork["id"] != original["id"]
            rejected(client, "output.readBytes", {"handle": saved["handle"]})
            client.call("session.resume", {"session": original["path"]})
            page = client.call("output.readBytes", {"handle": saved["handle"]})
            assert base64.b64decode(page["data"], validate=True) == data
            client.call("output.release", {"handle": saved["handle"]})
            rejected(client, "output.readBytes", {"handle": saved["handle"]})
            assert client.call("shutdown")["ok"]
            client.p.stdin.close()
            assert client.p.wait(timeout=20) == 0
        finally:
            if client.p.poll() is None:
                client.p.kill()
                client.p.wait(timeout=10)
    print("output_bytes_client: ok")


if __name__ == "__main__":
    main()
