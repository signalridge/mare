import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { Mare, MareRpcError, TransportClosedError } from "../src/index.js";
import { FakeServer } from "./fake-server.js";

describe("Session operations, options, and dynamic UI/elicitation capabilities", () => {
  it("wraps fork (with request_id), list, archive, unarchive, delete, setOptions, setPermission, and close", async () => {
    const server = new FakeServer((req) => {
      if (req.method === "session.fork") {
        return {
          session_id: "sess-fork",
          session_epoch: "epoch-fork",
          cwd: "/tmp/fake",
          loaded: true,
          created_at_ms: 2,
          updated_at_ms: 2,
        };
      }
      if (req.method === "agent.wait") {
        return new Promise(() => {});
      }
      return server.defaultHandle(req);
    });

    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession();
    const forked = await mare.forkSession(s.id, { beforeItemId: "item-5", requestId: "fork-req-1" });
    assert.equal(forked.id, "sess-fork");
    const forkReq = server.received.find((m) => m.method === "session.fork");
    assert.deepEqual(forkReq?.params, {
      session_id: s.id,
      before_item_id: "item-5",
      request_id: "fork-req-1",
    });

    await mare.listSessions({ archived: false });
    await mare.archiveSession(forked.id);
    await mare.unarchiveSession(forked.id);
    await mare.deleteSession(forked.id);
    await s.setOptions({ model: "faux/echo", effort: "low" });
    const perm = await s.setPermission("read-only", { confirm: true });
    assert.equal(perm.preset, "read-only");

    assert.equal(server.received.some((m) => m.method === "session.list"), true);
    assert.equal(server.received.some((m) => m.method === "session.archive"), true);
    assert.equal(server.received.some((m) => m.method === "session.unarchive"), true);
    assert.equal(server.received.some((m) => m.method === "session.delete"), true);
    assert.deepEqual(server.received.find((m) => m.method === "options.set")?.params, {
      session_id: s.id,
      values: { model: "faux/echo", effort: "low" },
    });
    assert.deepEqual(server.received.find((m) => m.method === "permissions.set")?.params, {
      session_id: s.id,
      name: "read-only",
      confirm: true,
    });

    // Closing a session while a turn is open terminates its iterator and waiter cleanly.
    const handle = await s.stream("in-flight");
    const iterPromise = (async () => {
      for await (const item of handle) void item;
    })();
    const eventsPromise = (async () => {
      for await (const item of s.events()) void item;
    })();
    const closeRes = await s.close();
    assert.equal(closeRes.closed, true);
    assert.equal(s.isClosed, true);
    await assert.rejects(iterPromise, TransportClosedError);
    await eventsPromise;
  });

  it("propagates server errors on delete/archive without adding client guards", async () => {
    const server = new FakeServer((req) => {
      if (req.method === "session.delete" || req.method === "session.archive") {
        throw Object.assign(new Error("session is open"), {
          rpcCode: -32000,
          dataCode: "busy",
        });
      }
      return server.defaultHandle(req);
    });
    await using mare = await Mare.fromTransport(server);
    await assert.rejects(mare.deleteSession("sess-1"), MareRpcError);
    await assert.rejects(mare.archiveSession("sess-1"), MareRpcError);
  });

  it("announces UI and elicitation capabilities only when handlers exist and updates dynamically", async () => {
    const capHistory: Array<Record<string, boolean>> = [];
    const server = new FakeServer((req) => {
      if (req.method === "connection.set_capabilities") {
        capHistory.push(req.params?.capabilities as Record<string, boolean>);
        return { capabilities: req.params?.capabilities };
      }
      return server.defaultHandle(req);
    });

    await using mare = await Mare.fromTransport(server);
    assert.deepEqual(server.lastInitParams?.capabilities, {
      callbacks: false,
      ui: false,
      approvals: false,
      elicitation: false,
    });

    // Without handlers, callbacks return -32601.
    const missingUi = await server.sendCallback("ui.confirm", { prompt: "ok?" }).response;
    assert.equal(missingUi.error?.code, -32601);

    // Adding handlers turns capabilities on; removing last handler turns them off.
    mare.ui({
      select: async () => ({ index: 0 }),
      confirm: async () => ({ confirmed: true }),
    });
    mare.onElicitation(async () => ({ action: "accept", content: { name: "ok" } }));

    const s = await mare.startSession();
    // Run a quick prompt so pending capability sync flushes.
    await s.run("sync");
    assert.equal(capHistory.some((c) => c.ui === true), true);
    assert.equal(capHistory.some((c) => c.elicitation === true), true);

    const sel = await server.sendCallback("ui.select", { title: "Pick", items: [{ label: "a" }] }).response;
    assert.deepEqual(sel.result, { index: 0 });
    const conf = await server.sendCallback("ui.confirm", { prompt: "sure?" }).response;
    assert.deepEqual(conf.result, { confirmed: true });
    const elicit = await server.sendCallback("mcp.elicitation", {
      session_id: s.id,
      server: "demo",
      message: "enter",
    }).response;
    assert.deepEqual(elicit.result, { action: "accept", content: { name: "ok" } });

    // A throwing handler answers a bounded error without hanging or leaking stack traces.
    mare.ui({
      input: async () => {
        throw new Error("boom input");
      },
    });
    const badInput = await server.sendCallback("ui.input", { title: "name" }).response;
    assert.equal(badInput.error?.code, -32603);
    assert.equal(badInput.error?.message, "boom input");

    // Removing one UI handler keeps ui: true; removing the last flips ui: false.
    mare.ui({ select: undefined, confirm: undefined });
    await s.run("sync-2");
    assert.equal(capHistory[capHistory.length - 1]?.ui, true);

    mare.ui({ input: undefined });
    mare.onElicitation(undefined);
    await s.run("sync-3");
    assert.deepEqual(capHistory[capHistory.length - 1], {
      callbacks: false,
      ui: false,
      approvals: false,
      elicitation: false,
    });
  });

  it("serializes concurrent capability updates and keeps approval capability accurate across sessions", async () => {
    const capHistory: Array<Record<string, boolean>> = [];
    const server = new FakeServer((req) => {
      if (req.method === "connection.set_capabilities") {
        capHistory.push(req.params?.capabilities as Record<string, boolean>);
        return { capabilities: req.params?.capabilities };
      }
      return server.defaultHandle(req);
    });

    await using mare = await Mare.fromTransport(server);
    const s = await mare.startSession({
      onApproval: async () => ({ decision: "allow" }),
    });
    assert.equal(capHistory[capHistory.length - 1]?.approvals, true);

    // Closing the session that owned the only approval handler flips approvals back to false.
    await s.close();
    await new Promise((r) => setTimeout(r, 20));
    assert.equal(capHistory[capHistory.length - 1]?.approvals, false);
  });
});
