#!/usr/bin/env python3
"""One error value for Lua and RPC callers (SPEC 5.8.1 "错误"): a declared service error keeps its
code and data on both sides and through every Lua entry point; undeclared codes, data off the
declared schema, unencodable and plain errors become `internal` -- callers outside the process
get a fixed message (the original goes to the log), in-process Lua callers a bounded original;
an inner service's internal error stays hidden when an outer service passes it on; a remote
implementation's error without a code is internal; expected llm refusals are declared errors,
unexpected exceptions in the same places are internal. JSON-RPC numbers are the standard five,
-32000 and -32800.

Scenarios after Codex: a structured error with a code and additional fields reaches the client
(codex-rs/app-server/tests/suite/v2/turn_start.rs:2051-2059, input_too_large with max_chars and
actual_chars); an error names its kind in data (model_list_requirements_tests.rs:510-523,
modelProviderNotConfigured). Assertions are mare's: data.code and data.data, no raw values.
"""

import json
import os
import sys
import tempfile
from pathlib import Path

from rpc_client import Client

PROBE = r"""
local LONG = string.rep("x", 5000)
local KIND = {type="object",properties={kind={type="string"}},required={"kind"},additionalProperties=false}
return {name="err-probe",provide={"err-probe"},contracts={["err-probe"]={
  errors={
    too_large={doc="the input is over the limit",data={type="object",properties={max_chars={type="integer"},
      actual_chars={type="integer"}},required={"max_chars","actual_chars"},additionalProperties=false}},
    backend_down={doc="the backend does not answer"}},
  methods={
    raise={doc="raise one kind of error",expose="both",errors={"too_large","backend_down"},params=KIND,
      order={"kind"},result={type="string"}},
    quiet={doc="declares no errors of its own",expose="both",errors={},params=KIND,order={"kind"},
      result={type="string"}}}}},
  apply=function(ctx)
    local function raise(_,_,kind)
      if kind=="declared" then error({code="err-probe.too_large",message="input is too large",data={max_chars=4,actual_chars=9}})
      elseif kind=="returned" then return nil,{code="err-probe.too_large",message="returned, not raised",data={max_chars=1,actual_chars=2}}
      elseif kind=="core" then error({code="unavailable",message="backend is down"})
      elseif kind=="down" then error({code="err-probe.backend_down",message="no answer"})
      elseif kind=="undeclared" then error({code="err-probe.secret_kind",message="never declared s3cret",data={token="s3cret"}})
      elseif kind=="foreign" then error({code="other.too_large",message="another service's code s3cret"})
      elseif kind=="unencodable" then error({code="err-probe.too_large",message="bad data s3cret",data={f=function() end}})
      elseif kind=="baddata" then error({code="err-probe.too_large",message="data off its schema s3cret",data={max_chars="four",actual_chars=9}})
      elseif kind=="downdata" then error({code="err-probe.backend_down",message="data it does not declare s3cret",data={host="s3cret"}})
      elseif kind=="multiline" then error({code="err-probe.too_large",message="line one\nline two",data={max_chars=1,actual_chars=2}})
      elseif kind=="nocode" then error({kind="rate_limit",message="a table without a code s3cret"})
      elseif kind=="plain" then error("plain failure s3cret\nwith a second line")
      elseif kind=="long" then error(LONG.."s3cret")
      end
      return "ok"
    end
    ctx:provide("err-probe",{raise=raise,quiet=raise})
  end}
"""

