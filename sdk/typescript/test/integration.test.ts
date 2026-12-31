import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { AbortError, Mare, UsageError, type ApprovalRequestParams } from "../src/index.js";

const execFileAsync = promisify(execFile);

const HERE = dirname(fileURLToPath(import.meta.url));
// Compiled tests run from sdk/typescript/dist-test/test/.
const DEFAULT_MARE_BIN = resolve(
  HERE,
  "../../../../target/debug",
  process.platform === "win32" ? "mare.exe" : "mare",
);

function resolveTestMareBin(): string {
  const bin = process.env.MARE_BIN || DEFAULT_MARE_BIN;
  if (!existsSync(bin)) {
    throw new Error(
      `mare binary not found at ${bin}; build it with 'cargo build -p mare-cli --bin mare' or set MARE_BIN`,
    );
  }
  return bin;
}

function makeTempDir(prefix: string): string {
  const base = process.env.MARE_TMPDIR || process.env.TMPDIR || tmpdir();
  return mkdtempSync(join(base, prefix));
}

async function withFauxEnv(
  turns: unknown[],
  fn: (ctx: { mareBin: string; home: string; cwd: string; env: Record<string, string | undefined> }) => Promise<void>,
): Promise<void> {
  const dir = makeTempDir("mare-sdk-it-");
  const home = join(dir, "home");
  const cwd = join(dir, "work");
  const scriptPath = join(dir, "faux.json");
  mkdirSync(home, { recursive: true });
  mkdirSync(cwd, { recursive: true });
  writeFileSync(scriptPath, JSON.stringify(turns), "utf8");

  const env: Record<string, string | undefined> = {
    ...process.env,
    MARE_HOME: home,
    MARE_TEST_OFFLINE: "1",
    MARE_FAUX_SCRIPT: scriptPath,
  };
  try {
    await fn({ mareBin: resolveTestMareBin(), home, cwd, env });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

describe("mare binary integration (faux model)", () => {
  it("spawns mare, runs a text prompt, and reserves events.subscribe", async () => {
    await withFauxEnv([{ text: "pong from faux" }], async ({ mareBin, home, cwd, env }) => {
      await using mare = await Mare.spawn({
        mareBin,
        home,
        cwd,
        env,
        model: "faux/echo",
        persist: false,
        args: ["--clean"],
      });

      assert.equal(mare.supports("agent.prompt"), true);
      await assert.rejects(mare.call("events.subscribe", {}), UsageError);

      const sessions = await mare.call("session.list", {});
      assert.ok(Array.isArray(sessions.data));

      const session = await mare.startSession({ name: "it-text" });
      const result = await session.run("ping");
      assert.equal(result.status, "completed");
      assert.equal(result.text, "pong from faux");
    });
  });

  it("returns structured and parsed output on valid JSON and skips parse on invalid_output", async () => {
    const schema = {
      type: "object",
      required: ["answer"],
      properties: { answer: { type: "number" } },
      additionalProperties: false,
    };

    await withFauxEnv(
      [{ text: '{"answer": 42}' }, { text: '{"answer": "wrong-type"}' }],
      async ({ mareBin, home, cwd, env }) => {
        await using mare = await Mare.spawn({
          mareBin,
          home,
          cwd,
          env,
          model: "faux/echo",
          persist: false,
          args: ["--clean"],
        });

        const session = await mare.startSession({ name: "it-structured" });
        let parseCalls = 0;

        const ok = await session.run("give 42", {
          outputSchema: schema,
          parse: (v) => {
            parseCalls += 1;
            return (v as { answer: number }).answer;
          },
        });
        assert.equal(ok.status, "completed");
        assert.deepEqual(ok.structured, { answer: 42 });
        assert.equal(ok.parsed, 42);
        assert.equal(parseCalls, 1);

        const bad = await session.run("give wrong", {
          outputSchema: schema,
          parse: () => {
            parseCalls += 1;
            return -1;
          },
        });
        assert.equal(bad.status, "failed");
        assert.equal(bad.error_kind, "invalid_output");
        assert.equal(bad.parsed, undefined);
        assert.equal(parseCalls, 1);
      },
    );
  });

  it("routes approval.request to onApproval for allow and deny round trips", async () => {
    const seen: ApprovalRequestParams[] = [];
    let allowedMarker = "";
    let deniedMarker = "";
    await withFauxEnv(
      [
        {
          tool_calls: [
            {
              name: "bash",
              arguments: {
                command: "touch allowed.txt",
                sandbox_permissions: "all",
                justification: "test allow approval",
              },
            },
          ],
        },
        { text: "after allow" },
        {
          tool_calls: [
            {
              name: "bash",
              arguments: {
                command: "touch denied.txt",
                sandbox_permissions: "all",
                justification: "test deny approval",
              },
            },
          ],
        },
        { text: "after deny" },
      ],
      async ({ mareBin, home, cwd, env }) => {
        allowedMarker = join(cwd, "allowed.txt");
        deniedMarker = join(cwd, "denied.txt");
        let nextDecision: "allow" | "deny" = "allow";
        await using mare = await Mare.spawn({
          mareBin,
          home,
          cwd,
          env,
          model: "faux/echo",
          permission: "read-only",
          approvalPolicy: "ask",
          persist: false,
          args: ["--clean"],
          onApproval: async (req) => {
            seen.push(req);
            return { decision: nextDecision };
          },
        });

        const session = await mare.startSession({ name: "it-approval" });
        const allowed = await session.run("run allow");
        assert.equal(allowed.status, "completed");
        assert.equal(allowed.text, "after allow");
        assert.equal(existsSync(allowedMarker), true);

        nextDecision = "deny";
        const denied = await session.run("run deny");
        assert.equal(denied.status, "completed");
        assert.equal(denied.text, "after deny");
        assert.equal(existsSync(deniedMarker), false);

        assert.equal(seen.length, 2);
        assert.equal(seen[0]?.session_id, session.id);
        assert.equal(seen[1]?.session_id, session.id);
      },
    );
  });

  it("aborts a slow turn while agent.prompt is still in flight and leaves session idle", async () => {
    const slowTurns = Array.from({ length: 10 }, () => ({ text: "x".repeat(400), delay_ms: 100 }));
    await withFauxEnv(slowTurns, async ({ mareBin, home, cwd, env }) => {
      await using mare = await Mare.spawn({
        mareBin,
        home,
        cwd,
        env,
        model: "faux/echo",
        persist: false,
        args: ["--clean"],
      });

      const session = await mare.startSession({ name: "it-abort-early" });
      const ac = new AbortController();
      const runPromise = session.run("go", { signal: ac.signal, requestId: "it-abort-req" });
      setImmediate(() => ac.abort());

      await assert.rejects(
        runPromise,
        (err: unknown) => {
          assert.ok(err instanceof AbortError);
          assert.equal(err.requestId, "it-abort-req");
          return true;
        },
      );

      const deadline = Date.now() + 3000;
      let busy = true;
      while (Date.now() < deadline) {
        const state = await mare.call("agent.get", { session_id: session.id });
        if (!state.busy) {
          busy = false;
          break;
        }
        await new Promise((r) => setTimeout(r, 50));
      }
      assert.equal(busy, false);
    });
  });

  it("settles a cancelled run so an immediate follow-up run does not hit BusyError", async () => {
    const slowTurns = Array.from({ length: 6 }, () => ({ text: "x".repeat(400), delay_ms: 150 }));
    await withFauxEnv(slowTurns, async ({ mareBin, home, cwd, env }) => {
      await using mare = await Mare.spawn({
        mareBin,
        home,
        cwd,
        env,
        model: "faux/echo",
        persist: false,
        args: ["--clean"],
      });

      const session = await mare.startSession({ name: "it-abort-rerun" });
      const ac = new AbortController();
      const first = session.run("slow-first", { signal: ac.signal });
      setTimeout(() => ac.abort(), 60);
      await assert.rejects(first, AbortError);

      // Immediately start the next run with no polling loop.
      const second = await session.run("fast-second");
      assert.equal(second.status, "completed");
    });
  });

  it("keeps the connection healthy when an event listener throws", async () => {
    const sdkUrl = new URL("../src/index.js", import.meta.url).href;
    await withFauxEnv([{ text: "still works" }], async ({ mareBin, home, cwd, env }) => {
      const driver = `
        import assert from "node:assert/strict";
        import { Mare } from ${JSON.stringify(sdkUrl)};
        const caught = [];
        process.on("uncaughtException", (err) => {
          if (err.message === "user handler bug") {
            caught.push(err.message);
            return;
          }
          console.error(err);
          process.exit(1);
        });
        try {
          const mare = await Mare.spawn({
            mareBin: ${JSON.stringify(mareBin)},
            home: ${JSON.stringify(home)},
            cwd: ${JSON.stringify(cwd)},
            model: "faux/echo",
            persist: false,
            args: ["--clean"],
          });
          try {
            mare.on("event", () => { throw new Error("user handler bug"); });
            const session = await mare.startSession({ name: "it-throwing-listener" });
            const result = await session.run("go");
            assert.equal(result.status, "completed");
            assert.equal(result.text, "still works");
            await new Promise((r) => setImmediate(r));
            assert.ok(caught.includes("user handler bug"));
          } finally {
            await mare.close();
          }
        } catch (err) {
          console.error(err);
          process.exit(1);
        }
      `;
      await execFileAsync(process.execPath, ["--input-type=module", "-e", driver], {
        env: env as NodeJS.ProcessEnv,
      });
    });
  });

  it("exits promptly by itself after mare.close() with no dangling timers", async () => {
    await withFauxEnv([{ text: "done" }], async ({ mareBin, home, cwd, env }) => {
      const sdkUrl = new URL("../src/index.js", import.meta.url).href;
      const driver = `
        import { Mare } from ${JSON.stringify(sdkUrl)};
        const mare = await Mare.spawn({
          mareBin: ${JSON.stringify(mareBin)},
          home: ${JSON.stringify(home)},
          cwd: ${JSON.stringify(cwd)},
          model: "faux/echo",
          persist: false,
          shutdownTimeoutMs: 30000,
          args: ["--clean"],
        });
        await mare.tool({
          name: "slow_unused",
          description: "Tool with long timeout to ensure timers are cleared on close",
          timeoutMs: 60000,
          parameters: { type: "object" },
          execute: () => new Promise(() => {}),
        });
        const session = await mare.startSession({ name: "it-clean-exit" });
        const result = await session.run("go");
        if (result.status !== "completed") {
          throw new Error("unexpected status: " + result.status);
        }
        await mare.close();
        console.log("CLOSED_AT=" + Date.now());
      `;
      const { stdout } = await execFileAsync(
        process.execPath,
        ["--input-type=module", "-e", driver],
        {
          env: env as NodeJS.ProcessEnv,
          timeout: 20_000,
        },
      );
      const match = /CLOSED_AT=(\d+)/.exec(stdout);
      assert.ok(match, `expected CLOSED_AT marker in stdout: ${stdout}`);
      const afterCloseMs = Date.now() - Number(match[1]);
      assert.ok(afterCloseMs < 10_000, `process took ${afterCloseMs}ms to exit after mare.close()`);
    });
  });
});
