import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { createServer as createNetServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, it } from "node:test";
import {
  AuthError,
  Mare,
  PROTOCOL_VERSION,
  TransportClosedError,
  UsageError,
  WebSocketTransport,
  redactToken,
  type WebSocketFactoryInit,
  type WebSocketLike,
} from "../src/index.js";

class MockWebSocket implements WebSocketLike {
  readyState = 0;
  bufferedAmount = 0;
  binaryType = "blob";
  onopen: ((event: unknown) => void) | null = null;
  onmessage: ((event: { data: unknown }) => void) | null = null;
  onerror: ((event: unknown) => void) | null = null;
  onclose: ((event: { code?: number; reason?: string; wasClean?: boolean }) => void) | null = null;

  readonly sent: string[] = [];
  closeCalls: Array<{ code?: number; reason?: string }> = [];

  constructor(
    readonly url: string,
    readonly init?: WebSocketFactoryInit,
  ) {}

  open(): void {
    this.readyState = 1;
    this.onopen?.({});
  }

  receive(data: unknown): void {
    this.onmessage?.({ data });
  }

  fail(event: unknown): void {
    this.onerror?.(event);
  }

  serverClose(code?: number, reason?: string): void {
    this.readyState = 3;
    this.onclose?.({ code, reason, wasClean: code === 1000 });
  }

  send(data: string): void {
    this.sent.push(data);
  }

  close(code?: number, reason?: string): void {
    this.closeCalls.push({ code, reason });
    this.readyState = 3;
    this.onclose?.({ code, reason, wasClean: true });
  }
}

function makeTempDir(prefix: string): string {
  const base = process.env.MARE_TMPDIR || process.env.TMPDIR || tmpdir();
  return mkdtempSync(join(base, prefix));
}

function attachRpcResponder(ws: MockWebSocket): void {
  ws.onmessage;
  const origSend = ws.send.bind(ws);
  ws.send = (data: string) => {
    origSend(data);
    const msg = JSON.parse(data) as { id?: number; method?: string };
    if (msg.id === undefined) return;
    queueMicrotask(() => {
      if (msg.method === "initialize") {
        ws.receive(
          JSON.stringify({
            jsonrpc: "2.0",
            id: msg.id,
            result: {
              protocol_version: PROTOCOL_VERSION,
              server: { name: "mock-ws", version: "1.3.0" },
              capabilities: {
                methods: ["initialize", "shutdown", "events.subscribe", "status.get"],
                callbacks: { callbacks: false, ui: false, approvals: false, elicitation: false },
              },
            },
          }),
        );
      } else if (msg.method === "events.subscribe") {
        ws.receive(
          JSON.stringify({
            jsonrpc: "2.0",
            id: msg.id,
            result: { mode: "live", session_epoch: "e0", seq: 1 },
          }),
        );
      } else if (msg.method === "shutdown") {
        ws.receive(JSON.stringify({ jsonrpc: "2.0", id: msg.id, result: {} }));
      }
    });
  };
}

