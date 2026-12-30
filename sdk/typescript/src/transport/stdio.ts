import { spawn, type ChildProcessByStdio } from "node:child_process";
import { isAbsolute, resolve } from "node:path";
import type { Readable, Writable } from "node:stream";
import { TransportClosedError } from "../errors.js";
import type { Transport, TransportCloseInfo } from "./types.js";

const STDERR_TAIL_BYTES = 64 * 1024;
const DEFAULT_SHUTDOWN_TIMEOUT_MS = 1000;
const DEFAULT_KILL_TIMEOUT_MS = 1000;
const EXIT_WAIT_ON_EOF_MS = 500;

export interface StdioLaunchOptions {
  mareBin?: string;
  cwd?: string;
  home?: string;
  env?: Record<string, string | undefined>;
  args?: readonly string[];
  model?: string;
  permission?: string;
  approvalPolicy?: string;
  trust?: boolean;
  persist?: boolean;
  set?: Record<string, string>;
  shutdownTimeoutMs?: number;
  killTimeoutMs?: number;
}

function hasPathSeparator(value: string): boolean {
  return value.includes("/") || value.includes("\\") || isAbsolute(value);
}

export function resolveMareBin(mareBin?: string): string {
  const chosen =
    mareBin && mareBin.length > 0
      ? mareBin
      : process.env.MARE_BIN && process.env.MARE_BIN.length > 0
        ? process.env.MARE_BIN
        : "mare";
  return hasPathSeparator(chosen) ? resolve(chosen) : chosen;
}

export function buildMareArgs(options: StdioLaunchOptions): string[] {
  const args: string[] = ["--rpc"];
  if (options.cwd !== undefined) {
    args.push("-C", resolve(options.cwd));
  }
  if (options.model !== undefined) {
    args.push("--model", options.model);
  }
  if (options.permission !== undefined) {
    args.push("--permission", options.permission);
  }
  if (options.approvalPolicy !== undefined) {
    args.push("--approval-policy", options.approvalPolicy);
  }
  if (options.trust === true) {
    args.push("--trust");
  } else if (options.trust === false) {
    args.push("--no-trust");
  }
  if (options.persist === false) {
    args.push("--no-session");
  }
  if (options.set !== undefined) {
    for (const [key, value] of Object.entries(options.set)) {
      args.push("--set", `${key}=${value}`);
    }
  }
  if (options.args !== undefined && options.args.length > 0) {
    args.push(...options.args);
  }
  return args;
}

export function buildChildEnv(options: StdioLaunchOptions): NodeJS.ProcessEnv {
  const env: NodeJS.ProcessEnv =
    options.env !== undefined ? { ...options.env } : { ...process.env };
  if (options.home !== undefined) {
    env.MARE_HOME = resolve(options.home);
  }
  return env;
}

class TailBuffer {
  private buf: Buffer = Buffer.alloc(0);

  constructor(private readonly maxBytes: number) {}

  push(chunk: Buffer): void {
    if (chunk.length === 0) return;
    if (chunk.length >= this.maxBytes) {
      this.buf = Buffer.from(chunk.subarray(chunk.length - this.maxBytes));
      return;
    }
    const combined = this.buf.length === 0 ? chunk : Buffer.concat([this.buf, chunk]);
    if (combined.length > this.maxBytes) {
      this.buf = Buffer.from(combined.subarray(combined.length - this.maxBytes));
    } else {
      this.buf = Buffer.from(combined);
    }
  }

  toString(): string {
    return this.buf.toString("utf8");
  }
}

export class StdioTransport implements Transport {
  private readonly child: ChildProcessByStdio<Writable, Readable, Readable>;
  private readonly messageListeners = new Set<(line: string) => void>();
  private readonly closeListeners = new Set<(info: TransportCloseInfo) => void>();
  private readonly stderrTail = new TailBuffer(STDERR_TAIL_BYTES);
  private readonly shutdownTimeoutMs: number;
  private readonly killTimeoutMs: number;