# What a Lua caller of err-probe catches through each entry point (the proxy, ctx:call_service, a
# proxy call inside mare.exec.run), reported as JSON; and err-outer, a service that calls
# err-probe and lets its error propagate.
CALLER = r"""
local KIND = {type="object",properties={kind={type="string"},method={type="string"},how={type="string"}},required={"kind","method","how"},additionalProperties=false}
return {name="err-caller",provide={"err-caller","err-outer"},contracts={
  ["err-caller"]={methods={catch={doc="call err-probe and report the error",expose="both",params=KIND,
    order={"kind","method","how"},result={type="object"}}}},
  ["err-outer"]={methods={wrap={doc="call err-probe.raise and let its error propagate",expose="both",
    params={type="object",properties={kind={type="string"}},required={"kind"},additionalProperties=false},
    order={"kind"},result={type="string"}}}}},
  apply=function(ctx)
    local function attempt(kind,method,how)
      if how=="call_service" then return pcall(ctx.call_service,ctx,"err-probe",method,{kind=kind}) end
      local p=ctx:inject("err-probe")
      if how=="exec_run" then
        return pcall(mare.exec.run,{tool="err-caller",call_id="c1",sandbox="danger-full-access"},function() return p[method](p,kind) end)
      end
      return pcall(function() return p[method](p,kind) end)
    end
    ctx:provide("err-caller",{catch=function(_,_,kind,method,how)
      local ok,e=attempt(kind,method,how)
      assert(not ok,"err-probe did not fail")
      assert(type(e)=="table","a Lua caller catches a table through "..how..", got "..type(e))
      return {code=e.code,message=e.message,data=e.data,text=tostring(e)}
    end})
    ctx:provide("err-outer",{wrap=function(_,_,kind) return ctx:inject("err-probe"):raise(kind) end})
  end}
"""

# llm paths: a model-changing listener that refuses (expected) or crashes (unexpected), and a
# provider whose login declines (expected) or crashes (unexpected); MODE picks which.
LLM = r"""
local MODE = "off"
return {name="err-llm",provide={"err-llm"},contracts={["err-llm"]={methods={mode={doc="set the mode",expose="both",
    params={type="object",properties={mode={type="string"}},required={"mode"},additionalProperties=false},
    order={"mode"},result={type="string"}}}}},
  apply=function(ctx)
    local lib=require("mare_lib")
    ctx:on_local("llm/model-changing",function(ev)
      if ev.model.ref~="faux/echo2" then return end
      if MODE=="refuse" then ev.refuse("echo2 is not admitted here") end
      if MODE=="crash" then error("listener crashed s3cret") end
    end)
    ctx.llm:register_provider({name="errp",default_model="m",models={{id="m",name="M"}},
      is_configured=function() return true end,
      stream=function() error("no stream") end,
      login=function()
        if MODE=="decline" then lib.fail("llm.login_failed","the user declined") end
        error("login crashed s3cret")
      end})
    ctx:provide("err-llm",{mode=function(_,_,mode) MODE=mode return mode end})
  end}
"""

# Every way to fail that must reach callers as `internal`, never with its original text.
INTERNAL = [
    "undeclared",
    "foreign",
    "unencodable",
    "baddata",
    "downdata",
    "nocode",
    "plain",
    "long",
]


class ErrorsClient(Client):
    """Answers service.call callbacks of the remote `err-remote` service with an error."""

    def dispatch(self, message):
        if message.get("method") == "service.call":
            kind = message["params"]["arguments"]["kind"]
            error = {"code": -32000, "message": "remote failure s3cret"}
            if kind == "coded":
                error = {
                    "code": -32000,
                    "message": "backend is down",
                    "data": {"code": "unavailable"},
                }
            self.send({"id": message["id"], "error": error})
            return None
        return super().dispatch(message)


