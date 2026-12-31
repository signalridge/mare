import assert from "node:assert/strict";
import { execFile, spawn, type ChildProcess } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { Mare, TransportClosedError } from "../src/index.js";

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

async function withWebServer(
  turns: unknown[],
  fn: (ctx: {
    wsUrl: string;
    tokenFile: string;
    env: Record<string, string | undefined>;
    cwd: string;
  }) => Promise<void>,
): Promise<void> {
  const dir = makeTempDir("mare-sdk-ws-it-");
  const home = join(dir, "home");
  const cwd = join(dir, "work");
  const configDir = join(home, "config");
  const scriptPath = join(dir, "faux.json");
  mkdirSync(configDir, { recursive: true });
  mkdirSync(cwd, { recursive: true });
  writeFileSync(scriptPath, JSON.stringify(turns), "utf8");
  writeFileSync(
    join(configDir, "init.lua"),
    'mare.setup { webserver = { accept_partial = { "fs_host_protect" }, auto_install = false } }\n',
    "utf8",
  );

  const env: Record<string, string | undefined> = {
    ...process.env,
    MARE_HOME: home,
    MARE_OFFLINE: "1",
    MARE_TEST_OFFLINE: "1",
    MARE_FAUX_SCRIPT: scriptPath,
  };

  let child: ChildProcess | undefined;
  try {
    child = spawn(
      resolveTestMareBin(),
      ["--web", "--no-web-ui", "--web-listen", "127.0.0.1:0", "--model", "faux/echo", "--no-session", "-C", cwd],
      {
        stdio: ["pipe", "pipe", "pipe"],
        env: env as NodeJS.ProcessEnv,
      },
    );

    const { wsUrl, tokenFile } = await new Promise<{ wsUrl: string; tokenFile: string }>(
      (resolveReady, rejectReady) => {
        let stderr = "";
        let resolved = false;
        const timer = setTimeout(() => {
          if (!resolved) {
            resolved = true;
            rejectReady(new Error(`timed out waiting for mare --web banner; stderr:\n${stderr}`));
          }
        }, 15_000);
        timer.unref();

        child!.stderr!.on("data", (chunk: Buffer) => {
          stderr += chunk.toString("utf8");
          const wsMatch = /ws rpc:\s+(ws:\/\/127\.0\.0\.1:\d+\/rpc)/.exec(stderr);
          const tokMatch = /auth:\s+token file\s+(\S+)/.exec(stderr);
          if (!resolved && wsMatch?.[1] && tokMatch?.[1]) {
            resolved = true;
            clearTimeout(timer);
            resolveReady({ wsUrl: wsMatch[1], tokenFile: tokMatch[1] });
          }
        });
        child!.once("error", (err) => {
          if (!resolved) {
            resolved = true;
            clearTimeout(timer);
            rejectReady(err);
          }
        });
        child!.once("exit", (code, signal) => {
          if (!resolved) {
            resolved = true;
            clearTimeout(timer);
            rejectReady(
              new Error(`mare --web exited early (code=${code}, signal=${signal}); stderr:\n${stderr}`),
            );
          }
        });
      },
    );

    await fn({ wsUrl, tokenFile, env, cwd });
  } finally {
    if (child && child.exitCode === null) {
      child.stdin?.end();
      await new Promise<void>((resolveExit) => {
        const timer = setTimeout(() => {
          if (child!.exitCode === null) {
            child!.kill("SIGTERM");
          }
          resolveExit();
        }, 3000);
        timer.unref();
        child!.once("exit", () => {
          clearTimeout(timer);
          resolveExit();
        });
      });
    }
    rmSync(dir, { recursive: true, force: true });
  }
}

describe("mare --web WebSocket integration (offline)", () => {
  it("connects with header and query auth, isolates close() from other clients, and rejects wrong token", async () => {
    await withWebServer(
      [{ text: "ws-turn-1" }, { text: "ws-turn-2" }],
      async ({ wsUrl, tokenFile }) => {
        const wrongSecret = "wrong-token-value-never-leak";
        await assert.rejects(
          Mare.connect({ url: wsUrl, token: wrongSecret, connectTimeoutMs: 5000 }),
          (err: unknown) => {
            assert.ok(err instanceof TransportClosedError);
            assert.ok(!err.message.includes(wrongSecret));
            return true;
          },
        );

        const clientA = await Mare.connect({ url: wsUrl, tokenFile });
        const clientB = await Mare.connect({ url: wsUrl, tokenFile, authTransport: "query" });

        const sessionB = await clientB.startSession({ name: "survives-a-close" });
        const b1 = await sessionB.run("first from B");
        assert.equal(b1.status, "completed");
        assert.equal(b1.text, "ws-turn-1");

        const sessionA = await clientA.startSession({ name: "short-lived" });
        const resA = await sessionA.run("hello from A");
        assert.equal(resA.status, "completed");
        assert.equal(resA.text, "ws-turn-1");

        // Closing clientA must not stop the server or clientB's session.
        await clientA.close();
        const b2 = await sessionB.run("second from B");
        assert.equal(b2.status, "completed");
        assert.equal(b2.text, "ws-turn-2");
        await clientB.close();
      },
    );
  });

  it("runs examples/websocket-connect.ts against mare --web", async () => {
    const examplePath = resolve(HERE, "../examples/websocket-connect.js");
    await withWebServer([{ text: "ws-example-ok" }], async ({ wsUrl, tokenFile, env, cwd }) => {
      const { stdout } = await execFileAsync(process.execPath, [examplePath, "ping"], {
        cwd,
        env: {
          ...env,
          MARE_WS_URL: wsUrl,
          MARE_TOKEN_FILE: tokenFile,
        } as NodeJS.ProcessEnv,
      });
      assert.match(stdout, /ws-example-ok/);
    });
  });
});
