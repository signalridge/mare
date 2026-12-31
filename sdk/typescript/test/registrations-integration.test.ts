import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { Mare, MareRpcError, stop } from "../src/index.js";

const execFileAsync = promisify(execFile);

const HERE = dirname(fileURLToPath(import.meta.url));
// Compiled tests run from sdk/typescript/dist-test/test/.
const REPO_ROOT = resolve(HERE, "../../../..");
const DEFAULT_MARE_BIN = resolve(
  REPO_ROOT,
  "target/debug",
  process.platform === "win32" ? "mare.exe" : "mare",
);
const FIXTURE_PLUGIN = resolve(
  REPO_ROOT,
  "sdk/typescript/test/fixtures/plugins/sdk-hook-probe.lua",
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
  options: { pluginFixture?: boolean },
  fn: (ctx: {
    mareBin: string;
    home: string;
    cwd: string;
    env: Record<string, string | undefined>;
  }) => Promise<void>,
): Promise<void> {
  const dir = makeTempDir("mare-sdk-p3-");
  const home = join(dir, "home");
  const cwd = join(dir, "work");
  const scriptPath = join(dir, "faux.json");
  mkdirSync(home, { recursive: true });
  mkdirSync(cwd, { recursive: true });
  writeFileSync(scriptPath, JSON.stringify(turns), "utf8");
  if (options.pluginFixture) {
    const pluginsDir = join(home, "config", "plugins");
    mkdirSync(pluginsDir, { recursive: true });
    copyFileSync(FIXTURE_PLUGIN, join(pluginsDir, "sdk-hook-probe.lua"));
  }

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

describe("mare host tools and hooks integration (faux model)", () => {
  it("runs a host tool with progress, enforces unconfined approval, handles throws, and scopes to session", async () => {
    await withFauxEnv(
      [
        {
          tool_calls: [{ name: "host_echo", arguments: { text: "alpha" } }],
        },
        { text: "echo-done" },
        {
          tool_calls: [{ name: "host_fail", arguments: {} }],
        },
        { text: "after-fail" },
        {
          tool_calls: [{ name: "session_only", arguments: {} }],
        },
        { text: "other-session-saw-missing" },
      ],
      {},
      async ({ mareBin, home, cwd, env }) => {
        const approvals: Array<{ tool?: string | null; unconfined?: boolean }> = [];
        await using mare = await Mare.spawn({
          mareBin,
          home,
          cwd,
          env,
          model: "faux/echo",
          permission: "auto",
          approvalPolicy: "ask",
          persist: false,
          args: ["--clean"],
          onApproval: async (req) => {
            approvals.push({ tool: req.tool, unconfined: req.unconfined });
            return { decision: "allow" };
          },
        });

        const s1 = await mare.startSession({ name: "s1" });
        const s2 = await mare.startSession({ name: "s2" });

        const progressSeen: unknown[] = [];
        const echoReg = await mare.tool({
          name: "host_echo",
          description: "Echo text from host process",
          sideEffect: "read",
          parameters: {
            type: "object",
            properties: { text: { type: "string" } },
            required: ["text"],
            additionalProperties: false,
          },
          async execute(args, ctx) {
            ctx.progress({ output: "working" });
            progressSeen.push(args.text);
            return `echo:${String(args.text)}`;
          },
        });

        const failReg = await mare.tool({
          name: "host_fail",
          description: "Throw a bounded error",
          sideEffect: "read",
          parameters: { type: "object", additionalProperties: false },
          async execute() {
            const err = new Error("intentional failure");
            err.stack = "Error: DO_NOT_LEAK_STACK";
            throw err;
          },
        });

        const sessionReg = await s1.tool({
          name: "session_only",
          description: "Only visible in s1",
          sideEffect: "read",
          parameters: { type: "object", additionalProperties: false },
          execute: () => "only-in-s1",
        });

        const r1 = await s1.run("call echo");
        assert.equal(r1.status, "completed");
        assert.equal(r1.text, "echo-done");
        assert.deepEqual(progressSeen, ["alpha"]);
        assert.equal(approvals[0]?.tool, "host_echo");
        assert.equal(approvals[0]?.unconfined, true);

        const r2 = await s1.run("call fail");
        assert.equal(r2.status, "completed");
        assert.equal(r2.text, "after-fail");
        const msgs1 = await mare.call("agent.list_messages", { session_id: s1.id });
        const serialized1 = JSON.stringify(msgs1);
        assert.ok(serialized1.includes("intentional failure"));
        assert.ok(!serialized1.includes("DO_NOT_LEAK_STACK"));

        // Registering a duplicate name without replace or an invalid name fails cleanly.
        await assert.rejects(
          mare.tool({
            name: "host_echo",
            description: "dup",
            parameters: { type: "object" },
            execute: () => "x",
          }),
          MareRpcError,
        );
        await assert.rejects(
          mare.tool({
            name: "bad name!",
            description: "invalid",
            parameters: { type: "object" },
            execute: () => "x",
          }),
          MareRpcError,
        );
        await assert.rejects(
          mare.tool({
            name: "bash",
            description: "conflicts with builtin",
            parameters: { type: "object" },
            execute: () => "x",
          }),
          MareRpcError,
        );

        // session_only must not execute in s2.
        const r3 = await s2.run("call session_only");
        assert.equal(r3.status, "completed");
        const msgs2 = await mare.call("agent.list_messages", { session_id: s2.id });
        assert.ok(!JSON.stringify(msgs2).includes("only-in-s1"));

        await sessionReg.release();
        await failReg.release();
        await echoReg.release();
      },
    );
  });

  it("aborts a running host tool when its turn is cancelled", async () => {
    await withFauxEnv(
      [
        { tool_calls: [{ name: "slow_host", arguments: {} }] },
        { text: "unreachable" },
      ],
      {},
      async ({ mareBin, home, cwd, env }) => {
        await using mare = await Mare.spawn({
          mareBin,
          home,
          cwd,
          env,
          model: "faux/echo",
          permission: "auto",
          approvalPolicy: "ask",
          persist: false,
          args: ["--clean"],
          onApproval: async () => ({ decision: "allow" }),
        });

        let started!: () => void;
        const startedPromise = new Promise<void>((r) => {
          started = r;
        });
        let toolAborted = false;
        const reg = await mare.tool({
          name: "slow_host",
          description: "Blocks until aborted",
          sideEffect: "read",
          parameters: { type: "object", additionalProperties: false },
          execute(_args, ctx) {
            started();
            return new Promise<string>((_resolve, reject) => {
              ctx.signal.addEventListener("abort", () => {
                toolAborted = true;
                reject(new Error("aborted"));
              });
            });
          },
        });

        const session = await mare.startSession({ name: "it-cancel-tool" });
        const turn = await session.stream("go");
        await startedPromise;
        const startedAt = Date.now();
        await turn.cancel();
        const result = await turn.wait();
        const cancelElapsedMs = Date.now() - startedAt;
        assert.equal(result.status, "cancelled");
        assert.equal(toolAborted, true);
        assert.ok(cancelElapsedMs < 5000, `expected prompt cancel, took ${cancelElapsedMs}ms`);
        await reg.release();
      },
    );
  });

  it("hooks plugin-defined events outside the --clean catalog using runtime mode and stop()", async () => {
    await withFauxEnv([], { pluginFixture: true }, async ({ mareBin, home, cwd, env }) => {
      await using mare = await Mare.spawn({
        mareBin,
        home,
        cwd,
        env,
        model: "faux/echo",
        persist: false,
      });

      const observedModes: string[] = [];
      const emitted: unknown[] = [];

      const hEmit = await mare.hook("sdkprobe/notify", (args, ctx) => {
        observedModes.push(`${ctx.event}:${ctx.mode}`);
        emitted.push(args[0]);
      });
      const hWf1 = await mare.hook("sdkprobe/transform", (args, ctx) => {
        observedModes.push(`${ctx.event}:${ctx.mode}`);
        const payload = args[0] as { text: string };
        return stop({ text: `${payload.text}-stopped` });
      });
      const hWf2 = await mare.hook("sdkprobe/transform", () => {
        observedModes.push("should-not-run");
        return { text: "wrong" };
      });

      const emitRes = await mare.call("sdkprobe.emit_notify", { text: "hello" });
      assert.deepEqual(emitRes, { ok: true });
      assert.deepEqual(emitted, [{ text: "hello" }]);

      const wfRes = await mare.call("sdkprobe.run_transform", { text: "start" });
      assert.deepEqual(wfRes, { text: "start-stopped" });
      assert.ok(observedModes.includes("sdkprobe/notify:emit"));
      assert.ok(observedModes.includes("sdkprobe/transform:waterfall"));
      assert.ok(!observedModes.includes("should-not-run"));

      // Process-local events are rejected by the server.
      await assert.rejects(mare.hook("agent/queue", () => undefined), MareRpcError);

      await hWf2.release();
      await hWf1.release();
      await hEmit.release();
    });
  });

  it("asks approval under read-only and keeps all-scoped tools across session close/reopen while dropping session-scoped ones", async () => {
    await withFauxEnv(
      [
        { tool_calls: [{ name: "all_tool", arguments: {} }, { name: "sess_tool", arguments: {} }] },
        { text: "before-close" },
        { tool_calls: [{ name: "all_tool", arguments: {} }, { name: "sess_tool", arguments: {} }] },
        { text: "after-reopen" },
      ],
      {},
      async ({ mareBin, home, cwd, env }) => {
        const approvals: Array<{ tool?: string | null; unconfined?: boolean }> = [];
        const calls: string[] = [];
        await using mare = await Mare.spawn({
          mareBin,
          home,
          cwd,
          env,
          model: "faux/echo",
          permission: "read-only",
          approvalPolicy: "ask",
          persist: true,
          args: ["--clean"],
          onApproval: async (req) => {
            approvals.push({ tool: req.tool, unconfined: req.unconfined });
            return { decision: "allow" };
          },
        });

        await mare.tool({
          name: "all_tool",
          description: "Client-wide tool",
          sideEffect: "read",
          parameters: { type: "object" },
          execute: () => {
            calls.push("all");
            return "all-ok";
          },
        });
        const s1 = await mare.startSession({ name: "reopen" });
        const sid = s1.id;
        await s1.tool({
          name: "sess_tool",
          description: "Session-only tool",
          sideEffect: "read",
          parameters: { type: "object" },
          execute: () => {
            calls.push("sess");
            return "sess-ok";
          },
        });

        await s1.run("first");
        assert.deepEqual(calls, ["all", "sess"]);
        assert.equal(approvals.every((a) => a.unconfined === true), true);

        await s1.close();
        calls.length = 0;
        const s2 = await mare.resumeSession(sid);
        await s2.run("second");
        assert.deepEqual(calls, ["all"]);
      },
    );
  });

  it("runs examples/tools-and-hooks.ts against a real mare binary", async () => {
    const examplePath = resolve(HERE, "../examples/tools-and-hooks.js");
    await withFauxEnv(
      [
        { tool_calls: [{ name: "echo_note", arguments: { note: "hello" } }] },
        { text: "example-finished" },
      ],
      {},
      async ({ mareBin, home, cwd, env }) => {
        const { stdout } = await execFileAsync(process.execPath, [examplePath], {
          cwd,
          env: {
            ...env,
            MARE_BIN: mareBin,
            MARE_HOME: home,
          } as NodeJS.ProcessEnv,
        });
        assert.match(stdout, /example-finished/);
      },
    );
  });
});
