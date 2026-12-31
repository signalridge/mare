import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  DEFAULT_MAX_PROGRESS_UPDATES,
  Mare,
  MareRpcError,
  UsageError,
  shapeHookAnswer,
  stop,
} from "../src/index.js";
import { FakeServer, type JsonRpcIncoming } from "./fake-server.js";

function createToolHookServer(): {
  server: FakeServer;
  capsHistory: Record<string, boolean>[];
  releasedIds: string[];
  updates: Record<string, unknown>[];
} {
  let nextReg = 1;
  const capsHistory: Record<string, boolean>[] = [];
  const releasedIds: string[] = [];
  const updates: Record<string, unknown>[] = [];
  const server = new FakeServer((req, srv) => {
    if (req.method === "initialize") {
      srv.methods = [
        ...srv.methods,
        "tools.register",
        "hooks.subscribe",
        "registrations.release",
      ];
      return srv.defaultHandle(req);
    }
    if (req.method === "connection.set_capabilities") {
      capsHistory.push(req.params?.capabilities as Record<string, boolean>);
      return srv.defaultHandle(req);
    }
    if (req.method === "tools.register" || req.method === "hooks.subscribe") {
      return { registration_id: `reg-${nextReg++}` };
    }
    if (req.method === "registrations.release") {
      releasedIds.push(String(req.params?.registration_id));
      return {};
    }
    return srv.defaultHandle(req);
  });
  const origSend = server.send.bind(server);
  server.send = (line: string) => {
    const parsed = JSON.parse(line) as JsonRpcIncoming;
    if (parsed.method === "callback.update" && parsed.params) {
      updates.push(parsed.params);
    }
    origSend(line);
  };
  return { server, capsHistory, releasedIds, updates };
}

describe("shapeHookAnswer", () => {
  it("shapes replies from runtime mode and restricts stop() to waterfall", () => {
    assert.equal(shapeHookAnswer("x/emit", "emit", "ignored"), null);
    assert.equal(shapeHookAnswer("x/emit", "emit", undefined), null);
    assert.throws(() => shapeHookAnswer("x/emit", "emit", stop("no")), UsageError);

    assert.deepEqual(shapeHookAnswer("x/serial", "serial", undefined), {});
    assert.deepEqual(shapeHookAnswer("x/serial", "serial", { ok: true }), {
      value: { ok: true },
    });
    assert.throws(() => shapeHookAnswer("x/serial", "serial", stop("no")), UsageError);

    assert.deepEqual(shapeHookAnswer("x/par", "parallel", undefined), {});
    assert.deepEqual(shapeHookAnswer("x/par", "parallel", 42), { value: 42 });
    assert.throws(() => shapeHookAnswer("x/par", "parallel", stop("no")), UsageError);

    assert.deepEqual(shapeHookAnswer("tool/before", "policy", undefined), {});
    assert.deepEqual(
      shapeHookAnswer("tool/before", "policy", { decision: "deny", reason: "no" }),
      { value: { decision: "deny", reason: "no" } },
    );
    assert.throws(() => shapeHookAnswer("tool/before", "policy", stop({ decision: "allow" })), UsageError);

    assert.deepEqual(shapeHookAnswer("x/wf", "waterfall", undefined), { next: true });
    assert.deepEqual(shapeHookAnswer("x/wf", "waterfall", { a: 1 }), {
      next: true,
      value: { a: 1 },
    });
    assert.deepEqual(shapeHookAnswer("x/wf", "waterfall", stop({ done: true })), {
      value: { done: true },
    });
    assert.throws(() => shapeHookAnswer("x/wf", "waterfall", stop(null)), UsageError);
    assert.throws(() => shapeHookAnswer("x/wf", "waterfall", stop(undefined)), UsageError);

    assert.throws(
      () => shapeHookAnswer("x/weird", "mystery", "v"),
      (err: unknown) => err instanceof UsageError && err.message.includes("mystery"),
    );
    assert.throws(
      () => shapeHookAnswer("x/bail", "bail", "v"),
      (err: unknown) => err instanceof UsageError && err.message.includes("bail"),
    );
  });
});