  private lineRemainder = Buffer.alloc(0);
  private stdoutClosed = false;
  private stdinClosed = false;
  private exited = false;
  private childClosed = false;
  private closeScheduled = false;
  private closeEmitted = false;
  private exitCode: number | null = null;
  private exitSignal: NodeJS.Signals | null = null;
  private spawnError: Error | undefined;
  private closePromise: Promise<void> | undefined;
  private readonly exitPromise: Promise<void>;
  private resolveExit!: () => void;
  private readonly childClosePromise: Promise<void>;
  private resolveChildClose!: () => void;

  constructor(options: StdioLaunchOptions = {}) {
    this.shutdownTimeoutMs = options.shutdownTimeoutMs ?? DEFAULT_SHUTDOWN_TIMEOUT_MS;
    this.killTimeoutMs = options.killTimeoutMs ?? DEFAULT_KILL_TIMEOUT_MS;
    this.exitPromise = new Promise<void>((resolve) => {
      this.resolveExit = resolve;
    });
    this.childClosePromise = new Promise<void>((resolve) => {
      this.resolveChildClose = resolve;
    });

    const command = resolveMareBin(options.mareBin);
    const args = buildMareArgs(options);
    const env = buildChildEnv(options);
    const childCwd = options.cwd !== undefined ? resolve(options.cwd) : undefined;

    this.child = spawn(command, args, {
      stdio: ["pipe", "pipe", "pipe"],
      cwd: childCwd,
      env,
      windowsHide: true,
      // Keep mare in its own process group on POSIX so terminal Ctrl+C lets a host
      // handling SIGINT cancel the turn instead of killing mare.
      detached: process.platform !== "win32",
    });

    this.child.stdin.on("error", () => {
      this.stdinClosed = true;
    });
    this.child.stderr.on("data", (chunk: Buffer) => {
      this.stderrTail.push(chunk);
    });
    this.child.stderr.on("error", () => {
      // Ignore stderr stream errors during shutdown.
    });

    this.child.stdout.on("data", (chunk: Buffer) => {
      this.onStdoutChunk(chunk);
    });
    this.child.stdout.on("error", (err: Error) => {
      this.stdoutClosed = true;
      this.scheduleClose({ error: err });
    });
    this.child.stdout.on("end", () => {
      this.flushRemainder();
      this.stdoutClosed = true;
      this.scheduleClose({ reason: "stdout closed" });
    });
    this.child.stdout.on("close", () => {
      if (!this.stdoutClosed) {
        this.flushRemainder();
        this.stdoutClosed = true;
        this.scheduleClose({ reason: "stdout closed" });
      }
    });

    this.child.once("error", (err: Error) => {
      this.spawnError = err;
      this.stdinClosed = true;
      this.stdoutClosed = true;
      this.exited = true;
      this.childClosed = true;
      this.resolveExit();
      this.resolveChildClose();
      this.emitClose({ error: err });
    });
    this.child.once("exit", (code, signal) => {
      this.exitCode = code;
      this.exitSignal = signal;
      this.exited = true;
      this.stdinClosed = true;
      this.resolveExit();
    });
    this.child.once("close", (code, signal) => {
      if (!this.exited) {
        this.exitCode = code;
        this.exitSignal = signal;
        this.exited = true;
        this.resolveExit();
      }
      this.childClosed = true;
      this.resolveChildClose();
      this.flushRemainder();
      this.stdoutClosed = true;
      this.emitClose({ reason: "process exited" });
    });
  }

  get pid(): number | undefined {
    return this.child.pid;
  }

  send(line: string): void {
    if (
      this.exited ||
      this.stdoutClosed ||
      this.stdinClosed ||
      this.child.stdin.destroyed ||
      !this.child.stdin.writable
    ) {
      throw new TransportClosedError("transport is closed", {
        stderrTail: this.stderrTail.toString() || undefined,
        exitCode: this.exitCode,
        signal: this.exitSignal,
        cause: this.spawnError,
      });
    }
    this.child.stdin.write(`${line}\n`);
  }

  onMessage(listener: (line: string) => void): () => void {
    this.messageListeners.add(listener);
    return () => {
      this.messageListeners.delete(listener);
    };
  }

  onClose(listener: (info: TransportCloseInfo) => void): () => void {
    this.closeListeners.add(listener);
    if (this.closeEmitted) {
      listener(this.makeCloseInfo());
    }
    return () => {
      this.closeListeners.delete(listener);
    };
  }

