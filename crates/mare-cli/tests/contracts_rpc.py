#!/usr/bin/env python3
"""Contract methods over real RPC: session addressing and peer authorization, including the
indirect entry points (options.set, command.run) that perform a contract operation."""

import json
import os
import selectors
import socket
import sys
import tempfile
from pathlib import Path

from rpc_client import Client


class ContractsClient(Client):
    def __init__(self, *args):
        super().__init__(*args)
        self.notices = []

    def dispatch(self, message):
        if message.get("method") == "ui.notify":
            self.notices.append(message["params"])
            return None
        return super().dispatch(message)


def error_of(function):
    try:
        function()
    except RuntimeError as error:
        return str(error)
    raise AssertionError("call succeeded")


with tempfile.TemporaryDirectory(prefix="mc-", dir=Path.home() / ".cache") as directory:
    root = Path(directory)
    home = root / "home"
    (home / "config").mkdir(parents=True)
    # the peer may read models, set options and use the relay service, but was not granted
    # llm.set_model; llm.logout and command.run are granted by name yet primary only
    allow = ["llm.list_models", "usage.get", "options.set", "command.run", "llm.logout", "llm.set_effort", "relay.*"]
    (home / "config/init.lua").write_text(
        "mare.setup { peer = { allow = %s } }\n"
        % json.dumps(allow).replace("[", "{").replace("]", "}")
    )
    # a plugin service a peer may call whose implementation reaches a primary-only operation
    (home / "config/plugins").mkdir(parents=True)
    (home / "config/plugins/relay.lua").write_text(r'''
return {name = "relay", inject = {"llm"}, provide = {"relay"}, contracts = {relay = {methods = {
    logout = {doc = "log out on behalf of the caller", expose = "both", access = "peer",
        params = {type = "object", properties = {provider = {type = "string"}}, required = {"provider"},
            additionalProperties = false}, order = {"provider"}, result = {type = "object"}},
    logout_later = {doc = "log out from a task branch", expose = "both", access = "peer",
        params = {type = "object", properties = {provider = {type = "string"}}, required = {"provider"},
            additionalProperties = false}, order = {"provider"}, result = {type = "object"}},
}}}, apply = function(ctx)
    ctx:provide("relay", {
        logout = function(_, _, provider) return ctx.llm:logout(provider) end,
        -- the same call from a task branch the service starts
        logout_later = function(_, _, provider)
            local _, ok, err = mare.task.select(function() return pcall(ctx.llm.logout, ctx.llm, provider) end)
            if not ok then error(err, 0) end
            return err
        end,
    })
end}
''')
    script = root / "faux.json"
    script.write_text("[]")
    env = dict(os.environ, MARE_HOME=str(home), MARE_FAUX_SCRIPT=str(script))
    client = ContractsClient(
        [sys.argv[1], "--rpc", "--peer", "--yolo", "--model", "faux/echo"], env, root
    )
    try:
        initialized = client.call("initialize", {"capabilities": {"ui": True}})
        session = initialized.get("session_id")
        assert isinstance(session, str) and session, initialized

        # a session method names its session; there is no implicit current one on the wire
        usage = client.call("usage.get", {"session_id": session})
        assert set(usage) == {"totals", "context_tokens", "rate_limits"}, usage
        assert "session_id" in error_of(lambda: client.call("usage.get", {}))
        assert "not open" in error_of(
            lambda: client.call("usage.get", {"session_id": "no-such-session"})
        )
        assert (
            client.call("llm.get_model", {"session_id": session})["ref"] == "faux/echo"
        )

        # store a credential the peer will try to remove
        assert (
            client.call(
                "llm.login",
                {"provider": "openai", "method": "api_key", "key": "sk-contract-test"},
            )
            == {}
        )

        def openai():
            return next(
                p
                for p in client.call("llm.list_providers")["data"]
                if p["provider"] == "openai"
            )

        assert openai()["logged_in"] is True

        peer = socket.socket(socket.AF_UNIX)
        peer.settimeout(10)
        peer.connect(str(home / "state/peers" / (str(client.p.pid) + ".sock")))
        stream = peer.makefile("rw")
        next_id = [100]

        def peer_call(method, params):
            next_id[0] += 1
            stream.write(
                json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "id": next_id[0],
                        "method": method,
                        "params": params,
                    }
                )
                + "\n"
            )
            stream.flush()
            while True:
                reply = json.loads(stream.readline())
                if reply.get("id") == next_id[0]:
                    return reply

        peer_call("initialize", {"protocolVersion": initialized["protocolVersion"]})
        assert "result" in peer_call("llm.list_models", {})

        denied = peer_call("llm.logout", {"provider": "openai"})
        assert denied["error"]["data"]["code"] == "denied", denied
        # options.set model is llm.set_model: the same authorization, not options.set's
        model = peer_call("options.set", {"values": {"model": "faux/echo"}})
        assert "error" in model and "llm.set_model" in model["error"]["message"], model

        # command.run is never a peer's (a command can do anything the user can)
        ran = peer_call("command.run", {"text": "/logout openai"})
        assert "error" in ran and "not allowed" in ran["error"]["message"], ran
        # a granted service reaching a primary-only operation acts for the peer and is refused
        relayed = peer_call("relay.logout", {"provider": "openai"})
        assert "error" in relayed and "denied" in json.dumps(relayed["error"]), relayed
        # a granted operation works end to end for a peer, listeners included (default deny
        # refuses only what the peer was not granted)
        effort = peer_call("llm.set_effort", {"effort": "high", "persistence": "session", "session_id": session})
        assert effort.get("result") == {}, effort
        relayed = peer_call("relay.logout_later", {"provider": "openai"})
        assert "error" in relayed and "denied" in json.dumps(relayed["error"]), relayed
        assert openai()["logged_in"] is True, "a peer removed a credential through a service"

        # the primary may run the same command
        client.notices.clear()
        client.call("command.run", {"text": "/logout openai"})
        sel = selectors.DefaultSelector()
        sel.register(client.p.stdout, selectors.EVENT_READ)
        while not any("Logged out" in str(n) for n in client.notices):
            assert sel.select(timeout=20), "primary logout did not finish"
            client.dispatch(client.read())
        sel.close()
        assert openai()["logged_in"] is False

        stream.close()
        peer.close()
        client.call("shutdown")
        assert client.p.wait(timeout=20) == 0
    finally:
        if client.p.poll() is None:
            client.p.kill()
            client.p.wait()
print("contract session addressing and indirect peer authorization passed")