describe("host tools", () => {
  it("normalizes text, blocks, and arbitrary values and tracks callback capability", async () => {
    const { server, capsHistory, releasedIds } = createToolHookServer();
    await using mare = await Mare.fromTransport(server);

    const modes = ["text", "blocks", "value", "undef"] as const;
    let idx = 0;
    const reg = await mare.tool({
      name: "demo_tool",
      description: "Demo",
      sideEffect: "read",
      parameters: { type: "object" },
      async execute() {
        const mode = modes[idx++];
        if (mode === "text") return "hello";
        if (mode === "blocks") return [{ type: "text", text: "block-1" }];
        if (mode === "value") return { answer: 7 };
        return undefined;
      },
    });

    assert.deepEqual(capsHistory[0]?.callbacks, true);

    const invoke = () =>
      server.sendCallback("callback.call", {
        registration_id: reg.id,
        callback: "execute",
        arguments: { args: {}, ctx: { tool_call_id: "tc-1" } },
      }).response;

    assert.equal((await invoke()).result, "hello");
    assert.deepEqual((await invoke()).result, {
      content: [{ type: "text", text: "block-1" }],
    });
    assert.deepEqual((await invoke()).result, {
      content: JSON.stringify({ answer: 7 }),
    });
    assert.deepEqual((await invoke()).result, { content: "" });

    await reg.release();
    await reg.release();
    assert.deepEqual(releasedIds, [reg.id]);
    assert.equal(capsHistory.at(-1)?.callbacks, false);
  });

  it("bounds thrown errors without stack traces and enforces progress limits and post-end ignore", async () => {
    const { server, updates } = createToolHookServer();
    await using mare = await Mare.fromTransport(server);

    let capturedProgress: ((p: unknown) => void) | undefined;
    const reg = await mare.tool({
      name: "noisy_tool",
      description: "Noisy",
      parameters: { type: "object" },
      maxProgressUpdates: 3,
      async execute(_args, ctx) {
        capturedProgress = ctx.progress;
        for (let i = 0; i < 10; i += 1) {
          ctx.progress({ output: `step-${i}` });
        }
        return "done";
      },
    });

    const okRes = await server.sendCallback("callback.call", {
      registration_id: reg.id,
      callback: "execute",
      arguments: { args: {} },
    }).response;
    assert.equal(okRes.result, "done");
    assert.equal(updates.length, 3);

    // Calling progress after settlement must be ignored.
    capturedProgress?.({ output: "late" });
    assert.equal(updates.length, 3);
    assert.equal(DEFAULT_MAX_PROGRESS_UPDATES, 1024);

    const errReg = await mare.tool({
      name: "boom_tool",
      description: "Boom",
      parameters: { type: "object" },
      async execute() {
        const err = new Error(`boom-${"x".repeat(900)}`);
        err.stack = "Error: secret-stack-line\n    at secret.ts:1:1";
        throw err;
      },
    });
    const errRes = await server.sendCallback("callback.call", {
      registration_id: errReg.id,
      callback: "execute",
      arguments: { args: {} },
    }).response;
    const payload = errRes.result as { content: string; is_error: boolean };
    assert.equal(payload.is_error, true);
    assert.ok(payload.content.length <= 512);
    assert.ok(!payload.content.includes("secret-stack-line"));
  });

  it("aborts an in-flight call on release(), timeout, and $/cancel_request with no unhandled rejection", async () => {
    const { server } = createToolHookServer();
    await using mare = await Mare.fromTransport(server);

    const unhandled: unknown[] = [];
    const onUnhandled = (err: unknown) => unhandled.push(err);
    process.on("unhandledRejection", onUnhandled);
    try {
      let abortedOnRelease = false;
      let lateProgress: ((p: unknown) => void) | undefined;
      let resolveHung!: (v: string) => void;
      const relReg = await mare.tool({
        name: "hung_release",
        description: "Hung",
        parameters: { type: "object" },
        execute(_args, ctx) {
          lateProgress = ctx.progress;
          ctx.signal.addEventListener("abort", () => {
            abortedOnRelease = true;
          });
          return new Promise<string>((resolve) => {
            resolveHung = resolve;
          });
        },
      });
      const call1 = server.sendCallback("callback.call", {
        registration_id: relReg.id,
        callback: "execute",
        arguments: { args: {} },
      });
      await Promise.resolve();
      const [releaseOutcome, call1Res] = await Promise.all([
        relReg.release(),
        call1.response,
      ]);
      assert.equal(releaseOutcome, undefined);
      assert.equal(abortedOnRelease, true);
      assert.deepEqual(call1Res.result, { content: "tool call cancelled", is_error: true });
      lateProgress?.({ output: "after-release" });
      resolveHung("too late");

      let rejectTimedOut!: (err: Error) => void;
      const toReg = await mare.tool({
        name: "hung_timeout",
        description: "Timeout",
        timeoutMs: 25,
        parameters: { type: "object" },
        execute() {
          return new Promise<string>((_resolve, reject) => {
            rejectTimedOut = reject;
          });
        },
      });
      const toRes = await server.sendCallback("callback.call", {
        registration_id: toReg.id,
        callback: "execute",
        arguments: { args: {} },
      }).response;
      assert.equal((toRes.result as { is_error: boolean }).is_error, true);
      assert.match((toRes.result as { content: string }).content, /timed out after 25ms/);
      rejectTimedOut(new Error("late rejection after timeout"));

      let cancelAborted = false;
      const cancelReg = await mare.tool({
        name: "hung_cancel",
        description: "Cancel",
        parameters: { type: "object" },
        execute(_args, ctx) {
          ctx.signal.addEventListener("abort", () => {
            cancelAborted = true;
          });
          return new Promise<string>(() => {});
        },
      });
      const call3 = server.sendCallback("callback.call", {
        registration_id: cancelReg.id,
        callback: "execute",
        arguments: { args: {} },
      });
      call3.response.catch(() => undefined);
      await Promise.resolve();
      server.emitNotification("$/cancel_request", { id: call3.id });
      await new Promise((r) => setTimeout(r, 20));
      assert.equal(cancelAborted, true);
      assert.equal(unhandled.length, 0);
    } finally {
      process.off("unhandledRejection", onUnhandled);
    }
  });

  it("reverts callbacks capability when tools.register fails", async () => {
    const server = new FakeServer((req, srv) => {
      if (req.method === "initialize") {
        srv.methods = [...srv.methods, "tools.register", "registrations.release"];
        return srv.defaultHandle(req);
      }
      if (req.method === "tools.register") {
        throw Object.assign(new Error("invalid name"), {
          rpcCode: -32602,
          dataCode: "invalid_arguments",
        });
      }
      return srv.defaultHandle(req);
    });
    await using mare = await Mare.fromTransport(server);
    await assert.rejects(
      mare.tool({
        name: "bad name",
        description: "Bad",
        parameters: { type: "object" },
        execute: () => "ok",
      }),
      MareRpcError,
    );
    const capCalls = server.received.filter((m) => m.method === "connection.set_capabilities");
    assert.equal(capCalls.at(-1)?.params?.capabilities && (capCalls.at(-1)?.params?.capabilities as Record<string, boolean>).callbacks, false);
  });
});

