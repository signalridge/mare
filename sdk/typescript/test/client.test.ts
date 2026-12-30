import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { describe, it } from "node:test";
import { promisify } from "node:util";
import {
  IncompatibleServerError,
  Mare,
  MareRpcError,
  PROTOCOL_VERSION,
  TransportClosedError,
  UnsupportedError,
  UsageError,
  type EventParams,
  type PublicEvent,
} from "../src/index.js";
import { FakeServer } from "./fake-server.js";

const execFileAsync = promisify(execFile);

function assertExhaustivePublicEvent(ev: PublicEvent): string {
  switch (ev.type) {
    case "approval/changed":
    case "approval/requested":
    case "approval/resolved":
    case "approval/review-result":
    case "compact/completed":
    case "compact/stage":
    case "compact/started":
    case "host/notice":
    case "interaction/requested":
    case "interaction/resolved":
    case "item/completed":
    case "item/delta":
    case "item/started":
    case "jobs/changed":
    case "locale/changed":
    case "model/changed":
    case "permission/changed":
    case "queue/changed":
    case "session/changed":
    case "session/navigated":
    case "status/changed":
    case "step/completed":
    case "step/started":
    case "subagent/completed":
    case "subagent/progress":
    case "subagent/started":
    case "tasks/changed":
    case "tasks/progress":
    case "turn/completed":
    case "turn/started":
    case "ui/card":
    case "ui/keymap-changed":
    case "ui/print":
    case "usage/changed":
    case "web/providers-changed":
      return ev.type;
    default: {
      const unreachable: never = ev;
      return unreachable;
    }
  }
}

