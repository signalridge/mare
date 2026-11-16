#!/usr/bin/env python3
"""Real JSON service registration, ownership, callbacks and cancellation; no network backend."""
import json
import os
from pathlib import Path
import socket
import sys
import tempfile
import time

from rpc_client import Client

SILENT = object()


class ServicesClient(Client):
    def __init__(self, *args):
        super().__init__(*args)
        self.callbacks = []
        self.handler = lambda message: message["params"]["registration_id"] + ":" + message["params"]["arguments"]["text"]

    def dispatch(self, message):
        if message.get("method") == "service.call":
            self.callbacks.append(message)
            result = self.handler(message)
            if result is not SILENT:
                self.send({"id": message["id"], "result": result})
            return None
        return super().dispatch(message)


def refused(function, text=None):
    try:
        function()
    except RuntimeError as error:
        if text is not None:
            assert text in str(error), error
    else:
        raise AssertionError("invalid service operation succeeded")


def schema(properties, required=()):
    return {"type": "object", "properties": properties, "required": list(required), "additionalProperties": False}


with tempfile.TemporaryDirectory(prefix="ms-", dir=Path.home() / ".cache") as directory:
    root = Path(directory)
    home = root / "home"
    (home / "config/plugins").mkdir(parents=True)
    (home / "config/init.lua").write_text('mare.setup { peer = { allow = {"services.*","rpc-demo.echo","rpc-wide.*","service-register:peer-demo"} } }\n')
    # oneOf with two object branches told apart by a const field: the value picks its branch
    (home / "config/plugins/variant-probe.lua").write_text(r'''
local variant={oneOf={
  {type="object",properties={kind={const="a"},x={type="array"}},required={"kind","x"},additionalProperties=false},
  {type="object",properties={kind={const="b"},x={type="object"}},required={"kind","x"},additionalProperties=false}}}
return {name="variant-probe",provide={"variant-probe"},contracts={["variant-probe"]={methods={get={doc="variant",expose="both",
    params={type="object",properties={kind={type="string"}},required={"kind"},additionalProperties=false},
    order={"kind"},result=variant},
    take={doc="shapes",expose="both",params={type="object",properties={x={type="object"},ys={type="array"}},required={"x","ys"},additionalProperties=false},
      order={"x","ys"},result={type="string"}},
    forward={doc="call a remote provider",expose="both",result={type="object"}}}}},apply=function(ctx)
    ctx:provide("variant-probe",{get=function(_,_,kind) return {kind=kind,x={}} end,
      take=function(_,_,x,ys) return "taken" end,
      -- a Lua caller passing a plain {} for a remote provider's array parameter
      forward=function() return ctx:inject("rpc-array"):take({}) end})
end}
''')
    (home / "config/plugins/service-probe.lua").write_text(r'''
return {name="service-probe",provide={"lua-probe"},contracts={["lua-probe"]={methods={run={doc="probe",expose="both",
    params={type="object",properties={text={type="string"},confined={type="boolean"}},required={"text"},additionalProperties=false},
    order={"..."},result={type="string"}}}}},apply=function(ctx)
    local service={run=function(_,_,arguments)
        local function invoke()return ctx:inject("rpc-demo"):echo(arguments.text)end
        if arguments.confined then
            return mare.exec.run({tool="service-probe",call_id="confined",sandbox={level="read-only",network=false}},invoke)
        end
        return invoke()
    end}
    ctx:provide("lua-probe",service)
end}
''')
    faux = root / "faux.json"
    faux.write_text("[]")
    env = dict(os.environ, MARE_HOME=str(home), MARE_FAUX_SCRIPT=str(faux))
    client = ServicesClient([sys.argv[1], "--rpc", "--peer", "--yolo", "--model", "faux/echo", "--no-session"], env, root)
    owner_only = {"parameters": schema({"text": {"type": "string"}}, ["text"]), "result": {"type": "string"}, "param_order": ["text"]}
    # a new remote service uses the contract model's defaults: access primary unless it says peer
    echo = dict(owner_only, access="peer")
    roundtrip = {"parameters": schema({"value": {}}, ["value"]), "result": {}, "param_order": ["value"]}
    definition = {"name": "rpc-demo", "methods": {"echo": echo, "roundtrip": roundtrip}}
    def invoke(method, arguments):
        return client.call("services.call", {"service": "rpc-demo", "method": method, "arguments": arguments})
    try:
        initialized = client.call("initialize", {"capabilities": {"services": True}, "callbackTimeoutMs": 1500})
        for method in ["services.list", "services.call", "services.register", "services.unregister"]:
            assert method in initialized["capabilities"]["methods"], initialized
        for kind, x in [("a", []), ("b", {})]:
            got = client.call("services.call", {"service": "variant-probe", "method": "get", "arguments": {"kind": kind}})
            assert got == {"kind": kind, "x": x}, got
        # JSON from outside the process is checked as sent: {} is not an array, [] not an object
        def take(arguments):
            return client.call("services.call", {"service": "variant-probe", "method": "take", "arguments": arguments})
        assert take({"x": {}, "ys": []}) == "taken"
        refused(lambda: take({"x": [], "ys": []}), "invalid_arguments")
        refused(lambda: take({"x": {}, "ys": {}}), "invalid_arguments")
        # a Lua caller's {} for a remote provider's array parameter is sent as []
        items = {"parameters": schema({"items": {"type": "array"}}, ["items"]), "result": {"type": "object"},
                 "param_order": ["items"]}
        array_service = client.call("services.register", {"name": "rpc-array", "methods": {"take": items}})
        default_handler = client.handler
        client.handler = lambda message: message["params"]["arguments"]
        assert client.call("services.call", {"service": "variant-probe", "method": "forward", "arguments": {}}) == {"items": []}
        client.handler = default_handler
        assert client.call("services.unregister", {"id": array_service["id"]})["removed"] is True
        # JSON through the remote wrapper keeps its shape both ways: {} accepted by a schema that
        # also admits arrays is forwarded and returned as {}
        either = {"oneOf": [{"oneOf": [{}]}, {"type": "array", "const": [1]}]}
        echo_v = {"parameters": schema({"v": either}, ["v"]), "result": either, "param_order": ["v"]}
        either_service = client.call("services.register", {"name": "rpc-either", "methods": {"echo": echo_v}})
        client.handler = lambda message: message["params"]["arguments"]["v"]
        forwarded = client.call("services.call", {"service": "rpc-either", "method": "echo", "arguments": {"v": {}}})
        assert client.callbacks[-1]["params"]["arguments"] == {"v": {}}, client.callbacks[-1]
        assert forwarded == {}, forwarded
        client.handler = default_handler
        assert client.call("services.unregister", {"id": either_service["id"]})["removed"] is True
        # the same contract model as Lua: unknown access, scope and expose values are refused
        # (after Codex app-server tests/suite/v2/dynamic_tools.rs:220-340, invalid dynamic tool
        # registrations rejected one by one)
        for field, value in [("access", "owner"), ("scope", "global"), ("expose", "sideways")]:
            refused(lambda: client.call("services.register", {"name": "rpc-bad", "methods": {"m": dict(echo, **{field: value})}}))
        assert not any(row["name"] == "rpc-bad" for row in client.call("services.list"))
        # a broad peer grant (rpc-wide.*) reaches only the method declared access = peer
        client.call("services.register", {"name": "rpc-wide", "methods": {"open": echo, "owner": owner_only}})
        first = client.call("services.register", definition)
        assert invoke("echo", {"text": "hello"}) == first["id"] + ":hello"
        rpc_caller = client.callbacks[-1]["params"]["caller_id"]
        assert client.call("services.call", {"service": "lua-probe", "method": "run", "arguments": {"text": "Lua"}}) == first["id"] + ":Lua"
        assert client.callbacks[-1]["params"]["caller_id"] != rpc_caller, "native Lua caller identity was replaced by the RPC caller"
        count = len(client.callbacks)
        # refused inside the sandbox; the coded refusal crosses mare.exec.run as it is
        refused(lambda: client.call("services.call", {"service":"lua-probe","method":"run","arguments":{"text":"must stay confined","confined":True}}), "unconfined")
        assert len(client.callbacks) == count, "a local wrapper bypassed remote-backend confinement"
        assert next(row for row in client.call("services.list") if row["name"]=="rpc-demo")["methods"]["echo"]["unconfined"] is True
        refused(lambda: invoke("echo", {"text": 12}))
        refused(lambda: invoke("echo", {"text": "hello", "unknown": True}))
        refused(lambda: invoke("_private", {}))
        refused(lambda: client.call("services.register", definition), "replacement must be explicit")
        replacement = client.call("services.register", dict(definition, replace=True))
        assert invoke("echo", {"text": "new"}) == replacement["id"] + ":new"
        assert client.call("services.unregister", {"id": replacement["id"]})["removed"] is True
        assert invoke("echo", {"text": "fallback"}) == first["id"] + ":fallback"
        assert client.call("services.unregister", {"id": replacement["id"]})["removed"] is False
        # a remote backend implements an existing contract (here the built-in, session-scoped
        # usage service): it omits the schemas and inherits scope, access and every method
        usage_methods = ["get", "totals", "context_tokens", "set_context", "cost_text", "rate_limits", "quota_lines"]
        refused(lambda: client.call("services.register", {"name": "usage", "replace": True, "methods": {"get": {}}}))
        refused(lambda: client.call("services.register", {"name": "usage", "replace": True,
            "methods": {m: ({"result": {"type": "string"}} if m == "get" else {}) for m in usage_methods}}), "differs")
        remote_usage = client.call("services.register", {"name": "usage", "replace": True, "methods": {m: {} for m in usage_methods}})
        listed = next(row for row in client.call("services.list") if row["name"] == "usage")["methods"]["get"]
        assert listed["scope"] == "session" and listed["unconfined"] is True, listed
        session = initialized["session_id"]
        client.handler = lambda message: {"totals": {k: 0 for k in ["input", "output", "cache_read", "cache_write", "cost", "requests", "subscription_requests", "side_requests", "last_context", "last_cache_read"]}, "context_tokens": 7, "rate_limits": {}}
        assert client.call("usage.get", {"session_id": session})["context_tokens"] == 7
        client.handler = lambda message: message["params"]["registration_id"] + ":" + message["params"]["arguments"]["text"]
        # the call is bound to its session and holds it: a switch attempted while the backend
        # answers is refused (retry), and the call reports the session it was bound to
        totals = {k: 0 for k in ["input", "output", "cache_read", "cache_write", "cost", "requests", "subscription_requests", "side_requests", "last_context", "last_cache_read"]}
        others = {"totals": totals, "context_tokens": 0, "set_context": {}, "cost_text": "$0", "rate_limits": {}}
        switch_replies = []
        def switch_then_answer(message):
            if message["params"]["method"] != "get":
                return others[message["params"]["method"]]  # other plugins' calls
            assert message["params"].get("session_id") == session, "the callback names the bound session"
            switched = client.request("session.new", {})
            while True:
                reply = client.read()
                if reply.get("id") == switched:
                    switch_replies.append(reply)
                    break
                client.dispatch(reply)
            return {"totals": totals, "context_tokens": 7, "rate_limits": {}}
        client.handler = switch_then_answer
        assert client.call("usage.get", {"session_id": session})["context_tokens"] == 7
        assert "error" in switch_replies[0] and "retry" in switch_replies[0]["error"]["message"], switch_replies
        switched_to = client.call("session.new", {})
        assert switched_to, "the switch succeeds once the bound call is done"
        # a new remote service may declare session methods: callers name the session, and the
        # callback is bound to it (the same addressing as declared contracts)
        session = switched_to["id"]
        client.handler = lambda message: message["params"]["arguments"]["text"]
        client.call("services.register", {"name": "rpc-session", "methods": {"where": dict(echo, scope="session")}})
        refused(lambda: client.call("services.call", {"service": "rpc-session", "method": "where", "arguments": {"text": "x"}}), "session_id")
        client.call("services.call", {"service": "rpc-session", "method": "where", "arguments": {"text": "x", "session_id": session}})
        assert client.callbacks[-1]["params"]["session_id"] == session, client.callbacks[-1]
        client.handler = lambda message: message["params"]["registration_id"] + ":" + message["params"]["arguments"]["text"]
        assert client.call("services.unregister", {"id": remote_usage["id"]})["removed"] is True
        # only contracts that can cross the wire whole are remotely replaceable (API2)
        refused(lambda: client.call("services.register", {"name": "theme", "replace": True, "methods": {"get": {}}}), "registration")
        refused(lambda: client.call("services.register", {"name": "llm", "replace": True, "methods": {"get_model": {}}}), "spi")
        for bad in [
            {"name": "_private", "methods": {"echo": echo}},
            {"name": "allowed.private", "methods": {"echo": echo}},
            {"name": "bad-schema", "methods": {"echo": dict(echo, parameters={"type": "object", "bogus": True})}},
            {"name": "bad-order", "methods": {"echo": dict(echo, param_order=["missing"])}}]:
            refused(lambda bad=bad: client.call("services.register", bad))
        before = len(client.callbacks)
        client.handler = lambda message: message["params"]["arguments"]["value"]
        for value in [None, [], {}, {"a": [], "b": None}, "日本語"]:
            assert invoke("roundtrip", {"value": value}) == value
        assert len(client.callbacks) == before + 5
        client.handler = lambda message: 12
        refused(lambda: invoke("echo", {"text": "wrong result"}), "invalid service result")
        def malformed(message):
            client.send({"id": message["id"]})
            return SILENT
        client.handler = malformed
        # a reply that is neither a result nor a coded error: the remote failed in an unknown
        # way, so callers get `internal` (the detail is logged)
        refused(lambda: invoke("echo", {"text": "missing reply value"}), "'internal'")
        client.handler = lambda message: SILENT
        refused(lambda: invoke("echo", {"text": "timeout"}), "timed out")
        request = client.request("services.call", {"service": "rpc-demo", "method": "echo", "arguments": {"text": "cancel"}})
        while True:
            callback = client.read()
            if callback.get("method") == "service.call":
                break
            client.dispatch(callback)
        client.send({"method": "$/cancelRequest", "params": {"id": request}})
        cancelled = False
        while True:
            reply = client.read()
            if reply.get("method") == "$/cancelRequest" and reply["params"]["id"] == callback["id"]:
                cancelled = True
            if reply.get("id") == request:
                assert reply["error"]["code"] == -32800, reply
                break
            client.dispatch(reply)
        assert cancelled, "request cancellation did not cancel its reverse callback"
        client.send({"id": callback["id"], "result": "late"})
        client.handler = lambda message: message["params"]["registration_id"] + ":" + message["params"]["arguments"]["text"]
        assert invoke("echo", {"text": "after cancel"}) == first["id"] + ":after cancel"
        peer = socket.socket(socket.AF_UNIX)
        peer.settimeout(5)
        peer.connect(str(home / "state/peers" / (str(client.p.pid) + ".sock")))
        stream = peer.makefile("rw")
        def peer_call(method, params):
            stream.write(json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}) + "\n")
            stream.flush()
            while True:
                reply = json.loads(stream.readline())
                if reply.get("id") == 1:
                    return reply
        peer_call("initialize", {"protocolVersion": initialized["protocolVersion"], "capabilities": {"services": True}})
        listed = peer_call("services.list", {})["result"]
        assert [(row["name"], sorted(row["methods"])) for row in listed] == [("rpc-demo", ["echo"]), ("rpc-wide", ["open"])], listed
        owner_call = peer_call("services.call", {"service": "rpc-wide", "method": "owner", "arguments": {"text": "x"}})
        assert owner_call["error"]["data"]["code"] in ("denied", "method_not_found"), owner_call
        # the peer method passes authorization and reaches the callback (which times out: the
        # primary client is not reading while this peer call waits)
        opened = peer_call("services.call", {"service": "rpc-wide", "method": "open", "arguments": {"text": "x"}})
        assert opened["error"]["data"]["code"] == "timed_out", opened
        denied = peer_call("services.call", {"service": "rpc-demo", "method": "roundtrip", "arguments": {"value": "secret"}})
        assert "error" in denied
        assert "error" in peer_call("rpc-demo.roundtrip", {"value": "secret"}), "the direct route applies the same grant"
        assert peer_call("services.unregister", {"id": first["id"]})["result"]["removed"] is False
        peer_call("services.register", {"name": "peer-demo", "methods": {"echo": echo}})
        assert any(row["name"] == "peer-demo" for row in client.call("services.list"))
        stream.close(); peer.close()
        deadline = time.monotonic() + 5
        while any(row["name"] == "peer-demo" for row in client.call("services.list")):
            assert time.monotonic() < deadline, "disconnected provider survived"
            time.sleep(.01)
        client.handler = lambda message: SILENT
        inflight = client.request("services.call", {"service":"rpc-demo","method":"echo","arguments":{"text":"withdraw capability"}})
        while True:
            callback = client.read()
            if callback.get("method") == "service.call":
                break
            client.dispatch(callback)
        withdrawn = client.request("initialize", {"capabilities": {"services": False}})
        pending = {inflight, withdrawn}
        while pending:
            reply = client.read()
            if reply.get("id") in pending:
                if reply["id"] == inflight:
                    assert "error" in reply, reply
                else:
                    assert reply["result"]["capabilities"]["callbacks"]["services"] is False
                pending.remove(reply["id"])
            else:
                client.dispatch(reply)
        client.send({"id":callback["id"],"result":"late after withdrawal"})
        assert all(row["name"] != "rpc-demo" for row in client.call("services.list"))
        refused(lambda: client.call("services.register", definition), "capability")
        client.call("initialize", {"capabilities": {"services": True}})
        client.call("services.register", definition)
        assert client.call("services.unregister", {"id": first["id"]})["removed"] is False
        client.call("shutdown")
        assert client.p.wait(timeout=20) == 0
    finally:
        if client.p.poll() is None:
            client.p.kill(); client.p.wait()
print("generic service RPC schemas, callbacks, caller identity, ownership and cancellation passed")