  close(): Promise<void> {
    if (!this.closePromise) {
      this.closePromise = this.runCloseLadder();
    }
    return this.closePromise;
  }

  private onStdoutChunk(chunk: Buffer): void {
    const data = this.lineRemainder.length === 0 ? chunk : Buffer.concat([this.lineRemainder, chunk]);
    const lines: string[] = [];
    let start = 0;
    while (true) {
      const idx = data.indexOf(0x0a, start);
      if (idx === -1) break;
      let end = idx;
      if (end > start && data[end - 1] === 0x0d) {
        end -= 1;
      }
      if (end > start) {
        lines.push(data.subarray(start, end).toString("utf8"));
      }
      start = idx + 1;
    }
    this.lineRemainder = start < data.length ? Buffer.from(data.subarray(start)) : Buffer.alloc(0);
    for (const line of lines) {
      this.emitMessage(line);
    }
  }

  private flushRemainder(): void {
    if (this.lineRemainder.length === 0) return;
    let data = this.lineRemainder;
    this.lineRemainder = Buffer.alloc(0);
    if (data[data.length - 1] === 0x0d) {
      data = data.subarray(0, data.length - 1);
    }
    if (data.length > 0) {
      this.emitMessage(data.toString("utf8"));
    }
  }

  private emitMessage(line: string): void {
    for (const listener of [...this.messageListeners]) {
      try {
        listener(line);
      } catch (err) {
        queueMicrotask(() => {
          throw err;
        });
      }
    }
  }

  private makeCloseInfo(overrides?: Partial<TransportCloseInfo>): TransportCloseInfo {
    const tail = this.stderrTail.toString();
    return {
      reason: overrides?.reason,
      exitCode: this.exitCode,
      signal: this.exitSignal,
      stderrTail: tail.length > 0 ? tail : undefined,
      error: overrides?.error ?? this.spawnError,
    };
  }

  private scheduleClose(overrides?: Partial<TransportCloseInfo>): void {
    if (this.closeEmitted || this.closeScheduled) return;
    this.closeScheduled = true;
    if (this.childClosed) {
      this.emitClose(overrides);
      return;
    }
    const timer = setTimeout(() => {
      this.emitClose(overrides);
    }, EXIT_WAIT_ON_EOF_MS);
    timer.unref();
    this.childClosePromise.then(() => {
      clearTimeout(timer);
      this.emitClose(overrides);
    });
  }

  private emitClose(overrides?: Partial<TransportCloseInfo>): void {
    if (this.closeEmitted) return;
    this.closeEmitted = true;
    const info = this.makeCloseInfo(overrides);
    for (const listener of this.closeListeners) {
      listener(info);
    }
  }

  private waitForExit(timeoutMs: number): Promise<boolean> {
    if (this.exited) return Promise.resolve(true);
    return new Promise<boolean>((resolve) => {
      const timer = setTimeout(() => {
        resolve(this.exited);
      }, Math.max(0, timeoutMs));
      timer.unref();
      this.exitPromise.then(() => {
        clearTimeout(timer);
        resolve(true);
      });
    });
  }

  private signalProcessTree(sig: NodeJS.Signals): void {
    if (this.exited) return;
    if (process.platform !== "win32" && this.child.pid !== undefined) {
      try {
        process.kill(-this.child.pid, sig);
        return;
      } catch {
        // Fall through to signalling the direct child if group kill fails.
      }
    }
    try {
      this.child.kill(sig);
    } catch {
      // Process may have exited between the check and signal.
    }
  }

  private async runCloseLadder(): Promise<void> {
    if (!this.exited) {
      this.stdinClosed = true;
      if (!this.child.stdin.destroyed && this.child.stdin.writable) {
        this.child.stdin.end();
      }
      if (await this.waitForExit(this.shutdownTimeoutMs)) {
        return;
      }
      if (process.platform !== "win32" && !this.exited) {
        this.signalProcessTree("SIGTERM");
        if (await this.waitForExit(this.killTimeoutMs)) {
          return;
        }
      }
      if (!this.exited) {
        this.signalProcessTree("SIGKILL");
        await this.waitForExit(this.killTimeoutMs);
      }
    }
  }
}
