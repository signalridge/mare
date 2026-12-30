import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { Mare, MareRpcError, type TurnEvent } from "../src/index.js";

const execFileAsync = promisify(execFile);

const HERE = dirname(fileURLToPath(import.meta.url));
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
  fn: (ctx: {
    mareBin: string;
    home: string;
    cwd: string;
    env: Record<string, string | undefined>;
  }) => Promise<void>,
): Promise<void> {
  const dir = makeTempDir("mare-sdk-p2-");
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

describe("mare binary P2 streaming and session ops integration", () => {
  it("streams two sessions concurrently while creating a third mid-stream without mixing", async () => {
    const turns = [
      { text: "one-".repeat(80), delay_ms: 80 },
      { text: "two-".repeat(80), delay_ms: 80 },
      { text: "three", delay_ms: 10 },
    ];
    await withFauxEnv(turns, async ({ mareBin, home, cwd, env }) => {
      await using mare = await Mare.spawn({
        mareBin,
        home,
        cwd,
        env,
        model: "faux/echo",
        persist: false,
        args: ["--clean"],
      });

      const s1 = await mare.startSession({ name: "s1" });
      const s2 = await mare.startSession({ name: "s2" });

      const t1 = await s1.stream("first");
      const t2 = await s2.stream("second");
      const s3 = await mare.startSession({ name: "s3" });
      const t3 = await s3.stream("third");

      const collect = async (handle: typeof t1): Promise<TurnEvent[]> => {
        const out: TurnEvent[] = [];
        for await (const item of handle) out.push(item);
        return out;
      };

      const [e1, e2, e3] = await Promise.all([collect(t1), collect(t2), collect(t3)]);
      const [r1, r2, r3] = await Promise.all([t1.wait(), t2.wait(), t3.wait()]);

      assert.equal(r1.status, "completed");
      assert.equal(r2.status, "completed");
      assert.equal(r3.status, "completed");

      assert.equal(e1.every((e) => e.type === "lagged" || e.session_id === s1.id), true);
      assert.equal(e2.every((e) => e.type === "lagged" || e.session_id === s2.id), true);
      assert.equal(e3.every((e) => e.type === "lagged" || e.session_id === s3.id), true);
      assert.equal(e1[e1.length - 1]?.type, "turn/completed");
      assert.equal(e2[e2.length - 1]?.type, "turn/completed");
      assert.equal(e3[e3.length - 1]?.type, "turn/completed");
    });
  });

  it("supports steer, cancel, and queued prompt follow-through on real mare", async () => {
    const turns = [
      { text: "a".repeat(200), delay_ms: 120 },
      { text: "after-steer", delay_ms: 10 },
      { text: "b".repeat(200), delay_ms: 120 },
      { text: "queued-reply", delay_ms: 10 },
    ];
    await withFauxEnv(turns, async ({ mareBin, home, cwd, env }) => {
      await using mare = await Mare.spawn({
        mareBin,
        home,
        cwd,
        env,
        model: "faux/echo",
        persist: false,
        args: ["--clean"],
      });

      const s = await mare.startSession({ name: "controls" });

      // Steer during a running turn.
      const t1 = await s.stream("start");
      const steerRes = await t1.steer("adjust course");
      assert.equal(typeof steerRes.input_id, "string");
      const r1 = await t1.wait();
      assert.equal(r1.status, "completed");

      // Queued prompt while busy follows through to its real turn.
      const t2 = await s.stream("long-turn");
      const tQueued = await s.stream("follow-up", { whenBusy: "queue" });
      assert.equal(tQueued.status, "queued");

      const queuedEvents: TurnEvent[] = [];
      const qIter = (async () => {
        for await (const item of tQueued) queuedEvents.push(item);
      })();

      const [r2, rq] = await Promise.all([t2.wait(), tQueued.wait()]);
      await qIter;
      assert.equal(r2.status, "completed");
      assert.equal(rq.status, "completed");
      assert.ok(tQueued.turnId);
      assert.equal(rq.turn_id, tQueued.turnId);
      assert.equal(queuedEvents[queuedEvents.length - 1]?.type, "turn/completed");

      // Late join on ended and non-existent turns against real mare.
      const ended = s.turn(t2.turnId!);
      const endedEvents: TurnEvent[] = [];
      for await (const item of ended) endedEvents.push(item);
      assert.equal(endedEvents.length, 0);
      assert.equal((await ended.wait()).turn_id, t2.turnId);

      const missing = s.turn("no-such-turn-id");
      await assert.rejects(async () => {
        for await (const item of missing) void item;
      }, MareRpcError);

      // Cancel a slow turn cleanly.
      const tCancel = await s.stream("cancel-me");
      await tCancel.cancel();
      const rc = await tCancel.wait();
      assert.equal(rc.status, "cancelled");
    });
  });

  it("forks idempotently with request_id and passes through server errors on open archive/delete", async () => {
    await withFauxEnv([{ text: "hello" }, { text: "in-fork" }], async ({ mareBin, home, cwd, env }) => {
      await using mare = await Mare.spawn({
        mareBin,
        home,
        cwd,
        env,
        model: "faux/echo",
        persist: true,
        args: ["--clean"],
      });

      const s = await mare.startSession({ name: "origin" });
      await s.run("first");

      const f1 = await mare.forkSession(s.id, { requestId: "same-fork-id" });
      const f2 = await mare.forkSession(s.id, { requestId: "same-fork-id" });
      assert.equal(f1.id, f2.id);

      await f1.run("persist fork");
      const list = await mare.listSessions();
      assert.ok(list.data.some((row) => row.session_id === f1.id));

      await assert.rejects(
        mare.archiveSession(f1.id),
        (err: unknown) => err instanceof MareRpcError && err.dataCode === "session.active_session",
      );
      await assert.rejects(
        mare.deleteSession(f1.id),
        (err: unknown) => err instanceof MareRpcError && err.dataCode === "session.active_session",
      );

      await f1.close();
      await mare.archiveSession(f1.id);
      await mare.unarchiveSession(f1.id);
      await mare.deleteSession(f1.id);
    });
  });

  it("updates UI and elicitation capabilities dynamically against real mare", async () => {
    await withFauxEnv([{ text: "ok" }], async ({ mareBin, home, cwd, env }) => {
      await using mare = await Mare.spawn({
        mareBin,
        home,
        cwd,
        env,
        model: "faux/echo",
        persist: false,
        args: ["--clean"],
      });

      const s = await mare.startSession({ name: "caps" });
      mare.ui({
        select: async () => ({ index: 0 }),
        confirm: async () => ({ confirmed: true }),
      });
      mare.onElicitation(async () => ({ action: "decline" }));
      const r1 = await s.run("sync-on");
      assert.equal(r1.status, "completed");

      mare.ui({ select: undefined, confirm: undefined });
      mare.onElicitation(undefined);
      await s.setOptions({ effort: "low" });
      await s.setPermission("read-only");
    });
  });

  it("ends stream() cleanly via agent.wait when events filter omits turn/completed", { timeout: 20000 }, async () => {
    await withFauxEnv([{ text: "filtered-stream-output", delay_ms: 20 }], async ({ mareBin, home, cwd, env }) => {
      await using mare = await Mare.spawn({
        mareBin,
        home,
        cwd,
        env,
        model: "faux/echo",
        persist: false,
        args: ["--clean"],
        events: { include: ["item/delta"] },
      });

      const s = await mare.startSession({ name: "filtered" });
      const turn = await s.stream("hello");
      const seen: TurnEvent[] = [];
      for await (const item of turn) seen.push(item);

      assert.equal(seen.some((e) => e.type === "turn/completed"), false);
      assert.equal(seen.every((e) => e.type === "item/delta" || e.type === "lagged"), true);
      const result = await turn.wait();
      assert.equal(result.status, "completed");
      assert.equal(result.text, "filtered-stream-output");
    });
  });

  it("runs the stream-steer example end-to-end against faux", async () => {
    await withFauxEnv([{ text: "example streamed output" }], async ({ mareBin, home, cwd, env }) => {
      const examplePath = resolve(HERE, "../examples/stream-steer.js");
      const { stdout } = await execFileAsync(process.execPath, [examplePath, "hello"], {
        cwd,
        env: {
          ...env,
          MARE_BIN: mareBin,
          MARE_HOME: home,
          MARE_MODEL: "faux/echo",
        } as NodeJS.ProcessEnv,
      });
      assert.ok(stdout.includes("example streamed output"));
    });
  });
});
