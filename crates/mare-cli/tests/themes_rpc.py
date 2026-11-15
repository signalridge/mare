#!/usr/bin/env python3
"""Real RPC theme lifecycle and faux prompt continuity; isolated home, no network."""
import json
import os
import selectors
import sys
import tempfile
import socket
from pathlib import Path
from rpc_client import Client


def wait_theme_changed(client):
    sel = selectors.DefaultSelector()
    sel.register(client.p.stdout, selectors.EVENT_READ)
    try:
        while not any(e.get("type") == "theme/changed" for e in client.events):
            assert sel.select(timeout=5), "timed out waiting for theme/changed"
            client.dispatch(client.read())
    finally:
        sel.close()


with tempfile.TemporaryDirectory(prefix="mt-", dir=Path.home() / ".cache") as directory:
    root = Path(directory)
    config = root / "home/config"
    config.mkdir(parents=True)
    (config / "init.lua").write_text("mare.setup { peer = { allow = {\"services.list\",\"theme.*\",\"registrations.release\",\"llm.*\"} } }\n")
    script = root / "faux.json"
    script.write_text(json.dumps([{"text": "before theme"}, {"text": "after theme"}]))
    env = dict(os.environ, MARE_HOME=str(root / "home"), MARE_FAUX_SCRIPT=str(script))
    client = Client([sys.argv[1], "--rpc", "--peer", "--yolo", "--model", "faux/echo", "--no-session"], env, root)
    try:
        initialized = client.call("initialize", {"client": {"name": "themes-rpc"}})
        client.call("events.subscribe", {"include": ["theme/changed"]})
        assert "theme.select" in initialized["capabilities"]["methods"], "contract methods are advertised"
        listed = [item for item in client.call("services.list") if item["name"] == "theme"]
        assert listed and "select" in listed[0]["methods"] and "inspect" not in listed[0]["methods"], "lua-only methods stay local"
        # the generic route reaches the same contract method
        assert client.call("services.call", {"service": "theme", "method": "get"})["revision"] >= 0
        assert isinstance(client.call("theme.list")["data"], list)
        before = client.call("theme.get")
        assert "<plist" in before["syntax"], "frontends receive effective syntax document"
        # A second real connection owns its registrations and temporary preview.
        peer = socket.socket(socket.AF_UNIX)
        peer.settimeout(5)
        peer.connect(str(root / "home/state/peers" / (str(client.p.pid) + ".sock")))
        stream = peer.makefile("rw")
        def peer_call(method, params):
            stream.write(json.dumps({"jsonrpc":"2.0", "id": 1, "method":method, "params":params}) + "\n")
            stream.flush()
            while True:
                value = json.loads(stream.readline())
                if value.get("id") == 1:
                    assert "error" not in value, value
                    return value["result"]
        peer_call("initialize", {"protocolVersion":initialized["protocolVersion"]})
        # access = primary is never granted to a peer, not even by a matching pattern
        stream.write(json.dumps({"jsonrpc":"2.0", "id": 9, "method":"llm.logout", "params":{"provider":"x"}}) + "\n")
        stream.flush()
        while True:
            value = json.loads(stream.readline())
            if value.get("id") == 9:
                assert "error" in value and "not allowed" in value["error"]["message"], value
                break
        assert peer_call("llm.list_models", {})["data"] is not None, "access = peer is grantable"
        peer_call("theme.register", {"definition":{"name":"connection-owned", "palette":{}}})
        peer_call("theme.preview", {"name":"connection-owned"})
        assert client.call("theme.get")["active"] == "connection-owned"
        client.events.clear()
        stream.close()
        peer.close()
        wait_theme_changed(client)
        assert client.call("theme.get")["active"] != "connection-owned"
        assert all(d["name"] != "connection-owned" for d in client.call("theme.list")["data"])

        peer2 = socket.socket(socket.AF_UNIX)
        peer2.settimeout(5)
        peer2.connect(str(root / "home/state/peers" / (str(client.p.pid) + ".sock")))
        stream2 = peer2.makefile("rw")
        def peer2_call(method, params):
            stream2.write(json.dumps({"jsonrpc":"2.0", "id": 2, "method":method, "params":params}) + "\n")
            stream2.flush()
            while True:
                value = json.loads(stream2.readline())
                if value.get("id") == 2:
                    assert "error" not in value, value
                    return value["result"]
        peer2_call("initialize", {"protocolVersion":initialized["protocolVersion"]})
        peer2_call("theme.register", {"definition": {"name": "peer-owned", "palette": {}}})
        peer2_call("theme.preview", {"name": "peer-owned"})
        client.call("theme.preview", {"name": "dark"})
        client.events.clear()
        stream2.close()
        peer2.close()
        wait_theme_changed(client)
        assert all(d["name"] != "peer-owned" for d in client.call("theme.list")["data"]), "peer2 disconnect did not unregister peer-owned"
        assert client.call("theme.get")["preview"] == "dark", "disposing old owner must not clear newer preview owner"
        client.call("theme.cancel_preview")
        client.call("prompt", {"text": "before", "wait": True})
        registered = client.call("theme.register", {"definition": {"name": "rpc-custom", "base": "dark", "styles": {"RpcOnly": {"fg": "#123456"}}, "icons": {"file": "F"}}})
        assert set(registered) == {"registration_id"}, registered
        preview = client.call("theme.preview", {"name": "rpc-custom"})
        assert preview["active"] == "rpc-custom" and preview["preference"] == before["preference"]
        assert preview["icons"]["file"] == "F"
        restored = client.call("theme.cancel_preview")
        assert restored["active"] == before["active"] and "RpcOnly" not in restored["styles"]
        selected = client.call("theme.select", {"name": "rpc-custom", "save": False})
        assert selected["active"] == "rpc-custom"
        layer = client.call("theme.override", {"id": "layer", "styles": {"RpcOverrideOnly": {"fg": "#abcdef"}}})
        assert "RpcOverrideOnly" in client.call("theme.get")["styles"]
        assert client.call("registrations.release", {"registration_id": layer["registration_id"]}) == {}
        assert "RpcOverrideOnly" not in client.call("theme.get")["styles"]
        assert client.call("registrations.release", {"registration_id": layer["registration_id"]}) == {}, "release is idempotent"
        for method, params in [("theme.select", {}), ("theme.select", {"name": 12}), ("theme.select", {"name": "dark", "save": "yes"}), ("theme.register", {"definition": {"name": "bad", "palette": {"red": "nonsense"}}}), ("theme.register", {"definition": {"name": "badxml", "syntax": "bad xml", "palette": {}}})]:
            try:
                client.call(method, params)
            except RuntimeError:
                pass
            else:
                raise AssertionError((method, params))
        assert client.call("theme.get")["active"] == "rpc-custom"
        client.call("prompt", {"text": "after", "wait": True})
        client.call("registrations.release", {"registration_id": registered["registration_id"]})
        assert client.call("theme.get")["preference"] == "auto"
        client.call("shutdown")
        assert client.p.wait(timeout=20) == 0
    finally:
        if client.p.poll() is None:
            client.p.kill()
            client.p.wait()
print("theme RPC lifecycle and faux continuity passed")
