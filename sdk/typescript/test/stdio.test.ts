import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { chmodSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, it } from "node:test";
import { promisify } from "node:util";
import { StdioTransport, TransportClosedError } from "../src/index.js";

const execFileAsync = promisify(execFile);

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
        const closed = new Promise<{ stderrTail?: string }>((resolve) => {
          transport.onClose((info) => resolve(info));
        });
        await transport.close();
        const info = await closed;
        assert.ok((info.stderrTail ?? "").includes("got-sigterm"));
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
        const closed = new Promise<{ stderrTail?: string; signal?: NodeJS.Signals | null; exitCode?: number | null }>((resolve) => {
          transport.onClose((info) => resolve(info));
        });
        await transport.close();
        const info = await closed;
        assert.ok((info.stderrTail ?? "").includes("ignored-sigterm"));
        assert.equal(info.signal, "SIGKILL");
        assert.equal(info.exitCode, null);
      },
    );
  });

  it("reports exitCode on EOF and bounds close wait if child stays alive after closing stdout", async () => {
    await withScript(
      `process.stderr.write('bad-exit'); process.exit(42);`,
      async (scriptPath) => {
        const transport = new StdioTransport({ mareBin: scriptPath });
        const closed = await new Promise<{ exitCode?: number | null; signal?: NodeJS.Signals | null; stderrTail?: string }>((resolve) => {
          transport.onClose((info) => resolve(info));
        });
        assert.equal(closed.exitCode, 42);
        assert.equal(closed.signal, null);
        assert.equal(closed.stderrTail, "bad-exit");
        await transport.close();
      },
    );

    await withScript(
      `process.stdout.end(); setInterval(() => {}, 1000);`,
      async (scriptPath) => {
        const transport = new StdioTransport({
          mareBin: scriptPath,
          shutdownTimeoutMs: 100,
          killTimeoutMs: 250,
        });
        const closed = await new Promise<{ exitCode?: number | null; reason?: string }>((resolve) => {
          transport.onClose((info) => resolve(info));
        });
        assert.equal(closed.reason, "stdout closed");
        assert.equal(closed.exitCode, null);
        assert.throws(() => transport.send('{"after":true}'), TransportClosedError);
        await transport.close();
      },
    );
  });

  it("keeps line framing intact when a message listener throws across chunks", async () => {
    const childScript = `
      process.stdout.write('{"seq":1}\\n{"se');
      setTimeout(() => {
        process.stdout.write('q":2}\\n{"seq":3}\\n');
        process.exit(0);
      }, 30);
    `;
    const sdkUrl = new URL("../src/index.js", import.meta.url).href;
    await withScript(childScript, async (scriptPath) => {
      const driver = `
        import assert from "node:assert/strict";
        import { StdioTransport } from ${JSON.stringify(sdkUrl)};
        const caught = [];
        process.on("uncaughtException", (err) => {
          if (err.message === "listener-boom") {
            caught.push(err.message);
            return;
          }
          console.error(err);
          process.exit(1);
        });
        try {
          const seen = [];
          const transport = new StdioTransport({ mareBin: ${JSON.stringify(scriptPath)} });
          transport.onMessage((line) => {
            seen.push(line);
            if (line === '{"seq":1}') throw new Error("listener-boom");
          });
          await new Promise((resolve) => transport.onClose(() => resolve()));
          await new Promise((r) => setImmediate(r));
          assert.deepEqual(seen, ['{"seq":1}', '{"seq":2}', '{"seq":3}']);
          assert.deepEqual(caught, ["listener-boom"]);
          await transport.close();
        } catch (err) {
          console.error(err);
          process.exit(1);
        }
      `;
      await execFileAsync(process.execPath, ["--input-type=module", "-e", driver]);
    });
  });

  it("resolves relative cwd, mareBin, MARE_BIN, and home against the caller directory", async () => {
    const dir = mkdtempSync(join(tmpdir(), "mare-sdk-rel-"));
    const binDir = join(dir, "bin");
    const proj = join(dir, "proj");
    const home = join(dir, "home");
    mkdirSync(binDir);
    mkdirSync(proj);
    mkdirSync(home);
    const scriptPath = join(binDir, "child.mjs");
    writeFileSync(
      scriptPath,
      `#!${process.execPath}\nprocess.stdout.write(JSON.stringify({ cwd: process.cwd(), args: process.argv.slice(2), home: process.env.MARE_HOME }) + "\\n");\n`,
      "utf8",
    );
    chmodSync(scriptPath, 0o755);

    const prevCwd = process.cwd();
    const prevBin = process.env.MARE_BIN;
    process.chdir(dir);
    try {
      for (const explicitBin of ["./bin/child.mjs", undefined] as const) {
        if (explicitBin === undefined) process.env.MARE_BIN = "./bin/child.mjs";
        const lines: string[] = [];
        const transport = new StdioTransport({
          mareBin: explicitBin,
          cwd: "proj",
          home: "home",
        });
        transport.onMessage((line) => lines.push(line));
        await new Promise<void>((resolve) => {
          transport.onClose(() => resolve());
        });
        await transport.close();
        const info = JSON.parse(lines[0] ?? "{}") as { cwd: string; args: string[]; home: string };
        assert.equal(realpathSync(info.cwd), realpathSync(proj));
        assert.equal(realpathSync(info.home), realpathSync(home));
        const cIdx = info.args.indexOf("-C");
        assert.ok(cIdx >= 0);
        assert.equal(realpathSync(info.args[cIdx + 1]!), realpathSync(proj));
      }
    } finally {
      process.chdir(prevCwd);
      if (prevBin === undefined) delete process.env.MARE_BIN;
      else process.env.MARE_BIN = prevBin;
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
