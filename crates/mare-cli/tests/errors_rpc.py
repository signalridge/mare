#!/usr/bin/env python3
"""One error value for Lua and RPC callers (SPEC 5.8.1 "错误"): a declared service error keeps its
code and data on both sides; undeclared codes, data off the declared schema, unencodable and
plain errors become `internal` with a fixed message (the original goes to the log only);
JSON-RPC numbers are the standard five, -32000 and -32800.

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
      elseif kind=="plain" then error("plain failure s3cret\nwith a second line")
      elseif kind=="long" then error(LONG.."s3cret")
      end
      return "ok"
    end
    ctx:provide("err-probe",{raise=raise,quiet=raise})
  end}
"""

# A second plugin: what a Lua caller of err-probe catches, reported as JSON.
CALLER = r"""
return {name="err-caller",provide={"err-caller"},contracts={["err-caller"]={methods={catch={doc="call err-probe and report the error",
    expose="both",params={type="object",properties={kind={type="string"},method={type="string"}},required={"kind","method"},additionalProperties=false},
    order={"kind","method"},result={type="object"}}}}},
  apply=function(ctx)
    ctx:provide("err-caller",{catch=function(_,_,kind,method)
      local ok,e=pcall(function() local p=ctx:inject("err-probe") return p[method](p,kind) end)
      assert(not ok,"err-probe did not fail")
      assert(type(e)=="table","a Lua caller catches a table, got "..type(e))
      return {code=e.code,message=e.message,data=e.data,text=tostring(e)}
    end})
  end}
"""

# Every way to fail that must reach callers as `internal`, never with its original text.
INTERNAL = [
    "undeclared",
    "foreign",
    "unencodable",
    "baddata",
    "downdata",
    "plain",
    "long",
]

with tempfile.TemporaryDirectory(prefix="me-", dir=Path.home() / ".cache") as directory:
    root = Path(directory)
    home = root / "home"
    (home / "config/plugins").mkdir(parents=True)
    (home / "config/init.lua").write_text("")
    (home / "config/plugins/err-probe.lua").write_text(PROBE)
    (home / "config/plugins/err-caller.lua").write_text(CALLER)
    faux = root / "faux.json"
    faux.write_text("[]")
    env = dict(os.environ, MARE_HOME=str(home), MARE_FAUX_SCRIPT=str(faux))
    client = Client(
        [sys.argv[1], "--rpc", "--yolo", "--model", "faux/echo", "--no-session"],
        env,
        root,
    )

    def rpc(kind, method="raise"):
        return client.call_error(
            "services.call",
            {"service": "err-probe", "method": method, "arguments": {"kind": kind}},
        )

    def lua(kind, method="raise"):
        return client.call(
            "services.call",
            {
                "service": "err-caller",
                "method": "catch",
                "arguments": {"kind": kind, "method": method},
            },
        )

    try:
        client.call("initialize", {"capabilities": {"services": True}})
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
        caught = lua("declared")
        assert caught["code"] == "err-probe.too_large", caught
        assert caught["data"] == {"max_chars": 4, "actual_chars": 9}, caught
        assert caught["text"] == "err-probe.too_large: input is too large", caught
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
        # does not declare, plain and huge errors: `internal`. RPC callers get nothing of the
        # original (it goes to the log); in-process Lua callers are trusted (SPEC 5.13.1) and
        # see it, bounded, but never the undeclared data
        for kind in INTERNAL:
            error = rpc(kind)
            assert error["code"] == -32603 and error["data"] == {"code": "internal"}, (kind, error)
            assert error["message"] == "err-probe.raise failed (details are in the log)", (kind, error)
            assert "s3cret" not in json.dumps(error), (kind, error)
            caught = lua(kind)
            assert caught["code"] == "internal" and caught.get("data") is None, (kind, caught)
            assert caught["message"].startswith("err-probe.raise failed: "), (kind, caught)
            assert len(caught["message"].encode()) <= 1100 and "\n" not in caught["message"], (kind, caught)
        assert "plain failure" in lua("plain")["message"]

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
