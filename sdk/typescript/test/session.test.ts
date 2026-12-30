import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  AbortError,
  BusyError,
  Mare,
  MareRpcError,
  TransportClosedError,
} from "../src/index.js";
import { FakeServer } from "./fake-server.js";

describe("Session, run, and approvals", () => {
  it("runs a text turn and sends request_id with when_busy: 'reject'", async () => {
    const server = new FakeServer();
    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession({ name: "demo" });
    const res = await s.run("hi", { effort: "low" });

    assert.equal(res.status, "completed");
    assert.equal(res.text, "hello from fake");

    const promptReq = server.received.find((m) => m.method === "agent.prompt");
    assert.equal(promptReq?.params?.when_busy, "reject");
    assert.equal(promptReq?.params?.effort, "low");
    assert.equal(typeof promptReq?.params?.request_id, "string");
  });

  it("returns structured and parsed on success, and skips parse on failed turn", async () => {
    let parseCalls = 0;
    let nextWait: Record<string, unknown> = {
      turn_id: "turn-1",
      status: "completed",
      structured: { count: 3 },
      started_at_ms: 1,
      completed_at_ms: 2,
    };

    const server = new FakeServer((req) => {
      if (req.method === "agent.wait") return nextWait;
      return server.defaultHandle(req);
    });
    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();

    const ok = await s.run("count", {
      outputSchema: { type: "object" },
      parse: (v) => {
        parseCalls += 1;
        return (v as { count: number }).count * 2;
      },
    });
    assert.deepEqual(ok.structured, { count: 3 });
    assert.equal(ok.parsed, 6);
    assert.equal(parseCalls, 1);

    nextWait = {
      turn_id: "turn-1",
      status: "failed",
      error_kind: "invalid_output",
      error: { code: "invalid_output", message: "bad schema" },
      started_at_ms: 1,
      completed_at_ms: 2,
    };
    const failed = await s.run("bad", {
      outputSchema: { type: "object" },
      parse: () => {
        parseCalls += 1;
        return 0;
      },
    });
    assert.equal(failed.status, "failed");
    assert.equal(failed.error_kind, "invalid_output");
    assert.equal(failed.parsed, undefined);
    assert.equal(parseCalls, 1);
  });

  it("maps busy to BusyError and attaches requestId to indeterminate errors", async () => {
    let mode: "busy" | "internal" | "disconnect" = "busy";
    const server = new FakeServer((req) => {
      if (req.method === "agent.prompt") {
        if (mode === "busy") {
          throw Object.assign(new Error("session busy"), {
            rpcCode: -32000,
            dataCode: "busy",
          });
        }
        if (mode === "internal") {
          throw Object.assign(new Error("boom"), {
            rpcCode: -32603,
            dataCode: "internal",
          });
        }
        setImmediate(() => server.disconnect("eof"));
        return new Promise(() => {});
      }
      return server.defaultHandle(req);
    });

    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();

    await assert.rejects(
      s.run("first", { requestId: "req-busy" }),
      (err: unknown) => {
        assert.ok(err instanceof BusyError);
        assert.equal(err.retryableBeforeCommit, true);
        return true;
      },
    );

    mode = "internal";
    await assert.rejects(
      s.run("second", { requestId: "req-internal" }),
      (err: unknown) => {
        assert.ok(err instanceof MareRpcError);
        assert.equal(err.retryableBeforeCommit, false);
        assert.equal(err.requestId, "req-internal");
        return true;
      },
    );

    mode = "disconnect";
    await assert.rejects(
      s.run("third", { requestId: "req-eof" }),
      (err: unknown) => {
        assert.ok(err instanceof TransportClosedError);
        assert.equal(err.requestId, "req-eof");
        return true;
      },
    );
  });

  it("attaches requestId on indeterminate session.create failures", async () => {
    const server = new FakeServer((req) => {
      if (req.method === "session.create") {
        throw Object.assign(new Error("persist failed"), {
          rpcCode: -32000,
          dataCode: "persist_failed",
        });
      }
      return server.defaultHandle(req);
    });
    await using mare = await Mare.fromTransport(server);
    await assert.rejects(
      mare.startSession({ requestId: "create-1" }),
      (err: unknown) => {
        assert.ok(err instanceof MareRpcError);
        assert.equal(err.requestId, "create-1");
        return true;
      },
    );
  });

  it("never falls back to creating a session when resumeSession misses", async () => {
    const server = new FakeServer((req) => {
      if (req.method === "session.load") {
        throw Object.assign(new Error("unknown session"), {
          rpcCode: -32000,
          dataCode: "unknown_session",
        });
      }
      return server.defaultHandle(req);
    });
    await using mare = await Mare.fromTransport(server);
    await assert.rejects(mare.resumeSession("missing-id"), MareRpcError);
    assert.equal(server.received.filter((m) => m.method === "session.create").length, 0);
  });

  it("handles AbortSignal before start and during agent.wait", async () => {
    let waitStarted: (() => void) | undefined;
    const waitReady = new Promise<void>((resolve) => {
      waitStarted = resolve;
    });
    const server = new FakeServer((req) => {
      if (req.method === "agent.wait") {
        waitStarted?.();
        return new Promise(() => {});
      }
      return server.defaultHandle(req);
    });

    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();

    const preAborted = new AbortController();
    preAborted.abort();
    await assert.rejects(
      s.run("nope", { signal: preAborted.signal, requestId: "pre-1" }),
      AbortError,
    );
    assert.equal(server.received.filter((m) => m.method === "agent.prompt").length, 0);

    const ac = new AbortController();
    const runPromise = s.run("cancel me", { signal: ac.signal, requestId: "run-cancel" });
    await waitReady;
    ac.abort();

    await assert.rejects(runPromise, AbortError);
    const cancelReq = server.received.find((m) => m.method === "agent.cancel");
    assert.deepEqual(cancelReq?.params, { session_id: s.id, turn_id: "turn-1" });
  });

  it("cancels turn when AbortSignal fires while agent.prompt is still in flight", async () => {
    let promptSeen: (() => void) | undefined;
    const promptInFlight = new Promise<void>((resolve) => {
      promptSeen = resolve;
    });
    let releasePrompt: ((v: unknown) => void) | undefined;

    const server = new FakeServer((req) => {
      if (req.method === "agent.prompt") {
        promptSeen?.();
        return new Promise((resolve) => {
          releasePrompt = resolve;
        });
      }
      return server.defaultHandle(req);
    });

    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();

    const ac = new AbortController();
    const runPromise = s.run("race", { signal: ac.signal, requestId: "race-1" });
    await promptInFlight;
    ac.abort();
    releasePrompt?.({ status: "started", turn_id: "turn-race" });

    await assert.rejects(
      runPromise,
      (err: unknown) => {
        assert.ok(err instanceof AbortError);
        assert.equal(err.requestId, "race-1");
        return true;
      },
    );
    assert.equal(
      server.received.filter((m) => m.method === "$/cancel_request").length,
      0,
    );
    const cancelReq = server.received.find((m) => m.method === "agent.cancel");
    assert.deepEqual(cancelReq?.params, { session_id: s.id, turn_id: "turn-race" });
  });

  it("lets AbortError win if agent.prompt fails after abort, and still cancels late replies after timeout", async () => {
    let releasePrompt: ((v: unknown) => void) | undefined;
    let rejectPrompt: ((e: unknown) => void) | undefined;
    let promptSeen: (() => void) | undefined;
    let waitForPrompt = new Promise<void>((resolve) => {
      promptSeen = resolve;
    });

    const server = new FakeServer((req) => {
      if (req.method === "agent.prompt") {
        promptSeen?.();
        return new Promise((resolve, reject) => {
          releasePrompt = resolve;
          rejectPrompt = reject;
        });
      }
      return server.defaultHandle(req);
    });

    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();

    // 1. Reply is an error after abort -> AbortError wins.
    const ac1 = new AbortController();
    const p1 = s.run("fail-after-abort", { signal: ac1.signal, requestId: "abort-err-1" });
    await waitForPrompt;
    ac1.abort();
    rejectPrompt?.(Object.assign(new Error("late failure"), { rpcCode: -32000, dataCode: "internal" }));
    await assert.rejects(
      p1,
      (err: unknown) => {
        assert.ok(err instanceof AbortError);
        assert.equal(err.requestId, "abort-err-1");
        return true;
      },
    );

    // 2. Reply arrives after the bounded abort wait -> still cancels the turn while open.
    waitForPrompt = new Promise<void>((resolve) => {
      promptSeen = resolve;
    });
    const ac2 = new AbortController();
    const p2 = s.run("late-reply", { signal: ac2.signal, requestId: "abort-late-1" });
    await waitForPrompt;
    ac2.abort();
    await assert.rejects(
      p2,
      (err: unknown) => {
        assert.ok(err instanceof AbortError);
        assert.equal(err.requestId, "abort-late-1");
        return true;
      },
    );
    releasePrompt?.({ status: "started", turn_id: "turn-late" });
    const deadline = Date.now() + 1000;
    while (
      !server.received.some((m) => m.method === "agent.cancel") &&
      Date.now() < deadline
    ) {
      await new Promise((r) => setTimeout(r, 10));
    }
    const cancelReq = server.received.find((m) => m.method === "agent.cancel");
    assert.deepEqual(cancelReq?.params, { session_id: s.id, turn_id: "turn-late" });
  });

  it("routes approvals by session_id, answers concurrently, and flips capabilities when added per session", async () => {
    const server = new FakeServer();
    let seq = 0;
    server.setHandler((req) => {
      if (req.method === "session.create") {
        seq += 1;
        return {
          session_id: `sess-${seq}`,
          session_epoch: `ep-${seq}`,
          cwd: "/tmp",
          loaded: true,
          created_at_ms: seq,
          updated_at_ms: seq,
        };
      }
      return server.defaultHandle(req);
    });

    await using mare = await Mare.fromTransport(server, {
      onApproval: async () => ({ decision: "deny", reason: "client-default" }),
    });

    const s1 = await mare.startSession({
      onApproval: async () => ({ decision: "allow", reason: "s1-override" }),
    });
    const s2 = await mare.startSession();

    const c1 = server.sendCallback("approval.request", {
      session_id: s1.id,
      kind: "tool",
      tool: "bash",
      cwd: "/tmp",
    });
    const c2 = server.sendCallback("approval.request", {
      session_id: s2.id,
      kind: "tool",
      tool: "bash",
      cwd: "/tmp",
    });

    const [r1, r2] = await Promise.all([c1.response, c2.response]);
    assert.deepEqual(r1.result, { decision: "allow", reason: "s1-override" });
    assert.deepEqual(r2.result, { decision: "deny", reason: "client-default" });

    // Without a client-level handler, adding one on startSession calls connection.set_capabilities.
    const server2 = new FakeServer();
    await using mare2 = await Mare.fromTransport(server2);
    assert.equal(
      (server2.lastInitParams?.capabilities as Record<string, boolean>)?.approvals,
      false,
    );
    await mare2.startSession({
      onApproval: async () => ({ decision: "allow" }),
    });
    const setCap = server2.received.find((m) => m.method === "connection.set_capabilities");
    assert.deepEqual(setCap?.params?.capabilities, {
      callbacks: false,
      ui: false,
      approvals: true,
      elicitation: false,
    });
  });

  it("surfaces set_capabilities failure on next run() when session.onApproval cannot enable approvals", async () => {
    const server = new FakeServer((req) => {
      if (req.method === "connection.set_capabilities") {
        throw Object.assign(new Error("cap denied"), {
          rpcCode: -32000,
          dataCode: "denied",
        });
      }
      return server.defaultHandle(req);
    });
    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();
    s.onApproval(async () => ({ decision: "allow" }));

    await assert.rejects(
      s.run("hi"),
      (err: unknown) => {
        assert.ok(err instanceof MareRpcError);
        assert.equal(err.dataCode, "denied");
        return true;
      },
    );
  });
});