with tempfile.TemporaryDirectory(prefix="me-", dir=Path.home() / ".cache") as directory:
    root = Path(directory)
    home = root / "home"
    (home / "config/plugins").mkdir(parents=True)
    (home / "config/init.lua").write_text("")
    (home / "config/plugins/err-probe.lua").write_text(PROBE)
    (home / "config/plugins/err-caller.lua").write_text(CALLER)
    (home / "config/plugins/err-llm.lua").write_text(LLM)
    faux = root / "faux.json"
    faux.write_text("[]")
    env = dict(os.environ, MARE_HOME=str(home), MARE_FAUX_SCRIPT=str(faux))
    client = ErrorsClient(
        [sys.argv[1], "--rpc", "--yolo", "--model", "faux/echo"], env, root
    )

    def call_error(service, method, arguments):
        return client.call_error(
            "services.call",
            {"service": service, "method": method, "arguments": arguments},
        )

    def rpc(kind, method="raise"):
        return call_error("err-probe", method, {"kind": kind})

    def lua(kind, method="raise", how="proxy"):
        arguments = {"kind": kind, "method": method, "how": how}
        return client.call(
            "services.call",
            {"service": "err-caller", "method": "catch", "arguments": arguments},
        )

    def mode(value):
        client.call(
            "services.call",
            {"service": "err-llm", "method": "mode", "arguments": {"mode": value}},
        )

    def hidden(error, label):
        """An internal error as an outside caller sees it: fixed message, nothing of the original."""
        assert error["code"] == -32603 and error["data"] == {"code": "internal"}, (
            label,
            error,
        )
        assert error["message"] == f"{label} failed (details are in the log)", (
            label,
            error,
        )
        assert "s3cret" not in json.dumps(error), (label, error)

    try:
        initialized = client.call("initialize", {"capabilities": {"services": True}})
        session = initialized["session_id"]
        listed = next(
            row for row in client.call("services.list") if row["name"] == "err-probe"
        )
        assert (
            listed["errors"]["err-probe.too_large"]["doc"]
            == "the input is over the limit"
        ), listed
        assert listed["errors"]["err-probe.too_large"]["data"]["required"] == [
            "max_chars",
            "actual_chars",
        ], listed
        assert listed["errors"]["err-probe.backend_down"] == {
            "doc": "the backend does not answer"
        }, listed
        assert listed["methods"]["raise"]["errors"] == [
            "err-probe.backend_down",
            "err-probe.too_large",
        ], listed

        # a declared code keeps its message and data, over RPC and for a Lua caller
        error = rpc("declared")
        assert error["code"] == -32000, error
        assert error["message"] == "input is too large", error
        assert error["data"] == {
            "code": "err-probe.too_large",
            "data": {"max_chars": 4, "actual_chars": 9},
        }, error
        # ...the same through every Lua entry point
        for how in ["proxy", "call_service", "exec_run"]:
            caught = lua("declared", how=how)
            assert caught["code"] == "err-probe.too_large", (how, caught)
            assert caught["data"] == {"max_chars": 4, "actual_chars": 9}, (how, caught)
            assert caught["text"] == "err-probe.too_large: input is too large", (
                how,
                caught,
            )
        # a multi-line message and data keep their structure through every entry point too
        for how in ["proxy", "call_service", "exec_run"]:
            caught = lua("multiline", how=how)
            assert caught["code"] == "err-probe.too_large", (how, caught)
            assert caught["message"] == "line one\nline two", (how, caught)
            assert caught["data"] == {"max_chars": 1, "actual_chars": 2}, (how, caught)
        # `nil, err` is the same as raising err
        assert rpc("returned")["data"] == {
            "code": "err-probe.too_large",
            "data": {"max_chars": 1, "actual_chars": 2},
        }
        assert lua("returned")["data"] == {"max_chars": 1, "actual_chars": 2}
        # a declared code without data, and a core code, pass through
        assert rpc("down")["data"] == {"code": "err-probe.backend_down"}
        error = rpc("core")
        assert (error["code"], error["data"]) == (-32000, {"code": "unavailable"}), (
            error
        )
        assert lua("core")["code"] == "unavailable"
        # a method that lists no errors cannot raise the service's codes
        assert rpc("declared", "quiet")["data"] == {"code": "internal"}
        assert lua("declared", "quiet")["code"] == "internal"

        # undeclared codes, another service's code, data off the schema or not JSON, data a code
        # does not declare, a table without a code, plain and huge errors: `internal`. Outside
        # callers get nothing of the original; in-process Lua callers are trusted (SPEC 5.13.1)
        # and see it bounded, but never the undeclared data
        for kind in INTERNAL:
            hidden(rpc(kind), "err-probe.raise")
            for how in ["proxy", "call_service", "exec_run"]:
                caught = lua(kind, how=how)
                assert caught["code"] == "internal" and caught.get("data") is None, (
                    kind,
                    how,
                    caught,
                )
                assert (
                    len(caught["message"].encode()) <= 1100
                    and "\n" not in caught["message"]
                ), (kind, how, caught)
        assert "plain failure" in lua("plain")["message"]

        # a service that lets an inner service's failure propagate: still hidden outside
        hidden(call_error("err-outer", "wrap", {"kind": "plain"}), "err-outer.wrap")
        hidden(
            call_error("err-outer", "wrap", {"kind": "undeclared"}), "err-outer.wrap"
        )
        # ...and the inner service's declared error is not one the outer service declares
        hidden(call_error("err-outer", "wrap", {"kind": "declared"}), "err-outer.wrap")

        # a remote implementation's error: without a structured code it is internal and bounded;
        # with a core code it keeps it
        remote = {
            "parameters": {
                "type": "object",
                "properties": {"kind": {"type": "string"}},
                "required": ["kind"],
                "additionalProperties": False,
            },
            "result": {"type": "string"},
            "param_order": ["kind"],
        }
        client.call(
            "services.register", {"name": "err-remote", "methods": {"echo": remote}}
        )
        error = call_error("err-remote", "echo", {"kind": "plain"})
        assert error["code"] == -32603 and error["data"] == {"code": "internal"}, error
        assert "s3cret" not in json.dumps(error), error
        error = call_error("err-remote", "echo", {"kind": "coded"})
        assert (error["code"], error["data"]) == (-32000, {"code": "unavailable"}), (
            error
        )

        # llm: an expected refusal is the declared error with its designed message; an unexpected
        # exception in the same place is internal, its text hidden
        def set_echo2():
            arguments = {"ref": "faux/echo2", "scope": "session", "session_id": session}
            return client.call_error("llm.set_model", arguments)

        mode("refuse")
        error = set_echo2()
        assert error["data"] == {"code": "llm.model_unavailable"}, error
        assert error["message"] == "echo2 is not admitted here", error
        mode("crash")
        hidden(set_echo2(), "llm.set_model")
        mode("decline")
        error = client.call_error("llm.login", {"provider": "errp", "key": "k"})
        assert (
            error["data"] == {"code": "llm.login_failed"}
            and error["message"] == "the user declined"
        ), error
        mode("crash")
        hidden(
            client.call_error("llm.login", {"provider": "errp", "key": "k"}),
            "llm.login",
        )

        # an unknown theme is the declared error on both theme methods that take a name
        for method in ["theme.select", "theme.preview"]:
            error = client.call_error(method, {"name": "no-such-theme"})
            assert error["data"] == {"code": "theme.unknown_theme"}, (method, error)

        # protocol errors carry a vocabulary code too
        error = client.call_error("no.such_method", {})
        assert (error["code"], error["data"]["code"]) == (-32601, "method_not_found"), (
            error
        )
        error = client.call_error("services.call", {"service": "err-probe"})
        assert (error["code"], error["data"]["code"]) == (
            -32602,
            "invalid_arguments",
        ), error
        schema = json.loads(os.popen(f"{sys.argv[1]} --clean rpc schema").read())
        numbers = {entry["number"] for entry in schema["errors"].values()}
        assert numbers == {-32700, -32600, -32601, -32602, -32603, -32000, -32800}, (
            numbers
        )
        assert (
            schema["errors"]["timed_out"]["number"] == -32000
            and "timeout" not in schema["errors"]
        )
        client.call("shutdown")
        assert client.p.wait(timeout=20) == 0
    finally:
        if client.p.poll() is None:
            client.p.kill()
            client.p.wait()
print("structured errors for Lua and RPC callers passed")
