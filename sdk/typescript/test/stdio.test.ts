import assert from "node:assert/strict";
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, it } from "node:test";
import { StdioTransport, TransportClosedError } from "../src/index.js";

function withScript(code: string, fn: (scriptPath: string) => Promise<void>): Promise<void> {
  const dir = mkdtempSync(join(tmpdir(), "mare-sdk-stdio-"));
  const scriptPath = join(dir, "child.mjs");
  writeFileSync(scriptPath, `#!${process.execPath}\n${code}`, "utf8");
  chmodSync(scriptPath, 0o755);
  return fn(scriptPath).finally(() => {
    rmSync(dir, { recursive: true, force: true });
  });
}

function waitForLine(transport: StdioTransport, expected: string): Promise<void> {
  return new Promise<void>((resolve, reject) => {
    const timer = setTimeout(() => {
      offMsg();
      offClose();
      reject(new Error(`timed out waiting for line "${expected}"`));
    }, 5000);
    timer.unref();
    const offMsg = transport.onMessage((line) => {
      if (line === expected) {
        clearTimeout(timer);
        offMsg();
        offClose();
        resolve();
      }
    });
    const offClose = transport.onClose(() => {
      clearTimeout(timer);
      offMsg();
      offClose();
      reject(new Error(`child closed before printing "${expected}"`));
    });
  });
}

describe("StdioTransport", () => {
  it("replaces inherited env when env is explicitly passed and sets MARE_HOME", async () => {
    const oldVal = process.env.MARE_SDK_TEST_SECRET;
    process.env.MARE_SDK_TEST_SECRET = "should-not-leak";
    try {
      await withScript(
        `process.stdout.write(JSON.stringify(process.env) + '\\n'); process.exit(0);`,
        async (scriptPath) => {
          const lines: string[] = [];
          const transport = new StdioTransport({
            mareBin: scriptPath,
            env: { ONLY_THIS: "1" },
            home: "/tmp/mare-sdk-home",
          });
          transport.onMessage((line) => lines.push(line));
          await new Promise<void>((resolve) => {
            transport.onClose(() => resolve());
          });
          const childEnv = JSON.parse(lines[0] ?? "{}") as Record<string, string | undefined>;
          assert.equal(childEnv.ONLY_THIS, "1");
          assert.equal(childEnv.MARE_HOME, "/tmp/mare-sdk-home");
          assert.equal(childEnv.MARE_SDK_TEST_SECRET, undefined);
          await transport.close();
        },
      );
    } finally {
      if (oldVal === undefined) delete process.env.MARE_SDK_TEST_SECRET;
      else process.env.MARE_SDK_TEST_SECRET = oldVal;
    }
  });

  it("drains buffered stdout lines before close and attaches bounded 64 KiB stderr tail", async () => {
    const script = `
      const big = "X".repeat(80000) + "TAIL_MARKER";
      process.stderr.write(big);
      process.stdout.write('{"line":1}\\n{"line":2}\\n');
      process.exit(0);
    `;
    await withScript(script, async (scriptPath) => {
      const lines: string[] = [];
      const transport = new StdioTransport({
        mareBin: scriptPath,
      });
      transport.onMessage((line) => lines.push(line));
      const closed = await new Promise<{ stderrTail?: string }>((resolve) => {
        transport.onClose((info) => resolve(info));
      });
      assert.deepEqual(lines, ['{"line":1}', '{"line":2}']);
      assert.ok(closed.stderrTail?.endsWith("TAIL_MARKER"));
      assert.ok(Buffer.byteLength(closed.stderrTail ?? "", "utf8") <= 64 * 1024);

      assert.throws(() => transport.send('{"late":true}'), TransportClosedError);
      await transport.close();
    });
  });

  it("runs the close ladder: EOF exit, SIGTERM exit, SIGKILL exit, and concurrent close", async () => {
    // 1. Clean EOF exit
    await withScript(
      `process.stdin.resume(); process.stdin.on('end', () => process.exit(0));`,
      async (scriptPath) => {
        const transport = new StdioTransport({
          mareBin: scriptPath,
          shutdownTimeoutMs: 500,
        });
        await Promise.all([transport.close(), transport.close()]);
      },
    );

    if (process.platform === "win32") return;

    // 2. Ignores EOF, exits on SIGTERM
    await withScript(
      `
        process.stdin.resume();
        process.on('SIGTERM', () => { process.stderr.write('got-sigterm'); process.exit(0); });
        process.stdout.write('ready\\n');
        setInterval(() => {}, 1000);
      `,
      async (scriptPath) => {
        const transport = new StdioTransport({
          mareBin: scriptPath,
          shutdownTimeoutMs: 100,
          killTimeoutMs: 500,
        });
        await waitForLine(transport, "ready");
        let stderr = "";
        transport.onClose((info) => {
          stderr = info.stderrTail ?? "";
        });
        await transport.close();
        assert.ok(stderr.includes("got-sigterm"));
      },
    );

    // 3. Ignores EOF and traps SIGTERM, exits on SIGKILL
    await withScript(
      `
        process.stdin.resume();
        process.on('SIGTERM', () => { process.stderr.write('ignored-sigterm'); });
        process.stdout.write('ready\\n');
        setInterval(() => {}, 1000);
      `,
      async (scriptPath) => {
        const transport = new StdioTransport({
          mareBin: scriptPath,
          shutdownTimeoutMs: 100,
          killTimeoutMs: 250,
        });
        await waitForLine(transport, "ready");
        let stderr = "";
        transport.onClose((info) => {
          stderr = info.stderrTail ?? "";
        });
        await transport.close();
        assert.ok(stderr.includes("ignored-sigterm"));
        assert.equal(transport.lastSignal, "SIGKILL");
      },
    );
  });
});
