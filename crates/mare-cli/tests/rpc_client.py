#!/usr/bin/env python3
"""Minimal `mare --rpc` client (stdlib only) — doubles as the protocol's end-to-end test.

usage: rpc_client.py path/to/mare

Drives the scripted faux provider through: initialize -> host tool registration -> hook
interception (tool/before blocks `bash`) -> prompt (wait, turnId-tagged events) -> history and
models -> prompt + abort -> state -> shutdown; disconnect during a policy hook; and
`approval.request` (allow_session runs the call, abort ends the turn).
"""

import http.server
import json
import os
import queue
import subprocess
import sys
import tempfile
import threading

MALFORMED_RESULTS = [
    {}, None, {"content": None}, {"content": 42}, {"content": {}},
    {"content": [{}]}, {"content": [{"type": "text"}]},
    {"content": "ignored", "isError": "not-a-boolean"},
]

SCRIPT = [
    {"tool_calls": [{"name": "lookup", "arguments": {"q": "answer", "n": None, "a": [], "o": {}}}]},
    {"tool_calls": [{"name": "malformed", "arguments": {}} for _ in MALFORMED_RESULTS]},
    {"tool_calls": [{"name": "bash", "arguments": {"command": "echo should-not-run"}}]},
    {"text": "done"},
    {"tool_calls": [{"name": "slow", "arguments": {}}]},
    {"text": "never reached"},
]


class Client:
    def __init__(self, argv, env, cwd):
        self.p = subprocess.Popen(
            argv,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            env=env,
            cwd=cwd,
            text=True,
            bufsize=1,
        )
        self.next_id = 0
        self.events = []
        self.tool_calls = []
        self.hook_calls = []
        self.statuses = []
        self.on_tool = None
        self.approvals = []
        self.on_hook = None  # (params) -> hook value
        self.on_approval = None  # (params) -> decision  # (msg) -> result dict, or None to not answer

    def send(self, msg):
        msg["jsonrpc"] = "2.0"
        self.p.stdin.write(json.dumps(msg) + "\n")
        self.p.stdin.flush()

    def request(self, method, params=None):
        self.next_id += 1
        self.send({"id": self.next_id, "method": method, "params": params or {}})
        return self.next_id

    def notify(self, method, params=None):
        self.send({"method": method, "params": params or {}})

    def tool_update(self, call_id, partial):
        self.notify("tool.update", {"callId": call_id, "partial": partial})

    def read(self):
        line = self.p.stdout.readline()
        if not line:
            raise RuntimeError("mare closed stdout")
        msg = json.loads(line)  # stdout must carry protocol messages only
        assert msg.get("jsonrpc") == "2.0", msg
        return msg

    def dispatch(self, msg):
        """Handle server notifications / callbacks; returns the message if it's a response."""
        method = msg.get("method")
        if method is None:
            return msg
        if method == "event":
            self.events.append(msg["params"])
        elif method == "status/changed":
            self.statuses.append(msg["params"])
        elif method == "tool.call":
            self.tool_calls.append(msg["params"])
            result = self.on_tool(msg) if self.on_tool else {"content": "ok"}
            if result is not None:
                self.send({"id": msg["id"], "result": result})
        elif method == "hook.call":
            self.hook_calls.append(msg["params"])
            call = msg["params"]["args"][0]
            if self.on_hook:
                value = self.on_hook(msg["params"])
            else:
                value = {"decision": "deny", "reason": "denied by host"} if call.get("name") == "bash" else None
            self.send({"id": msg["id"], "result": {"value": value}})
        elif method == "approval.request":
            self.approvals.append(msg["params"])
            decision = self.on_approval(msg["params"]) if self.on_approval else "deny"
            self.send({"id": msg["id"], "result": decision if isinstance(decision, dict) else {"decision": decision}})
        elif method in ("ui.select", "ui.input", "ui.confirm"):
            self.send({"id": msg["id"], "result": {}})
        return None

    def wait(self, rid):
        while True:
            msg = self.dispatch(self.read())
            if msg is not None and msg.get("id") == rid:
                if "error" in msg:
                    raise RuntimeError(f"rpc error: {msg['error']}")
                return msg["result"]

    def call(self, method, params=None):
        return self.wait(self.request(method, params))

    def call_error(self, method, params=None):
        rid = self.request(method, params)
        while True:
            msg = self.dispatch(self.read())
            if msg is not None and msg.get("id") == rid:
                assert "error" in msg and "result" not in msg, msg
                return msg["error"]

    def wait_status(self, state):
        """Read until the latest status/changed has this state (notifications are async: the
        final state may arrive just after the response that ended the turn)."""
        while not (self.statuses and self.statuses[-1]["state"] == state):
            self.dispatch(self.read())

    def wait_event(self, kind):
        while True:
            for e in self.events:
                if e["type"] == kind:
                    self.events.remove(e)
                    return e
            self.dispatch(self.read())


