import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  AbortError,
  Mare,
  MareError,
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

  it("ends via agent.wait when lagged swallows turn/completed", { timeout: 2000 }, async () => {
    const server = new FakeServer((req) => {
      if (req.method === "agent.wait") {
        return { turn_id: req.params?.turn_id, status: "completed", text: "done", started_at_ms: 1 };
      }
      return server.defaultHandle(req);
    });
    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();
    const h = await s.stream("gap");
    server.emitNotification("event", ev(s.id, 1, "item/delta", { delta: "hi" }, "turn-1"));
    server.emitNotification("lagged", { session_id: s.id, session_epoch: "epoch-1", from_seq: 2, to_seq: 20 });

    const seen: TurnEvent[] = [];
    for await (const item of h) seen.push(item);
    assert.deepEqual(seen.map((e) => e.type), ["item/delta", "lagged"]);
    assert.equal(h.complete, false);
    assert.ok(server.received.some((m) => m.method === "agent.wait"));
  });

  it("recovers or fails cleanly when lagged swallows a queued prompt start", { timeout: 2000 }, async () => {
    let messages: Array<Record<string, unknown>> = [];
    let queue: Array<Record<string, unknown>> = [];
    let nextInputId = "q-found";
    const server = new FakeServer((req) => {
      if (req.method === "agent.prompt") {
        return { status: "queued", input_id: nextInputId };
      }
      if (req.method === "agent.list_messages") {
        return { data: messages };
      }
      if (req.method === "agent.list_queue") {
        return { data: queue };
      }
      if (req.method === "agent.wait") {
        return { turn_id: req.params?.turn_id, status: "completed", text: "recovered", started_at_ms: 1 };
      }
      return server.defaultHandle(req);
    });

    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();

    // 1. Found in agent.list_messages -> binds to turn_id and settles via agent.wait.
    messages = [{ role: "user", input_id: "q-found", turn_id: "t-rec" }];
    const hFound = await s.stream("first-q");
    server.emitNotification("lagged", { session_id: s.id, session_epoch: "epoch-1", from_seq: 1, to_seq: 10 });
    const foundEvents: TurnEvent[] = [];
    for await (const item of hFound) foundEvents.push(item);
    assert.deepEqual(foundEvents.map((e) => e.type), ["lagged"]);
    assert.equal(hFound.turnId, "t-rec");
    assert.equal((await hFound.wait()).text, "recovered");

    // 2. Still in agent.list_queue -> keeps waiting until item/started arrives.
    nextInputId = "q-still";
    messages = [];
    queue = [{ input_id: "q-still", lane: "follow_up", text: "wait" }];
    const hStill = await s.stream("second-q");
    server.emitNotification("lagged", { session_id: s.id, session_epoch: "epoch-1", from_seq: 11, to_seq: 12 });
    const stillIter = (async () => {
      const out: TurnEvent[] = [];
      for await (const item of hStill) out.push(item);
      return out;
    })();
    await new Promise((r) => setTimeout(r, 20));
    server.emitNotification(
      "event",
      ev(s.id, 13, "item/started", { item: { message: { input_id: "q-still" } } }, "t-still"),
    );
    server.emitNotification("event", ev(s.id, 14, "turn/completed", { turn_id: "t-still", status: "completed" }, "t-still"));
    const stillEvents = await stillIter;
    assert.equal(hStill.turnId, "t-still");
    assert.equal(stillEvents[0]?.type, "lagged");
    assert.equal(stillEvents[stillEvents.length - 1]?.type, "turn/completed");

    // 3. Absent from both -> fails with MareError instead of hanging.
    nextInputId = "q-lost";
    messages = [];
    queue = [];
    const hLost = await s.stream("third-q");
    const wLost = hLost.wait();
    server.emitNotification("lagged", { session_id: s.id, session_epoch: "epoch-1", from_seq: 15, to_seq: 30 });
    await assert.rejects(async () => {
      for await (const item of hLost) void item;
    }, MareError);
    await assert.rejects(wLost, MareError);
  });

  it("handles events filters that exclude turn/completed or queued-start events", { timeout: 2000 }, async () => {
    let promptReply: Record<string, unknown> = { status: "started", turn_id: "t-filt" };
    const server = new FakeServer((req) => {
      if (req.method === "agent.prompt") return promptReply;
      if (req.method === "agent.wait") {
        return { turn_id: req.params?.turn_id, status: "completed", text: "ok", started_at_ms: 1 };
      }
      return server.defaultHandle(req);
    });

    await using mare = await Mare.fromTransport(server, {
      events: { include: ["item/delta"] },
    });
    const s = await mare.startSession();
    const h = await s.stream("filtered");
    server.emitNotification("event", ev(s.id, 1, "item/delta", { delta: "chunk" }, "t-filt"));
    const seen: TurnEvent[] = [];
    for await (const item of h) seen.push(item);
    assert.deepEqual(seen.map((e) => e.type), ["item/delta"]);

    promptReply = { status: "queued", input_id: "q-unobservable" };
    await assert.rejects(s.stream("queued-under-filter"), UsageError);
  });

  it("preserves turn/started for queued A when prompt B is pending or answered in between", { timeout: 2000 }, async () => {
    let seq = 0;
    const promptQueue: Array<(v: unknown) => void> = [];
    const server = new FakeServer((req) => {
      if (req.method === "agent.prompt") {
        return new Promise((resolve) => {
          promptQueue.push(resolve);
        });
      }
      return server.defaultHandle(req);
    });

    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();

    const pA = s.stream("A");
    await new Promise((r) => setImmediate(r));
    promptQueue.shift()?.({ status: "queued", input_id: "A" });
    const hA = await pA;

    const pB = s.stream("B");
    await new Promise((r) => setImmediate(r));
    server.emitNotification("event", ev(s.id, ++seq, "turn/started", { turn_id: "tA", trigger: "queued" }, "tA"));
    promptQueue.shift()?.({ status: "started", turn_id: "tB" });
    await pB;

    server.emitNotification(
      "event",
      ev(s.id, ++seq, "item/started", { item: { message: { input_id: "A" } } }, "tA"),
    );
    server.emitNotification("event", ev(s.id, ++seq, "turn/completed", { turn_id: "tA", status: "completed" }, "tA"));

    const seen: TurnEvent[] = [];
    for await (const item of hA) seen.push(item);
    assert.deepEqual(
      seen.map((e) => `${e.type}#${(e as { seq?: number }).seq}`),
      ["turn/started#1", "item/started#2", "turn/completed#3"],
    );
    assert.equal(hA.complete, true);
  });

  it("does not duplicate turn/started when B and C are pending together", { timeout: 2000 }, async () => {
    let seq = 0;
    const promptQueue: Array<(v: unknown) => void> = [];
    const server = new FakeServer((req) => {
      if (req.method === "agent.prompt") {
        return new Promise((resolve) => {
          promptQueue.push(resolve);
        });
      }
      return server.defaultHandle(req);
    });

    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();

    const pB = s.stream("B");
    const pC = s.stream("C");
    await new Promise((r) => setImmediate(r));
    server.emitNotification("event", ev(s.id, ++seq, "turn/started", { turn_id: "tB", trigger: "queued" }, "tB"));
    promptQueue.shift()?.({ status: "queued", input_id: "B" });
    const hB = await pB;
    promptQueue.shift()?.({ status: "queued", input_id: "C" });
    await pC;

    server.emitNotification(
      "event",
      ev(s.id, ++seq, "item/started", { item: { message: { input_id: "B" } } }, "tB"),
    );
    server.emitNotification("event", ev(s.id, ++seq, "turn/completed", { turn_id: "tB", status: "completed" }, "tB"));

    const seen: TurnEvent[] = [];
    for await (const item of hB) seen.push(item);
    assert.deepEqual(
      seen.map((e) => `${e.type}#${(e as { seq?: number }).seq}`),
      ["turn/started#1", "item/started#2", "turn/completed#3"],
    );
  });

  it("drains unread buffered events before throwing TransportClosedError on disconnect", { timeout: 2000 }, async () => {
    const server = new FakeServer();
    const mare = await Mare.fromTransport(server);
    const s = await mare.startSession();
    const h = await s.stream("drain-before-error");

    server.emitNotification("event", ev(s.id, 1, "item/delta", { delta: "one" }, "turn-1"));
    server.emitNotification("event", ev(s.id, 2, "item/delta", { delta: "two" }, "turn-1"));
    server.disconnect("closed");

    const seen: string[] = [];
    await assert.rejects(async () => {
      for await (const item of h) seen.push(item.type);
    }, TransportClosedError);
    assert.deepEqual(seen, ["item/delta", "item/delta"]);
    await mare.close();
  });

  it("throws UsageError on a second for-await over the same TurnHandle", { timeout: 2000 }, async () => {
    const server = new FakeServer();
    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();
    const h = await s.stream("single-reader");
    server.emitNotification("event", ev(s.id, 1, "turn/completed", { turn_id: "turn-1", status: "completed" }, "turn-1"));

    for await (const item of h) void item;
    await assert.rejects(
      async () => {
        for await (const item of h) void item;
      },
      (err: unknown) =>
        err instanceof UsageError &&
        err.message.includes("session.events()") &&
        err.message.includes("session.turn(id)"),
    );
  });

  it("finishes session.events() and rejects session.turn(id) immediately after close", { timeout: 2000 }, async () => {
    const server = new FakeServer();
    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();
    await s.close();

    const seen: SessionEvent[] = [];
    for await (const item of s.events()) seen.push(item);
    assert.equal(seen.length, 0);

    const closedTurn = s.turn("after-session-close");
    await assert.rejects(async () => {
      for await (const item of closedTurn) void item;
    }, TransportClosedError);
    await assert.rejects(closedTurn.wait(), TransportClosedError);

    const server2 = new FakeServer();
    const mare2 = await Mare.fromTransport(server2);
    const s2 = await mare2.startSession();
    await mare2.close();

    await assert.rejects(async () => {
      for await (const item of s2.events()) void item;
    }, TransportClosedError);
    const closedTurn2 = s2.turn("after-client-close");
    await assert.rejects(async () => {
      for await (const item of closedTurn2) void item;
    }, TransportClosedError);
    await assert.rejects(closedTurn2.wait(), TransportClosedError);
  });
});