describe("WebSocketTransport", () => {
  it("sends token via Authorization header when supported, supports query mode, and redacts tokens everywhere", async () => {
    const secret = "super-secret-token+slash=1";
    let captured: MockWebSocket | undefined;
    const tHeader = await new Promise<WebSocketTransport>((resolve, reject) => {
      const p = WebSocketTransport.connect({
        url: "ws://127.0.0.1:9999/rpc",
        token: secret,
        socketFactory: (url, init) => {
          captured = new MockWebSocket(url, init);
          queueMicrotask(() => captured!.open());
          return captured;
        },
      });
      p.then(resolve, reject);
    });
    assert.equal(captured?.init?.headers?.Authorization, `Bearer ${secret}`);
    assert.equal(captured?.url, "ws://127.0.0.1:9999/rpc");
    assert.ok(!tHeader.toString().includes(secret));
    await tHeader.close();

    let capturedQuery: MockWebSocket | undefined;
    const tQuery = await WebSocketTransport.connect({
      url: "ws://127.0.0.1:9999/rpc",
      token: secret,
      authTransport: "query",
      socketFactory: (url, init) => {
        capturedQuery = new MockWebSocket(url, init);
        queueMicrotask(() => capturedQuery!.open());
        return capturedQuery;
      },
    });
    assert.equal(capturedQuery?.init?.headers?.Authorization, undefined);
    assert.equal(new URL(capturedQuery!.url).searchParams.get("token"), secret);
    assert.ok(!tQuery.toString().includes(secret));
    assert.ok(!tQuery.toString().includes(encodeURIComponent(secret)));
    await tQuery.close();

    assert.equal(
      redactToken(`bad ${secret} and ${encodeURIComponent(secret)}`, secret),
      "bad [REDACTED] and [REDACTED]",
    );

    // Strip URL userinfo (username and password) from toString() and connect errors.
    const tUserInfo = await WebSocketTransport.connect({
      url: "ws://alice:SECRETPW@127.0.0.1:9999/rpc",
      socketFactory: (url, init) => {
        const ws = new MockWebSocket(url, init);
        queueMicrotask(() => ws.open());
        return ws;
      },
    });
    assert.ok(!tUserInfo.toString().includes("alice"));
    assert.ok(!tUserInfo.toString().includes("SECRETPW"));
    await tUserInfo.close();

    const probe = createNetServer();
    await new Promise<void>((r) => probe.listen(0, "127.0.0.1", r));
    const closedPort = (probe.address() as { port: number }).port;
    await new Promise<void>((r) => probe.close(() => r()));
    await assert.rejects(
      WebSocketTransport.connect({
        url: `ws://alice:SECRETPW@127.0.0.1:${closedPort}/rpc`,
        connectTimeoutMs: 2000,
      }),
      (err: unknown) => {
        assert.ok(err instanceof TransportClosedError);
        assert.ok(!err.message.includes("alice"));
        assert.ok(!err.message.includes("SECRETPW"));
        return true;
      },
    );
  });

  it("reads tokenFile at connect time and names the file without exposing contents", async () => {
    const dir = makeTempDir("mare-sdk-ws-tok-");
    try {
      const tokFile = join(dir, "token");
      const missingFile = join(dir, "missing-token");
      const emptyFile = join(dir, "empty-token");

      await assert.rejects(
        WebSocketTransport.connect({ url: "ws://127.0.0.1:9999/rpc", tokenFile: missingFile }),
        (err: unknown) => err instanceof AuthError && err.message.includes(missingFile),
      );
      writeFileSync(emptyFile, "   \n", "utf8");
      await assert.rejects(
        WebSocketTransport.connect({ url: "ws://127.0.0.1:9999/rpc", tokenFile: emptyFile }),
        (err: unknown) => err instanceof AuthError && err.message.includes(emptyFile),
      );

      writeFileSync(tokFile, "file-secret-value\n", "utf8");
      let seenAuth: string | undefined;
      const t = await WebSocketTransport.connect({
        url: "ws://127.0.0.1:9999/rpc",
        tokenFile: tokFile,
        socketFactory: (url, init) => {
          seenAuth = init?.headers?.Authorization;
          const ws = new MockWebSocket(url, init);
          queueMicrotask(() => ws.open());
          return ws;
        },
      });
      assert.equal(seenAuth, "Bearer file-secret-value");
      await t.close();

      await assert.rejects(
        WebSocketTransport.connect({
          url: "ws://127.0.0.1:9999/rpc",
          token: "a",
          tokenFile: tokFile,
        }),
        UsageError,
      );
      await assert.rejects(
        WebSocketTransport.connect({
          url: "http://127.0.0.1:9999/rpc",
          token: "a",
        }),
        UsageError,
      );
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("rejects with AuthError on close 4001 during connect and post-open without leaking token or reconnecting", async () => {
    const secret = "tok-must-never-leak";
    let factoryCalls = 0;

    await assert.rejects(
      WebSocketTransport.connect({
        url: "ws://127.0.0.1:9999/rpc",
        token: secret,
        socketFactory: (url, init) => {
          factoryCalls += 1;
          const ws = new MockWebSocket(url, init);
          queueMicrotask(() => ws.serverClose(4001, `bad token ${secret}`));
          return ws;
        },
      }),
      (err: unknown) => {
        assert.ok(err instanceof AuthError);
        assert.equal(err.closeCode, 4001);
        assert.ok(!err.message.includes(secret));
        return true;
      },
    );
    assert.equal(factoryCalls, 1);

    let activeWs!: MockWebSocket;
    await using mare = await Mare.connect({
      url: "ws://127.0.0.1:9999/rpc",
      token: secret,
      socketFactory: (url, init) => {
        factoryCalls += 1;
        activeWs = new MockWebSocket(url, init);
        attachRpcResponder(activeWs);
        queueMicrotask(() => activeWs.open());
        return activeWs;
      },
    });
    const pending = mare.call("status.get", {});
    activeWs.serverClose(4001, `rotated ${secret}`);
    await assert.rejects(
      pending,
      (err: unknown) => {
        assert.ok(err instanceof AuthError);
        assert.equal(err.closeCode, 4001);
        assert.ok(!err.message.includes(secret));
        return true;
      },
    );
    // No automatic reconnect occurred.
    assert.equal(factoryCalls, 2);
  });

  it("enforces binary frame refusal, message size limits, and slow-reader backpressure", async () => {
    let ws1!: MockWebSocket;
    const t1 = await WebSocketTransport.connect({
      url: "ws://127.0.0.1:9999/rpc",
      socketFactory: (url, init) => {
        ws1 = new MockWebSocket(url, init);
        queueMicrotask(() => ws1.open());
        return ws1;
      },
    });
    let close1: unknown;
    t1.onClose((info) => {
      close1 = info.error;
    });
    ws1.receive(new Uint8Array([1, 2, 3]).buffer);
    assert.ok(close1 instanceof TransportClosedError);
    assert.match(close1.message, /binary/);
    assert.equal(ws1.closeCalls[0]?.code, 1003);

    let ws2!: MockWebSocket;
    const t2 = await WebSocketTransport.connect({
      url: "ws://127.0.0.1:9999/rpc",
      maxMessageBytes: 16,
      socketFactory: (url, init) => {
        ws2 = new MockWebSocket(url, init);
        queueMicrotask(() => ws2.open());
        return ws2;
      },
    });
    let close2: unknown;
    t2.onClose((info) => {
      close2 = info.error;
    });
    assert.throws(() => t2.send("x".repeat(20)), TransportClosedError);
    ws2.receive("y".repeat(20));
    assert.ok(close2 instanceof TransportClosedError);
    assert.match(close2.message, /exceeding limit/);
    assert.equal(ws2.closeCalls[0]?.code, 1009);

    let ws3!: MockWebSocket;
    const t3 = await WebSocketTransport.connect({
      url: "ws://127.0.0.1:9999/rpc",
      maxBufferedBytes: 10,
      socketFactory: (url, init) => {
        ws3 = new MockWebSocket(url, init);
        queueMicrotask(() => ws3.open());
        return ws3;
      },
    });
    ws3.bufferedAmount = 8;
    assert.throws(() => t3.send("hello"), TransportClosedError);
    assert.equal(ws3.closeCalls[0]?.code, 1013);
  });

  it("rejects refused connections, HTTP 404, and hung servers within a bounded time without leaking token", async () => {
    const secret = "connect-err-secret";

    // Refused port
    const probe = createNetServer();
    await new Promise<void>((r) => probe.listen(0, "127.0.0.1", r));
    const refusedPort = (probe.address() as { port: number }).port;
    await new Promise<void>((r) => probe.close(() => r()));
    await assert.rejects(
      WebSocketTransport.connect({
        url: `ws://127.0.0.1:${refusedPort}/rpc`,
        token: secret,
        connectTimeoutMs: 2000,
      }),
      (err: unknown) => {
        assert.ok(err instanceof TransportClosedError);
        assert.ok(!err.message.includes(secret));
        return true;
      },
    );

    // Wrong path (HTTP 404)
    const http404 = createServer((_req, res) => {
      res.writeHead(404);
      res.end("not found");
    });
    await new Promise<void>((r) => http404.listen(0, "127.0.0.1", r));
    const port404 = (http404.address() as { port: number }).port;
    try {
      await assert.rejects(
        WebSocketTransport.connect({
          url: `ws://127.0.0.1:${port404}/wrong`,
          token: secret,
          connectTimeoutMs: 2000,
        }),
        (err: unknown) => {
          assert.ok(err instanceof TransportClosedError);
          assert.ok(!err.message.includes(secret));
          return true;
        },
      );
    } finally {
      await new Promise<void>((r) => http404.close(() => r()));
    }

    // Server accepts TCP and never replies
    const sockets = new Set<import("node:net").Socket>();
    const hung = createNetServer((socket) => {
      sockets.add(socket);
      socket.on("close", () => sockets.delete(socket));
    });
    await new Promise<void>((r) => hung.listen(0, "127.0.0.1", r));
    const hungPort = (hung.address() as { port: number }).port;
    try {
      const started = Date.now();
      await assert.rejects(
        WebSocketTransport.connect({
          url: `ws://127.0.0.1:${hungPort}/rpc`,
          token: secret,
          connectTimeoutMs: 150,
        }),
        (err: unknown) => {
          assert.ok(err instanceof TransportClosedError);
          assert.match(err.message, /timed out/);
          assert.ok(!err.message.includes(secret));
          return true;
        },
      );
      assert.ok(Date.now() - started < 2000);
    } finally {
      for (const s of sockets) s.destroy();
      await new Promise<void>((r) => hung.close(() => r()));
    }

    // Server opens WebSocket but never answers initialize -> connectTimeoutMs still fires.
    let silentWs!: MockWebSocket;
    const startedSilent = Date.now();
    await assert.rejects(
      Mare.connect({
        url: "ws://127.0.0.1:9999/rpc",
        token: secret,
        connectTimeoutMs: 120,
        socketFactory: (url, init) => {
          silentWs = new MockWebSocket(url, init);
          queueMicrotask(() => silentWs.open());
          return silentWs;
        },
      }),
      (err: unknown) => {
        assert.ok(err instanceof TransportClosedError);
        assert.match(err.message, /timed out/i);
        assert.ok(err.message.includes("ws://127.0.0.1:9999/rpc"));
        assert.ok(!err.message.includes("WebSocketTransport("));
        assert.ok(!err.message.includes(secret));
        return true;
      },
    );
    assert.ok(Date.now() - startedSilent < 2000);
    assert.ok(silentWs.closeCalls.length > 0);

    // TLS error surfaced with token redacted via socketFactory
    await assert.rejects(
      WebSocketTransport.connect({
        url: "wss://127.0.0.1:9999/rpc",
        token: secret,
        socketFactory: (url, init) => {
          const ws = new MockWebSocket(url, init);
          queueMicrotask(() => {
            ws.fail({ message: `TLS certificate rejected for ${secret}` });
            ws.serverClose(1006, "");
          });
          return ws;
        },
      }),
      (err: unknown) => {
        assert.ok(err instanceof TransportClosedError);
        assert.match(err.message, /TLS certificate rejected/);
        assert.ok(!err.message.includes(secret));
        return true;
      },
    );
  });
});
