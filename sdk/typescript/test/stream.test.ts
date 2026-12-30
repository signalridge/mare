import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  AbortError,
  Mare,
  MareRpcError,
  TransportClosedError,
  UsageError,
  isLaggedEvent,
  type SessionEvent,
  type TurnEvent,
} from "../src/index.js";
import { FakeServer } from "./fake-server.js";

function ev(
  sessionId: string,
  seq: number,
  type: string,
  data: Record<string, unknown>,
  turnId?: string,
): Record<string, unknown> {
  return {
    type,
    session_id: sessionId,
    session_epoch: "epoch-1",
    seq,
    ...(turnId !== undefined ? { turn_id: turnId } : {}),
    data,
  };
}

describe("TurnHandle streaming, buffering, and routing", () => {
  it("buffers pre-reply events for the new turn and drops other turns' events (rpc.md:281)", async () => {
    // Ported intent from dsh packages/sdk/client/tests/sdk-client.spec.ts:134
    // and Codex sdk/python/tests/test_turn_subscriptions.py:235 (adjusted for rpc.md:281).
    let releasePrompt: ((v: unknown) => void) | undefined;
    const server = new FakeServer((req) => {
      if (req.method === "agent.prompt") {
        return new Promise((resolve) => {
          releasePrompt = resolve;
        });
      }
      if (req.method === "agent.wait") {
        return { turn_id: "t-new", status: "completed", text: "done", started_at_ms: 1 };
      }
      return server.defaultHandle(req);
    });

    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();
    const streamPromise = s.stream("hello");

    await new Promise((r) => setImmediate(r));
    server.emitNotification("event", ev(s.id, 1, "item/delta", { delta: "old" }, "t-old"));
    server.emitNotification("event", ev(s.id, 2, "turn/started", { turn_id: "t-new", trigger: "prompt" }, "t-new"));
    server.emitNotification("event", ev(s.id, 3, "item/delta", { delta: "early" }, "t-new"));
    server.emitNotification("event", ev(s.id, 4, "turn/completed", { turn_id: "t-new", status: "completed" }, "t-new"));

    releasePrompt?.({ status: "started", turn_id: "t-new" });
    const handle = await streamPromise;

    assert.equal(handle.turnId, "t-new");
    assert.equal(handle.complete, true);
    assert.equal(handle.ended, true);

    const seen: TurnEvent[] = [];
    for await (const item of handle) {
      seen.push(item);
    }
    assert.deepEqual(
      seen.map((e) => e.type),
      ["turn/started", "item/delta", "turn/completed"],
    );
    const result = await handle.wait();
    assert.equal(result.status, "completed");
    assert.equal(result.text, "done");
  });

  it("clears pre-reply buffer when agent.prompt is refused", async () => {
    let callCount = 0;
    let releaseSecond: ((v: unknown) => void) | undefined;
    const server = new FakeServer((req) => {
      if (req.method === "agent.prompt") {
        callCount += 1;
        if (callCount === 1) {
          server.emitNotification("event", ev("sess-1", 1, "turn/started", { turn_id: "t-1", trigger: "prompt" }, "t-1"));
          throw Object.assign(new Error("rejected"), { rpcCode: -32000, dataCode: "agent.rejected" });
        }
        return new Promise((resolve) => {
          releaseSecond = resolve;
        });
      }
      return server.defaultHandle(req);
    });

    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();
    await assert.rejects(s.stream("bad"), MareRpcError);

    const secondPromise = s.stream("good");
    await new Promise((r) => setImmediate(r));
    server.emitNotification("event", ev(s.id, 2, "turn/completed", { turn_id: "t-1", status: "completed" }, "t-1"));
    releaseSecond?.({ status: "started", turn_id: "t-1" });
    const handle = await secondPromise;
    const seen: TurnEvent[] = [];
    for await (const item of handle) {
      seen.push(item);
    }
    assert.deepEqual(seen.map((e) => e.type), ["turn/completed"]);
  });

  it("delivers UnknownEvent unchanged without filtering", async () => {
    const server = new FakeServer();
    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();
    const handle = await s.stream("go");

    const allEvents: SessionEvent[] = [];
    const subDone = (async () => {
      for await (const item of s.events()) {
        allEvents.push(item);
        if (item.type === "turn/completed") break;
      }
    })();

    server.emitNotification("event", ev(s.id, 1, "future/plugin-event", { ok: 1 }, "turn-1"));
    server.emitNotification("event", ev(s.id, 2, "turn/completed", { turn_id: "turn-1", status: "completed" }, "turn-1"));

    const turnEvents: TurnEvent[] = [];
    for await (const item of handle) {
      turnEvents.push(item);
    }
    await subDone;

    assert.equal(turnEvents[0]?.type, "future/plugin-event");
    assert.deepEqual((turnEvents[0] as { data?: unknown }).data, { ok: 1 });
    assert.equal(allEvents[0]?.type, "future/plugin-event");
  });

  it("bounds slow readers, emits merged lagged marker, sets complete=false, and keeps turn/completed", async () => {
    const server = new FakeServer();
    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();
    const handle = await s.stream("flood", { maxBuffer: 3 });

    for (let i = 1; i <= 10; i += 1) {
      server.emitNotification("event", ev(s.id, i, "item/delta", { delta: String(i) }, "turn-1"));
    }
    server.emitNotification("event", ev(s.id, 11, "turn/completed", { turn_id: "turn-1", status: "completed" }, "turn-1"));

    assert.equal(handle.complete, false);
    const seen: TurnEvent[] = [];
    for await (const item of handle) {
      seen.push(item);
    }

    assert.ok(seen[0] && isLaggedEvent(seen[0]));
    assert.equal(seen[0].from_seq, 1);
    assert.equal(seen[0].to_seq, 7);
    assert.deepEqual(
      seen.slice(1, -1).map((e) => (e as { seq?: number }).seq),
      [8, 9, 10],
    );
    assert.equal(seen[seen.length - 1]?.type, "turn/completed");
  });

  it("routes server lagged to handles and snapshot only to Session.events()", async () => {
    const server = new FakeServer();
    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();
    const handle = await s.stream("watch");

    const sessionSeen: SessionEvent[] = [];
    const sessLoop = (async () => {
      for await (const item of s.events()) {
        sessionSeen.push(item);
        if (item.type === "turn/completed") break;
      }
    })();

    server.emitNotification("snapshot", {
      session_id: s.id,
      session_epoch: "epoch-1",
      seq: 5,
      baseline_id: "b-1",
    });
    server.emitNotification("lagged", {
      session_id: s.id,
      session_epoch: "epoch-1",
      from_seq: 6,
      to_seq: 20,
    });
    server.emitNotification("event", ev(s.id, 21, "turn/completed", { turn_id: "turn-1", status: "completed" }, "turn-1"));

    const turnSeen: TurnEvent[] = [];
    for await (const item of handle) {
      turnSeen.push(item);
    }
    await sessLoop;

    assert.equal(handle.complete, false);
    assert.deepEqual(turnSeen.map((e) => e.type), ["lagged", "turn/completed"]);
    assert.deepEqual(sessionSeen.map((e) => e.type), ["snapshot", "lagged", "turn/completed"]);
  });

  it("supports late join on running, ended, and missing turns", async () => {
    // Ported intent from Codex sdk/python/tests/test_turn_subscriptions.py:74.
    let mode: "running" | "ended" | "missing" = "running";
    const server = new FakeServer((req) => {
      if (req.method === "agent.wait") {
        if (mode === "running") {
          return { turn_id: req.params?.turn_id, status: "running", timed_out: true, started_at_ms: 1 };
        }
        if (mode === "ended") {
          return { turn_id: req.params?.turn_id, status: "completed", text: "finished", started_at_ms: 1 };
        }
        throw Object.assign(new Error(`unknown turn_id: ${req.params?.turn_id}`), {
          rpcCode: -32602,
          dataCode: "invalid_arguments",
        });
      }
      return server.defaultHandle(req);
    });

    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();

    // 1. Running turn: receives future events only, complete=false.
    server.emitNotification("event", ev(s.id, 1, "item/delta", { delta: "before" }, "t-run"));
    const running = s.turn("t-run");
    assert.equal(running.complete, false);
    const runPromise = (async () => {
      const out: TurnEvent[] = [];
      for await (const item of running) out.push(item);
      return out;
    })();
    server.emitNotification("event", ev(s.id, 2, "item/delta", { delta: "after" }, "t-run"));
    server.emitNotification("event", ev(s.id, 3, "turn/completed", { turn_id: "t-run", status: "completed" }, "t-run"));
    const runEvents = await runPromise;
    assert.deepEqual(
      runEvents.map((e) => (e as { seq?: number }).seq),
      [2, 3],
    );

    // 2. Ended turn: iterator finishes immediately without hanging; wait() returns result.
    mode = "ended";
    const ended = s.turn("t-done");
    const endedEvents: TurnEvent[] = [];
    for await (const item of ended) endedEvents.push(item);
    assert.equal(endedEvents.length, 0);
    assert.equal((await ended.wait()).text, "finished");

    // 3. Missing turn: iterator throws MareRpcError instead of hanging.
    mode = "missing";
    const missing = s.turn("t-missing");
    await assert.rejects(async () => {
      for await (const item of missing) {
        void item;
      }
    }, MareRpcError);
    await assert.rejects(missing.wait(), MareRpcError);
  });

  it("follows a queued prompt to its real turn (including pre-reply queued turn/started)", async () => {
    let releasePrompt: ((v: unknown) => void) | undefined;
    const server = new FakeServer((req) => {
      if (req.method === "agent.prompt") {
        return new Promise((resolve) => {
          releasePrompt = resolve;
        });
      }
      if (req.method === "agent.wait") {
        return { turn_id: req.params?.turn_id, status: "completed", text: "from-queued", started_at_ms: 1 };
      }
      return server.defaultHandle(req);
    });

    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();
    const handlePromise = s.stream("queued msg", { whenBusy: "queue" });
    await new Promise((r) => setImmediate(r));

    // turn/started arrives BEFORE prompt reply
    server.emitNotification("event", ev(s.id, 1, "turn/started", { turn_id: "t-q", trigger: "queued" }, "t-q"));
    releasePrompt?.({ status: "queued", input_id: "in-q1" });

    const handle = await handlePromise;
    assert.equal(handle.status, "queued");
    assert.equal(handle.turnId, undefined);
    assert.equal(handle.inputId, "in-q1");
    await assert.rejects(handle.steer("too early"), UsageError);

    const waitPromise = handle.wait();
    const iterPromise = (async () => {
      const out: TurnEvent[] = [];
      for await (const item of handle) out.push(item);
      return out;
    })();

    server.emitNotification("event", ev(s.id, 2, "queue/changed", { items: [], action: "consumed" }));
    server.emitNotification(
      "event",
      ev(s.id, 3, "item/started", { item_id: "u1", item: { type: "user_message", message: { input_id: "in-q1" } } }, "t-q"),
    );
    server.emitNotification("event", ev(s.id, 4, "item/delta", { delta: "hi" }, "t-q"));
    server.emitNotification("event", ev(s.id, 5, "turn/completed", { turn_id: "t-q", status: "completed" }, "t-q"));

    const [seen, waited] = await Promise.all([iterPromise, waitPromise]);
    assert.equal(handle.turnId, "t-q");
    assert.deepEqual(seen.map((e) => e.type), ["turn/started", "item/started", "item/delta", "turn/completed"]);
    assert.equal(waited.text, "from-queued");
  });

  it("ends a queued handle cleanly if removed from queue or cancelled before starting", async () => {
    const server = new FakeServer((req) => {
      if (req.method === "agent.prompt") {
        return { status: "queued", input_id: "in-rm" };
      }
      return server.defaultHandle(req);
    });
    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();
    const h1 = await s.stream("will-be-removed");
    const w1 = h1.wait();
    const i1 = (async () => {
      for await (const item of h1) void item;
    })();

    server.emitNotification("event", ev(s.id, 1, "queue/changed", { items: [], action: "cleared" }));
    await assert.rejects(w1, AbortError);
    await assert.rejects(i1, AbortError);

    const h2 = await s.stream("will-be-cancelled");
    const w2 = h2.wait();
    await h2.cancel();
    assert.equal(server.received.some((m) => m.method === "agent.delete_queued"), true);
    await assert.rejects(w2, AbortError);
  });

  it("fails active iterators and waiters on disconnect without unhandled rejections, and early break does not cancel", async () => {
    let unhandled: unknown = undefined;
    const onUnhandled = (err: unknown): void => {
      unhandled = err;
    };
    process.on("unhandledRejection", onUnhandled);
    try {
      const server = new FakeServer();
      const mare = await Mare.fromTransport(server);
      const s = await mare.startSession();

      // Early break leaves turn uncancelled and detaches cleanly.
      const hEarly = await s.stream("early-break");
      server.emitNotification("event", ev(s.id, 1, "item/delta", { delta: "one" }, "turn-1"));
      for await (const item of hEarly) {
        assert.equal(item.type, "item/delta");
        break;
      }
      assert.equal(server.received.filter((m) => m.method === "agent.cancel").length, 0);

      // Active iterator and unawaited handle on disconnect.
      const hActive = await s.stream("will-drop");
      const hIdle = await s.stream("never-iterated");
      void hIdle;
      const iterPromise = (async () => {
        for await (const item of hActive) void item;
      })();
      const waitPromise = hActive.wait();

      server.disconnect("boom");
      await assert.rejects(iterPromise, TransportClosedError);
      await assert.rejects(waitPromise, TransportClosedError);
      await new Promise((r) => setImmediate(r));
      assert.equal(unhandled, undefined);
      await mare.close();
    } finally {
      process.off("unhandledRejection", onUnhandled);
    }
  });
});