def queued_image_prompt(mare, env, work, crash=False):
    """Hold the first HTTP request open so busy admission cannot race completion."""
    requests = queue.Queue()
    release = threading.Event()

    class Provider(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            requests.put((self.path, body))
            assert release.wait(15), "first provider request was never released"
            payload = (
                'event: response.output_text.delta\n'
                'data: {"type":"response.output_text.delta","item_id":"msg","delta":"done"}\n\n'
                'event: response.output_item.done\n'
                'data: {"type":"response.output_item.done","item":{"id":"msg","type":"message",'
                '"role":"assistant","content":[{"type":"output_text","text":"done"}]}}\n\n'
                'event: response.completed\n'
                'data: {"type":"response.completed","response":{"id":"test",'
                '"status":"completed","output":[],"usage":{"input_tokens":1,"output_tokens":0}}}\n\n'
            ).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            try:
                self.wfile.write(payload)
            except (BrokenPipeError, ConnectionResetError):
                # The crash-recovery case deliberately kills the first client.
                pass

        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    c = None
    try:
        rpc_env = dict(env, OPENAI_API_KEY="test-key")
        argv = [
            mare, "--rpc", "--yolo", "--model", "openai/gpt-6.1-terra",
            "--set", f"plugins.provider-openai.base_url=http://127.0.0.1:{server.server_port}",
            "--set", "plugins.provider-openai.transport=http",
        ]
        c = Client(argv + ([] if crash else ["--no-session"]), rpc_env, work)
        c.call("initialize", {"protocolVersion": "2.0"})
        started = c.call("prompt", {"text": "first turn"})
        assert started["started"] and not started["queued"], started
        _, first = requests.get(timeout=15)
        assert "first turn" in json.dumps(first), first
        image = {"data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC", "mime": "image/png"}
        second_image = {"data": "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7", "mime": "image/gif"}
        queued = c.call("prompt", {
            "text": "queued image", "attachments": [image, second_image], "wait": True,
        })
        assert queued["queued"] is True and not queued.get("started", False), queued
        if crash:
            # SIGKILL after durable queue admission, before the first request can finish.
            c.p.kill()
            c.p.wait(timeout=10)
            c.p.stdin.close()
            c.p.stdout.close()
            release.set()
            c = Client(argv + ["--continue"], rpc_env, work)
            c.call("initialize", {"protocolVersion": "2.0"})
            assert c.call("command.run", {"text": "/continue"})["ok"]
            _, retry = requests.get(timeout=15)
            assert "first turn" in json.dumps(retry), retry
        else:
            release.set()
        path, body = requests.get(timeout=15)
        assert path == "/responses", path
        users = [item for item in body["input"] if item.get("role") == "user"]
        assert len(users) == 2, body
        assert users[-1]["content"] == [
            {"type": "input_text", "text": "queued image"},
            {"type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC", "detail": "auto"},
            {"type": "input_image", "image_url": "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7", "detail": "auto"},
        ], body
        for attachment in (image, second_image):
            assert sum(json.dumps(item).count(attachment["data"]) for item in body["input"]) == 1, body
        c.wait_event("agent/end")
        assert c.call("shutdown")["ok"]
        c.p.stdin.close()
        assert c.p.wait(timeout=20) == 0
        assert requests.empty(), "queued prompt caused duplicate provider requests"
        if crash:
            # A second restart must not resurrect the consumed inbox entry.
            c = Client(argv + ["--continue"], rpc_env, work)
            c.call("initialize", {"protocolVersion": "2.0"})
            completed = c.call("prompt", {"text": "fresh turn", "wait": True})
            assert not completed.get("queued", False), completed
            _, replayed = requests.get(timeout=15)
            users = [item for item in replayed["input"] if item.get("role") == "user"]
            assert len(users) == 3, replayed
            for attachment in (image, second_image):
                assert sum(json.dumps(item).count(attachment["data"]) for item in replayed["input"]) == 1, replayed
            assert c.call("shutdown")["ok"]
            c.p.stdin.close()
            assert c.p.wait(timeout=20) == 0
            assert requests.empty(), "consumed queue entry replayed after a second restart"
    finally:
        release.set()
        if c is not None and c.p.poll() is None:
            c.p.kill()
            c.p.wait(timeout=10)
        server.shutdown()
        server.server_close()


def host_tool_terminate(mare, env, work):
    """A host tool result with terminate=true ends the run without another model request
    (pi agent-loop.ts:281); the second scripted reply is never asked for."""
    with tempfile.TemporaryDirectory() as tmp:
        script = os.path.join(tmp, "faux.json")
        with open(script, "w") as f:
            json.dump([{"tool_calls": [{"name": "finish_tool", "arguments": {}}]}, {"text": "asked again"}], f)
        rpc_env = dict(env, MARE_HOME=os.path.join(tmp, "home"), MARE_FAUX_SCRIPT=script)
        c = Client([mare, "--rpc", "--yolo", "--model", "faux/echo"], rpc_env, work)
        try:
            c.call("initialize", {"capabilities": {"tools": True}, "callbackTimeoutMs": 10000})
            c.call("tools.register", {"tools": [{"name": "finish_tool", "description": "Ends the run",
                                                  "parameters": {"type": "object", "properties": {}}, "readonly": True}]})
            c.on_tool = lambda m: {"content": "final answer", "terminate": True}
            c.call("prompt", {"text": "go", "wait": True})
            c.wait_status("idle")
            starts = [e for e in c.events if e["type"] == "agent/turn-start"]
            assert len(starts) == 1, starts
            texts = [e for e in c.events if e["type"] == "agent/message"
                     and e["data"]["message"].get("role") == "assistant"
                     and "asked again" in json.dumps(e["data"]["message"])]
            assert texts == [], texts
        finally:
            c.p.kill()


def empty_and_image_only_tool_results(mare, env, work):
    """Empty {"content": []} and image-only host tool results emit JSON arrays in RPC events."""
    png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC"
    with tempfile.TemporaryDirectory() as tmp:
        script = os.path.join(tmp, "faux.json")
        with open(script, "w") as f:
            json.dump(
                [
                    {
                        "tool_calls": [
                            {"name": "empty_tool", "arguments": {}},
                            {"name": "image_only_tool", "arguments": {}},
                        ]
                    },
                    {"text": "done"},
                ],
                f,
            )
        rpc_env = dict(env, MARE_HOME=os.path.join(tmp, "home"), MARE_FAUX_SCRIPT=script)
        c = Client([mare, "--rpc", "--yolo", "--model", "faux/echo"], rpc_env, work)
        try:
            c.call(
                "initialize",
                {
                    "protocolVersion": "2.0",
                    "client": {"name": "rpc_client.py"},
                    "capabilities": {"tools": True},
                    "callbackTimeoutMs": 10000,
                },
            )
            c.call(
                "tools.register",
                {
                    "tools": [
                        {
                            "name": "empty_tool",
                            "description": "Returns an empty content array",
                            "parameters": {"type": "object", "properties": {}},
                            "readonly": True,
                        },
                        {
                            "name": "image_only_tool",
                            "description": "Returns an image-only content array",
                            "parameters": {"type": "object", "properties": {}},
                            "readonly": True,
                        },
                    ]
                },
            )

            def on_tool(m):
                if m["params"]["name"] == "empty_tool":
                    return {"content": []}
                if m["params"]["name"] == "image_only_tool":
                    return {"content": [{"type": "image", "data": png_b64, "mime": "image/png"}]}
                return {"content": "unexpected"}

            c.on_tool = on_tool
            r = c.call("prompt", {"text": "go", "wait": True})
            c.wait_status("idle")
            assert r["result"].get("text") == "done", r

            expected_image_content = [{"type": "image", "data": png_b64, "mime": "image/png"}]

            def expected_content(name):
                return expected_image_content if name == "image_only_tool" else []

            tool_msg_events = [
                e for e in c.events
                if e["type"] == "agent/message" and e["data"]["message"].get("role") == "tool_result"
            ]
            assert [e["data"]["message"]["tool_name"] for e in tool_msg_events] == [
                "empty_tool",
                "image_only_tool",
            ], tool_msg_events
            for ev in tool_msg_events:
                content = ev["data"]["message"]["content"]
                assert isinstance(content, list) and content == expected_content(ev["data"]["message"]["tool_name"]), ev

            tool_result_events = [e for e in c.events if e["type"] == "agent/tool-result"]
            assert [e["data"]["call"]["name"] for e in tool_result_events] == [
                "empty_tool",
                "image_only_tool",
            ], tool_result_events
            for ev in tool_result_events:
                assert ev["data"]["result_status"] == "success", ev
                content = ev["data"]["message"]["content"]
                assert isinstance(content, list) and content == expected_content(ev["data"]["call"]["name"]), ev

            empty_end = next(
                e for e in c.events
                if e["type"] == "agent/tool-end" and e["data"]["call"]["name"] == "empty_tool"
            )
            assert isinstance(empty_end["data"]["result"]["content"], list), empty_end
            assert empty_end["data"]["result"]["content"] == [], empty_end

            image_user_msgs = [
                e for e in c.events
                if e["type"] == "agent/message"
                and e["data"]["message"].get("role") == "user"
                and any(
                    b.get("type") == "image" and b.get("data") == png_b64
                    for b in e["data"]["message"].get("content", [])
                )
            ]
            assert len(image_user_msgs) == 0, c.events

            for msg_source in (r["result"]["messages"], c.call("session.messages")["messages"]):
                tr = [m for m in msg_source if m.get("role") == "tool_result"]
                assert [m["tool_name"] for m in tr] == ["empty_tool", "image_only_tool"], tr
                for m in tr:
                    assert isinstance(m["content"], list) and m["content"] == expected_content(m["tool_name"]), m
        finally:
            c.call("shutdown", {})
            c.p.wait(timeout=10)


def options_redaction_and_describe(mare, work):
    with tempfile.TemporaryDirectory() as home:
        cfg_dir = os.path.join(home, "config")
        os.makedirs(cfg_dir)
        with open(os.path.join(cfg_dir, "init.lua"), "w") as f:
            f.write(
                """
mare.setup({ border = "double", editor = "sk-PY_RAW_TOKEN_1234567890abcdef" })
mare.provider("example", {
  api_key = "PY_API_KEY_SENTINEL",
  headers = { ["X-Secret"] = "PY_HDR_SENTINEL" },
  query = { token = "PY_QUERY_SENTINEL" },
  query_params = { sig = "PY_QP_SENTINEL" },
  base_url = "https://example.invalid/?secret=PY_URL_SENTINEL",
  retries = 4,
})
mare.plugin("probe", {
  private_value = "PY_PLUGIN_SECRET",
  public_value = "py-ok",
  nested = { headers = { Authorization = "Bearer PY_NESTED_HDR" }, query = { auth = "PY_NESTED_Q" } },
})
mare.config_sensitive("plugins.probe.private_value")
"""
            )
        env = dict(os.environ, MARE_HOME=home)
        c = Client([mare, "--rpc", "--yolo", "--model", "faux/echo", "--no-session"], env, work)
        try:
            init = c.call("initialize", {"protocolVersion": "2.0"})
            assert "config.describe" in init["capabilities"]["methods"], init
            sentinels = (
                "PY_RAW_TOKEN_1234567890abcdef",
                "PY_API_KEY_SENTINEL",
                "PY_HDR_SENTINEL",
                "PY_QUERY_SENTINEL",
                "PY_QP_SENTINEL",
                "PY_URL_SENTINEL",
                "PY_PLUGIN_SECRET",
                "PY_NESTED_HDR",
                "PY_NESTED_Q",
            )
            for req in ({}, {"keys": []}, {"keys": ["providers"]}):
                res = c.call("options.get", req)
                dumped = json.dumps(res)
                for s in sentinels:
                    assert s not in dumped, f"{s} leaked in {req}: {dumped}"
                assert res["providers"]["example"]["api_key"] == "[REDACTED]", res
                assert res["providers"]["example"]["headers"] == "[REDACTED]", res
                assert res["providers"]["example"]["query"] == "[REDACTED]", res
                assert res["providers"]["example"]["query_params"] == "[REDACTED]", res
                assert res["providers"]["example"]["retries"] == 4, res
                if "plugins" in res:
                    assert res["plugins"]["probe"]["private_value"] == "[REDACTED]", res
                    assert res["plugins"]["probe"]["public_value"] == "py-ok", res
                    assert res["plugins"]["probe"]["nested"]["headers"] == "[REDACTED]", res
                    assert res["plugins"]["probe"]["nested"]["query"] == "[REDACTED]", res
            dotted = c.call("options.get", {"keys": ["plugins.probe.private_value", "plugins.probe.public_value"]})
            assert dotted["plugins.probe.private_value"] == "[REDACTED]", dotted
            assert dotted["plugins.probe.public_value"] == "py-ok", dotted
            desc = c.call("options.get", {"keys": ["border", "providers", "plugins.probe.private_value"], "describe": True})
            dumped_desc = json.dumps(desc)
            for s in sentinels:
                assert s not in dumped_desc, f"{s} leaked in describe: {dumped_desc}"
            assert desc["border"]["effective"] == "double", desc
            assert desc["border"]["default"] == "rounded", desc
            assert desc["border"]["source"]["layer"] == "user", desc
            assert desc["border"]["redacted"] is False, desc
            assert desc["providers"]["redacted"] is True, desc
            assert desc["plugins.probe.private_value"]["effective"] == "[REDACTED]", desc
            assert desc["plugins.probe.private_value"]["sensitive"] is True, desc
            assert desc["plugins.probe.private_value"]["redacted"] is True, desc
            cfg = c.call("config.describe", {"keys": ["border", "providers"]})
            assert cfg["options"]["border"]["effective"] == "double", cfg
            assert cfg["options"]["providers"]["redacted"] is True, cfg
            assert c.call("shutdown")["ok"]
            c.p.stdin.close()
            assert c.p.wait(timeout=20) == 0
        finally:
            if c.p.poll() is None:
                c.p.kill()
                c.p.wait(timeout=10)


def main():
    mare = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else "target/debug/mare")
    with tempfile.TemporaryDirectory() as tmp:
        script = os.path.join(tmp, "faux.json")
        with open(script, "w") as f:
            json.dump(SCRIPT, f)
        work = os.path.join(tmp, "work")
        os.makedirs(work)
        env = dict(
            os.environ, MARE_HOME=os.path.join(tmp, "home"), MARE_FAUX_SCRIPT=script
        )
        # Uninitialized connection: shutdown works, business methods fail (-32600).
        shut_only = Client([mare, "--rpc", "--yolo", "--model", "faux/echo", "--no-session"], env, work)
        assert shut_only.call("shutdown")["ok"]
        shut_only.p.stdin.close()
        assert shut_only.p.wait(timeout=20) == 0

        c = Client([mare, "--rpc", "--yolo", "--model", "faux/echo", "--no-session"], env, work)

        pre_init_calls = [
            ("prompt", {"text": "blocked"}),
            ("options.get", {}),
            ("options.set", {"values": {"effort": "low"}}),
            ("tools.register", {"tools": []}),
            ("hooks.subscribe", {"hooks": []}),
            ("models.list", {}),
            ("command.run", {"text": "/help"}),
            ("state.get", {}),
            ("status.get", {}),
        ]
        for method, params in pre_init_calls:
            err = c.call_error(method, params)
            assert err["code"] == -32600, (method, err)

        for bad_version in ("1.7", "2", "2.invalid", "2.0.1", "", " 2.0"):
            err = c.call_error("initialize", {"protocolVersion": bad_version})
            assert err["data"]["code"] == "unsupported_version", (bad_version, err)
            for method, params in pre_init_calls[:3]:
                after = c.call_error(method, params)
                assert after["code"] == -32600, (bad_version, method, after)

        init = c.call(
            "initialize",
            {
                "protocolVersion": "2.0",
                "client": {"name": "rpc_client.py"},
                "capabilities": {"tools": True, "hooks": True, "ui": True},
                "callbackTimeoutMs": 10000,
            },
        )
        assert (
            init["protocolVersion"].split(".")[0] == "2"
            and "prompt" in init["capabilities"]["methods"]
            and "realtime.start" in init["capabilities"]["methods"]
            and init["capabilities"]["video"] is False
            and init["capabilities"]["realtime"] is False
            and init["capabilities"]["media"] == {"video": False, "realtimeAudio": False, "voices": []}
        ), init

        # Realtime audio and video inputs report explicit unsupported errors when no backend exists.
        for method, params in (
            ("realtime.start", {"outputModality": "audio", "voice": "alloy"}),
            ("realtime.append", {"sessionId": "rt-1", "audio": {"data": "AAAA", "sampleRate": 24000, "numChannels": 1}}),
            ("realtime.stop", {"sessionId": "rt-1"}),
        ):
            err = c.call_error(method, params)
            assert err["code"] == -32000 and err["data"] == {"code": "unsupported", "data": {"capability": "realtime"}}, (method, err)
            assert "unsupported" in err["message"].lower(), (method, err)

        for payload in (
            {"text": "watch", "attachments": [{"kind": "video", "mime": "video/mp4", "data": "AAAA"}]},
            {"text": "watch", "attachments": [{"path": "clip.mp4"}]},
            {"text": "watch", "content": [{"type": "video", "url": "https://example.com/clip.mp4"}]},
        ):
            err = c.call_error("prompt", payload)
            assert err["code"] == -32000 and err["data"] == {"code": "unsupported", "data": {"capability": "video"}}, (payload, err)
            assert "unsupported" in err["message"].lower(), (payload, err)

        # Provider hooks carry credentials and cannot be forwarded to an RPC host.
        for event in ("provider/request", "provider/transport", "provider/event"):
            try:
                c.call("hooks.subscribe", {"hooks": [{"event": event, "mode": "bail"}]})
            except RuntimeError as error:
                assert "private" in str(error).lower(), error
            else:
                raise AssertionError(f"RPC accepted private hook {event}")

        # Unsupported or missing schemas fail at registration and leave the connection usable.
        for bad in (
            {"name": "bad", "description": "bad", "parameters": {"type": "object", "properties": {"x": {"format": "email"}}}},
            {"name": "missing", "description": "missing"},
        ):
            try:
                c.call("tools.register", {"tools": [bad]})
            except RuntimeError as error:
                assert bad["name"] in str(error), error
            else:
                raise AssertionError(f"accepted invalid schema: {bad}")

        c.call(
            "tools.register",
            {
                "tools": [
                    {
                        "name": "lookup",
                        "description": "Look something up on the host",
                        "parameters": {
                            "type": "object",
                            "properties": {"q": {"type": "string"}, "n": {"const": None},
                                           "a": {"type": "array"}, "o": {"type": "object"}},
                            "required": ["q", "n", "a", "o"],
                        },
                        "readonly": True,
                    },
                    {
                        "name": "slow",
                        "description": "Never answers",
                        "parameters": {"type": "object", "properties": {}},
                    },
                    {
                        "name": "malformed",
                        "description": "Returns a malformed result from the host",
                        "parameters": {"type": "object", "properties": {}},
                    },
                ]
            },
        )
        c.call("hooks.subscribe", {"hooks": [{"event": "tool/before", "mode": "bail"}]})

        # 1. prompt: a valid host tool, a malformed host response surfaced as a tool error,
        # then a hook-blocked bash call and the final answer.
        malformed_results = iter(MALFORMED_RESULTS)

        def tool_result(m):
            if m["params"]["name"] == "lookup":
                call_id = m["params"]["callId"]
                c.tool_update(call_id, {"output": "searching..."})
                c.tool_update("unknown-call-id", {"output": "should-be-dropped"})
                c.send({"id": m["id"], "result": {"content": "42"}})
                c.tool_update(call_id, {"output": "late-after-result"})
                return None
            if m["params"]["name"] == "malformed":
                reply = next(malformed_results)
                if reply is None:
                    c.send({"id": m["id"], "result": None})
                return reply
            return None

        c.on_tool = tool_result
        r = c.call("prompt", {"text": "go", "wait": True})
        result = r["result"]
        assert result.get("text") == "done", result
        assert [t["name"] for t in c.tool_calls] == ["lookup"] + ["malformed"] * len(MALFORMED_RESULTS), c.tool_calls
        assert c.tool_calls[0]["arguments"] == {"q": "answer", "n": None, "a": [], "o": {}}
        assert {h["args"][0]["name"] for h in c.hook_calls} == {"lookup", "malformed", "bash"}, (
            c.hook_calls
        )
        dump = json.dumps(result.get("messages", []))
        assert "42" in dump and "invalid result" in dump and "denied by host" in dump, dump
        invalid_results = [
            m for m in result.get("messages", [])
            if m.get("role") == "tool_result" and m.get("tool_name") == "malformed"
        ]
        assert len(invalid_results) == len(MALFORMED_RESULTS), invalid_results
        assert all(m.get("is_error") for m in invalid_results), invalid_results
        assert any(e["type"] == "agent/tool-end" for e in c.events), "no tool-end event"
        tool_results = [e["data"] for e in c.events if e["type"] == "agent/tool-result"]
        assert tool_results, "no agent/tool-result events"
        for tr in tool_results:
            assert isinstance(tr["call"]["id"], str) and tr["call"]["id"], tr
            assert isinstance(tr["call"]["name"], str) and tr["call"]["name"], tr
            assert tr["message"]["role"] == "tool_result", tr
            assert isinstance(tr["message"]["content"], list), tr
            assert tr["message"]["tool_call_id"] == tr["call"]["id"], tr
        tool_updates = [e for e in c.events if e["type"] == "agent/tool-update"]
        assert any(
            e["data"].get("partial", {}).get("output") == "searching..." for e in tool_updates
        ), tool_updates
        assert not any(
            e["data"].get("partial", {}).get("output") in ("should-be-dropped", "late-after-result")
            for e in tool_updates
        ), tool_updates
        # every event of the run carries the prompt's turnId; seq strictly increases
        turn = r["turnId"]
        run_events = [e for e in c.events if e.get("turnId") == turn]
        assert any(e["type"] == "agent/start" for e in run_events), c.events[:3]
        eseq = [e["seq"] for e in c.events]
        assert eseq == sorted(eseq) and len(set(eseq)) == len(eseq), eseq
        # history and models
        msgs = c.call("session.messages")["messages"]
        assert any(m.get("role") == "assistant" for m in msgs), msgs
        assert "entries" in c.call("session.entries")
        models = c.call("models.list")
        assert any(m.get("ref") == "faux/echo" for m in models["models"]), models
        # unified state (SPEC §5.10): working while the turn ran, idle after, seq increasing
        c.wait_status("idle")
        states = [s["state"] for s in c.statuses]
        assert "working" in states and states[-1] == "idle", states
        seqs = [s["seq"] for s in c.statuses]
        assert seqs == sorted(seqs) and len(set(seqs)) == len(seqs), seqs

        # 2. prompt without waiting; abort while the host tool is pending
        c.events.clear()
        r = c.call("prompt", {"text": "again"})
        assert r["started"], r
        while not any(t["name"] == "slow" for t in c.tool_calls):
            c.dispatch(c.read())
        slow_call_id = next(t["callId"] for t in c.tool_calls if t["name"] == "slow")
        c.tool_update(slow_call_id, {"output": "working..."})
        live_update = c.wait_event("agent/tool-update")
        assert live_update["data"]["partial"]["output"] == "working...", live_update
        try:
            c.call("session.new")
        except RuntimeError as error:
            assert "turn" in str(error).lower(), error
        else:
            raise AssertionError("RPC session.new switched while a turn was running")
        assert c.call("abort")["ok"]
        c.tool_update(slow_call_id, {"output": "late-after-cancel"})
        end = c.wait_event("agent/end")
        assert "never reached" not in json.dumps(end), end
        assert not any(
            e["type"] == "agent/tool-update"
            and e["data"].get("partial", {}).get("output") == "late-after-cancel"
            for e in c.events
        ), c.events

        state = c.call("state.get")
        assert isinstance(state, dict), state
        assert c.call("shutdown")["ok"]
        c.p.stdin.close()
        code = c.p.wait(timeout=20)
        assert code == 0, f"exit code {code}"

        # 3. disconnect while a policy hook (tool/before) is pending: the call is denied —
        #    the tool never runs — and mare exits instead of waiting for the gone host
        marker = os.path.join(work, "ran")
        with open(script, "w") as f:
            json.dump(
                [
                    {"tool_calls": [{"name": "bash", "arguments": {"command": f"touch {marker}"}}]},
                    {"text": "after"},
                ],
                f,
            )
        c = Client([mare, "--rpc", "--yolo", "--model", "faux/echo", "--no-session"], env, work)
        c.call(
            "initialize",
            {"protocolVersion": "2.0", "capabilities": {"hooks": True}, "callbackTimeoutMs": 60000},
        )
        c.call("hooks.subscribe", {"hooks": [{"event": "tool/before", "mode": "policy"}]})
        c.request("prompt", {"text": "go"})
        while True:
            m = c.read()
            if m.get("method") == "hook.call":
                break
        c.p.stdin.close()  # disconnect mid-callback, never answering
        code = c.p.wait(timeout=20)
        assert code == 0, f"exit code {code}"
        assert not os.path.exists(marker), "tool ran although its policy hook disconnected"

        # 4. approvals over RPC: tool/before asks, the host answers approval.request —
        #    allow_session runs the first call, abort refuses the second and ends the turn
        one, two = os.path.join(work, "one"), os.path.join(work, "two")
        subdir = os.path.join(work, "subdir")
        os.mkdir(subdir)
        with open(script, "w") as f:
            json.dump(
                [
                    {"tool_calls": [{"name": "bash", "arguments": {"command": f"cd {subdir}"}}]},
                    {"tool_calls": [{"name": "bash", "arguments": {"command": f"touch {one}"}}]},
                    {"tool_calls": [{"name": "bash", "arguments": {"command": f"touch {two}"}}]},
                    {"text": "never reached"},
                ],
                f,
            )
        c = Client([mare, "--rpc", "--yolo", "--model", "faux/echo", "--no-session"], env, work)
        init = c.call(
            "initialize",
            {"protocolVersion": "2.0", "capabilities": {"hooks": True, "approvals": True}},
        )
        assert init["capabilities"]["callbacks"]["approvals"], init
        c.call("hooks.subscribe", {"hooks": [{"event": "tool/before", "mode": "policy"}]})
        c.on_hook = lambda params: (
            None if params["args"][0]["arguments"]["command"].startswith("cd ")
            else {"decision": "ask", "reason": "needs approval"}
        )
        c.on_approval = lambda p: "allow_session" if p["command"].endswith("one") else "abort"
        r = c.call("prompt", {"text": "go", "wait": True})
        assert os.path.exists(one) and not os.path.exists(two), r
        assert r["result"].get("error") == "aborted", r
        first = c.approvals[0]
        assert first["kind"] == "tool" and first["tool"] == "bash" and first["cwd"] == subdir, first
        assert first["reason"] == "needs approval", first
        assert c.call("shutdown")["ok"]
        c.p.stdin.close()
        assert c.p.wait(timeout=20) == 0
        # Structured permission grants use the same callback, including a partial response.
        grant_dir = os.path.join(work, "grant")
        os.mkdir(grant_dir)
        with open(script, "w") as f:
            json.dump([
                {"tool_calls": [{"name": "request_permissions", "arguments": {
                    "additional_permissions": {"write": [grant_dir], "network": True},
                    "justification": "write the report", "scope": "session"}}]},
                {"tool_calls": [{"name": "write", "arguments": {"path": os.path.join(grant_dir, "report"), "content": "ok"}}]},
                {"text": "done"},
            ], f)
        c = Client([mare, "--rpc", "--permission", "read-only", "--model", "faux/echo", "--no-session"], env, work)
        c.call("initialize", {"protocolVersion": "2.0", "capabilities": {"approvals": True}})
        c.on_approval = lambda p: {"decision": "allow", "permissions": {"write": [grant_dir]}, "scope": "session"}
        c.call("prompt", {"text": "write report", "wait": True})
        assert len(c.approvals) == 1, c.approvals
        assert c.approvals[0]["requestedPermissions"]["network"] is True, c.approvals
        assert c.approvals[0]["scope"] == "session", c.approvals
        assert open(os.path.join(grant_dir, "report")).read() == "ok"
        assert c.call("shutdown")["ok"]
        c.p.stdin.close()
        assert c.p.wait(timeout=20) == 0
        queued_image_prompt(mare, env, work)
        with tempfile.TemporaryDirectory() as recovery_home:
            queued_image_prompt(mare, dict(env, MARE_HOME=recovery_home), work, crash=True)
        host_tool_terminate(mare, env, work)
        empty_and_image_only_tool_results(mare, env, work)

        options_redaction_and_describe(mare, work)
    print("rpc_client: ok")


if __name__ == "__main__":
    main()