describe("Mare client core", () => {
  it("keeps PublicEvent union exhaustive", () => {
    const sample: PublicEvent = {
      type: "turn/started",
      seq: 1,
      data: { turn_id: "t1" } as Extract<PublicEvent, { type: "turn/started" }>["data"],
    };
    assert.equal(assertExhaustivePublicEvent(sample), "turn/started");
  });

  it("rejects incompatible major protocol version and closes transport", async () => {
    const server = new FakeServer((req) => {
      if (req.method === "initialize") {
        throw Object.assign(
          new Error(`protocol ${PROTOCOL_VERSION} is not supported (server speaks 2.9)`),
          { rpcCode: -32000, dataCode: "unsupported_version" },
        );
      }
      return server.defaultHandle(req);
    });

    await assert.rejects(
      Mare.fromTransport(server),
      (err: unknown) => {
        assert.ok(err instanceof IncompatibleServerError);
        assert.equal(err.sdkProtocol, PROTOCOL_VERSION);
        assert.equal(err.serverProtocol, "2.9");
        return true;
      },
    );
    assert.ok(server.isClosed);
    assert.equal(server.closeCalls, 1);
  });

  it("checks supports() for typed wrappers but lets untyped call() reach the server", async () => {
    const server = new FakeServer((req) => {
      if (req.method === "myplugin.lookup") {
        return { found: true, id: req.params?.id };
      }
      return server.defaultHandle(req);
    });
    server.methods = ["initialize", "shutdown", "events.subscribe"];

    await using mare = await Mare.fromTransport(server);
    assert.equal(mare.supports("session.create"), false);

    const beforeCount = server.received.length;
    await assert.rejects(mare.startSession(), UnsupportedError);
    assert.equal(server.received.length, beforeCount);

    const pluginResult = await mare.call("myplugin.lookup", { id: 42 });
    assert.deepEqual(pluginResult, { found: true, id: 42 });

    await assert.rejects(
      mare.call("missing.method", {}),
      (err: unknown) => {
        assert.ok(err instanceof MareRpcError);
        assert.equal(err.code, -32601);
        assert.equal(err.dataCode, "method_not_found");
        return true;
      },
    );
  });

  it("declares only installed capabilities", async () => {
    const serverNoHandler = new FakeServer();
    await using mare1 = await Mare.fromTransport(serverNoHandler);
    assert.deepEqual(serverNoHandler.lastInitParams?.capabilities, {
      callbacks: false,
      ui: false,
      approvals: false,
      elicitation: false,
    });
    void mare1;

    const serverWithApproval = new FakeServer();
    await using mare2 = await Mare.fromTransport(serverWithApproval, {
      onApproval: async () => ({ decision: "deny" }),
    });
    assert.deepEqual(serverWithApproval.lastInitParams?.capabilities, {
      callbacks: false,
      ui: false,
      approvals: true,
      elicitation: false,
    });
    void mare2;
  });

  it("sends exactly one live-only events.subscribe{scope:all} and reserves call('events.subscribe')", async () => {
    const server = new FakeServer();
    await using mare = await Mare.fromTransport(server, {
      events: { include: ["turn/*"], exclude: ["item/delta"] },
    });

    await mare.startSession({ name: "s1" });
    await mare.resumeSession("sess-2");

    const subscribes = server.received.filter((m) => m.method === "events.subscribe");
    assert.equal(subscribes.length, 1);
    assert.deepEqual(subscribes[0]?.params, {
      scope: "all",
      include: ["turn/*"],
      exclude: ["item/delta"],
    });

    const creates = server.received.filter((m) => m.method === "session.create");
    assert.equal(creates.length, 1);
    assert.equal(creates[0]?.params?.subscribe, undefined);
    assert.equal(typeof creates[0]?.params?.request_id, "string");

    const loads = server.received.filter((m) => m.method === "session.load");
    assert.equal(loads.length, 1);
    assert.equal(loads[0]?.params?.subscribe, undefined);

    await assert.rejects(
      mare.call("events.subscribe", { session_id: "sess-1" }),
      UsageError,
    );
    assert.equal(
      server.received.filter((m) => m.method === "events.subscribe").length,
      1,
    );
  });

  it("routes session events synchronously after session.create reply and drops unowned sessions from routing", async () => {
    const seenBySession: EventParams[] = [];
    const seenByRaw: EventParams[] = [];
    const server = new FakeServer((req) => {
      if (req.method === "session.create") {
        // Emit response and an event for the new session back-to-back synchronously.
        setImmediate(() => {
          server.emitFrame({
            jsonrpc: "2.0",
            id: req.id,
            result: {
              session_id: "sess-sync",
              session_epoch: "epoch-sync",
              cwd: "/tmp",
              loaded: true,
              created_at_ms: 1,
              updated_at_ms: 1,
            },
          });
          server.emitNotification("event", {
            type: "turn/started",
            session_id: "sess-sync",
            seq: 1,
            data: { turn_id: "t-sync" },
          });
        });
        return new Promise(() => {
          // Handled above by direct emitFrame so both frames arrive in sequence.
        });
      }
      return server.defaultHandle(req);
    });

    await using mare = await Mare.fromTransport(server);
    mare.on("event", (ev) => seenByRaw.push(ev));

    // Patch register hook on the session created synchronously in onResult.
    const origRegister = (mare as unknown as { registerSession: Function }).registerSession;
    (mare as unknown as { registerSession: Function }).registerSession = function (
      ...args: unknown[]
    ) {
      const s = origRegister.apply(this, args);
      s.dispatchEvent = (ev: EventParams) => seenBySession.push(ev);
      return s;
    };

    const s = await mare.startSession();
    assert.equal(s.id, "sess-sync");
    assert.equal(seenBySession.length, 1);
    assert.equal(seenBySession[0]?.seq, 1);

    // Event for an unknown session is seen by raw on("event"), not routed to s.
    server.emitNotification("event", {
      type: "turn/started",
      session_id: "sess-unowned",
      seq: 2,
      data: { turn_id: "t-other" },
    });
    assert.equal(seenBySession.length, 1);
    assert.equal(seenByRaw.length, 2);
  });

  it("exposes startupSession when initialize returns one", async () => {
    const server = new FakeServer();
    server.startupSession = {
      session_id: "sess-startup",
      session_epoch: "epoch-0",
      cwd: "/tmp",
      loaded: true,
      created_at_ms: 1,
      updated_at_ms: 1,
    };

    await using mare = await Mare.fromTransport(server);
    assert.equal(mare.startupSession?.id, "sess-startup");
    assert.equal(mare.startupSession?.epoch, "epoch-0");
  });

  it("fails pending and later requests on disconnect and malformed JSON without leaking raw payloads", async () => {
    const server = new FakeServer((req) => {
      if (req.method === "slow.op") {
        return new Promise(() => {});
      }
      return server.defaultHandle(req);
    });

    const mare = await Mare.fromTransport(server);
    const pending = mare.call("slow.op");
    server.disconnect("boom");

    await assert.rejects(pending, TransportClosedError);
    await assert.rejects(mare.call("session.list"), TransportClosedError);
    assert.equal(server.sentAfterClose.length, 0);

    const server2 = new FakeServer((req) => {
      if (req.method === "slow.op") {
        return new Promise(() => {});
      }
      return server2.defaultHandle(req);
    });
    const mare2 = await Mare.fromTransport(server2);
    const pending2 = mare2.call("slow.op");
    server2.emitRawLine("{not-json secret-token-value");
    await assert.rejects(
      pending2,
      (err: unknown) => {
        assert.ok(err instanceof TransportClosedError);
        assert.ok(!err.message.includes("secret-token-value"));
        return true;
      },
    );
    assert.ok(server2.isClosed);
  });

  it("supports idempotent concurrent close()", async () => {
    const server = new FakeServer();
    const mare = await Mare.fromTransport(server);
    await Promise.all([mare.close(), mare.close(), mare.close()]);
    assert.equal(
      server.received.filter((m) => m.method === "shutdown").length,
      1,
    );
    assert.equal(server.closeCalls, 1);
  });

  it("cancels in-flight callbacks on $/cancel_request and bounds thrown errors without stack traces", async () => {
    const secretStack = "Error: boom\n    at secretFn (/private/path/secret.ts:1:1)";
    let aborted = false;
    let resolveLate: ((v: { decision: "allow" }) => void) | undefined;

    const server = new FakeServer();
    await using mare = await Mare.fromTransport(server, {
      onApproval: async (req, ctx) => {
        if (req.tool === "throw-tool") {
          const err = new Error("handler failed");
          err.stack = secretStack;
          throw err;
        }
        ctx.signal.addEventListener("abort", () => {
          aborted = true;
        });
        return new Promise((resolve) => {
          resolveLate = resolve;
        });
      },
    });

    const thrown = server.sendCallback("approval.request", {
      session_id: "sess-1",
      kind: "tool",
      tool: "throw-tool",
      cwd: "/tmp",
    });
    const thrownRes = await thrown.response;
    assert.equal(thrownRes.error?.code, -32603);
    assert.equal(thrownRes.error?.message, "handler failed");
    assert.ok(!JSON.stringify(thrownRes).includes("/private/path/secret.ts"));

    const cancelled = server.sendCallback("approval.request", {
      session_id: "sess-1",
      kind: "tool",
      tool: "wait-tool",
      cwd: "/tmp",
    });
    cancelled.response.catch(() => undefined);
    server.emitNotification("$/cancel_request", { id: cancelled.id });
    assert.equal(aborted, true);
    resolveLate?.({ decision: "allow" });
    await new Promise((r) => setImmediate(r));
    assert.equal(
      server.received.filter((m) => !m.method && m.id === cancelled.id).length,
      0,
    );
  });

  it("isolates throwing notification listeners so later handlers and frames still run", async () => {
    const clientUrl = new URL("../src/index.js", import.meta.url).href;
    const fakeUrl = new URL("./fake-server.js", import.meta.url).href;
    const script = `
      import assert from "node:assert/strict";
      import { Mare } from ${JSON.stringify(clientUrl)};
      import { FakeServer } from ${JSON.stringify(fakeUrl)};
      const caught = [];
      process.on("uncaughtException", (err) => {
        if (err.message === "boom-from-handler") {
          caught.push(err.message);
          return;
        }
        console.error(err);
        process.exit(1);
      });
      try {
        const server = new FakeServer();
        const mare = await Mare.fromTransport(server);
        const secondSeen = [];
        mare.on("event", () => { throw new Error("boom-from-handler"); });
        mare.on("event", (ev) => secondSeen.push(ev.seq));
        server.emitNotification("event", { type: "turn/started", seq: 1, data: { turn_id: "t1" } });
        server.emitNotification("event", { type: "turn/completed", seq: 2, data: { turn_id: "t1" } });
        const list = await mare.call("session.list", {});
        assert.deepEqual(list.data, []);
        await new Promise((r) => setImmediate(r));
        assert.deepEqual(secondSeen, [1, 2]);
        assert.deepEqual(caught, ["boom-from-handler", "boom-from-handler"]);
        await mare.close();
      } catch (err) {
        console.error(err);
        process.exit(1);
      }
    `;
    await execFileAsync(process.execPath, ["--input-type=module", "-e", script]);
  });
});