describe("hooks", () => {
  it("dispatches by runtime mode even when different from BuiltinHookModes and rejects unknown modes", async () => {
    const { server } = createToolHookServer();
    await using mare = await Mare.fromTransport(server);

    const reg = await mare.hook("custom/dynamic", (_args, ctx) => {
      if (ctx.mode === "emit") return "ignored";
      if (ctx.mode === "waterfall") return stop({ final: true });
      if (ctx.mode === "serial") return "serial-val";
      if (ctx.mode === "policy") return { decision: "deny", reason: "blocked" };
      return undefined;
    });

    const send = (mode: string) =>
      server.sendCallback("callback.call", {
        registration_id: reg.id,
        callback: "handle",
        arguments: { event: "custom/dynamic", mode, args: [{ x: 1 }] },
      }).response;

    assert.equal((await send("emit")).result, null);
    assert.deepEqual((await send("waterfall")).result, { value: { final: true } });
    assert.deepEqual((await send("serial")).result, { value: "serial-val" });
    assert.deepEqual((await send("policy")).result, {
      value: { decision: "deny", reason: "blocked" },
    });

    const unknown = await send("future_mode");
    assert.ok(unknown.error);
    assert.match(unknown.error.message, /future_mode/);
  });

  it("rejects stop() at compile time for non-waterfall built-in hook modes", async () => {
    const { server } = createToolHookServer();
    await using mare = await Mare.fromTransport(server);

    // @ts-expect-error stop() is not allowed in policy hooks
    await mare.hook("tool/before", () => stop({ decision: "allow" }));
    // @ts-expect-error stop() is not allowed in async policy hooks
    await mare.hook("tool/before", async () => stop({ decision: "allow" }));
    // @ts-expect-error stop() is not allowed in emit hooks
    await mare.hook("turn/started", () => stop("nope"));
    // @ts-expect-error stop() is not allowed in serial hooks
    await mare.hook("request/prepare", () => stop({ model: "x" }));
    // Valid usages must still typecheck.
    await mare.hook("tool/before", () => ({ decision: "allow" }));
    await mare.hook("tool/before", async () => undefined);
    await mare.hook("tool/rewrite", () => stop({ id: "1", name: "t", arguments: {} }));
    await mare.hook("custom/untyped", () => stop({ ok: true }));
  });

  it("handles a hook callback arriving before hooks.subscribe replies", async () => {
    let subId: number | string | undefined;
    const server = new FakeServer((req, srv) => {
      if (req.method === "initialize") {
        srv.methods = [...srv.methods, "hooks.subscribe", "registrations.release"];
        return srv.defaultHandle(req);
      }
      if (req.method === "hooks.subscribe") {
        subId = req.id;
        return new Promise((resolve) => {
          srv.sendCallback("callback.call", {
            registration_id: "reg-early",
            callback: "handle",
            arguments: { event: "custom/early", mode: "waterfall", args: [{ step: 1 }] },
          }).response.then((cbRes) => {
            assert.deepEqual(cbRes.result, { next: true, value: { step: 2 } });
            resolve({ registration_id: "reg-early" });
          });
        });
      }
      return srv.defaultHandle(req);
    });
    await using mare = await Mare.fromTransport(server);
    const reg = await mare.hook("custom/early", (args) => {
      const first = args[0] as { step: number };
      return { step: first.step + 1 };
    });
    assert.ok(subId !== undefined);
    assert.equal(reg.id, "reg-early");
  });
});
