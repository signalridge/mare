"""Transport protocol and stdio subprocess transport for mare --rpc."""

from __future__ import annotations

import asyncio
import os
import shutil
import signal
import subprocess
import sys
from collections.abc import Awaitable, Callable, Mapping, Sequence
from dataclasses import dataclass
from typing import Any, Protocol

from .errors import TransportClosedError

STDERR_TAIL_BYTES = 64 * 1024
MAX_LINE_BYTES = 64 * 1024 * 1024
READ_CHUNK_BYTES = 64 * 1024
STDERR_CHUNK_BYTES = 16 * 1024
DEFAULT_SHUTDOWN_TIMEOUT_MS = 1000
DEFAULT_KILL_TIMEOUT_MS = 1000
EXIT_WAIT_ON_EOF_S = 0.5


@dataclass(slots=True)
class TransportCloseInfo:
    """Metadata emitted when a transport closes."""

    reason: str | None = None
    exit_code: int | None = None
    signal: int | None = None
    stderr_tail: str | None = None
    error: BaseException | None = None


class Transport(Protocol):
    """Minimal line-oriented transport contract used by JsonRpcConnection."""

    def send(self, line: str) -> None | Awaitable[None]: ...

    def on_message(self, listener: Callable[[str], None]) -> Callable[[], None]: ...

    def on_close(self, listener: Callable[[TransportCloseInfo], None]) -> Callable[[], None]: ...

    async def close(self) -> None: ...


@dataclass(slots=True)
class StdioLaunchOptions:
    """Launch options mapped directly onto `mare --rpc` flags and environment."""

    mare_bin: str | None = None
    cwd: str | None = None
    home: str | None = None
    env: Mapping[str, str] | None = None
    args: Sequence[str] | None = None
    model: str | None = None
    permission: str | None = None
    approval_policy: str | None = None
    trust: bool | None = None
    persist: bool | None = None
    set_options: Mapping[str, str] | None = None
    shutdown_timeout_ms: int = DEFAULT_SHUTDOWN_TIMEOUT_MS
    kill_timeout_ms: int = DEFAULT_KILL_TIMEOUT_MS


def _has_path_sep(path: str) -> bool:
    return (
        os.sep in path
        or (os.altsep is not None and os.altsep in path)
        or os.path.isabs(path)
    )


def resolve_mare_bin(mare_bin: str | None = None) -> str:
    """Resolve the mare executable: explicit `mare_bin`, `$MARE_BIN`, then `mare` on `PATH`.

    Relative paths containing a separator (for example `./target/debug/mare`) are resolved
    against the caller's working directory so a child `cwd` option does not break lookup.
    """
    if mare_bin:
        return os.path.abspath(mare_bin) if _has_path_sep(mare_bin) else mare_bin
    from_env = os.environ.get("MARE_BIN")
    if from_env:
        return os.path.abspath(from_env) if _has_path_sep(from_env) else from_env
    return "mare.exe" if sys.platform == "win32" else "mare"


def build_mare_args(options: StdioLaunchOptions) -> list[str]:
    """Build CLI flags for `mare --rpc`."""
    args: list[str] = ["--rpc"]
    if options.cwd is not None:
        args.extend(["-C", os.path.abspath(options.cwd)])
    if options.model is not None:
        args.extend(["--model", options.model])
    if options.permission is not None:
        args.extend(["--permission", options.permission])
    if options.approval_policy is not None:
        args.extend(["--approval-policy", options.approval_policy])
    if options.trust is True:
        args.append("--trust")
    elif options.trust is False:
        args.append("--no-trust")
    if options.persist is False:
        args.append("--no-session")
    if options.set_options is not None:
        for key, value in options.set_options.items():
            args.extend(["--set", f"{key}={value}"])
    if options.args:
        args.extend(options.args)
    return args


def build_child_env(options: StdioLaunchOptions) -> dict[str, str]:
    """Return the child environment; explicit `env` replaces the inherited environment."""
    env = dict(options.env) if options.env is not None else dict(os.environ)
    if options.home is not None:
        env["MARE_HOME"] = os.path.abspath(options.home)
    return env


def _locate_executable(command: str, env: Mapping[str, str]) -> str:
    """Resolve bare command names against the child's PATH so missing binaries fail cleanly."""
    if os.path.dirname(command):
        return command
    path_env = env.get("PATH")
    found = shutil.which(command, path=path_env)
    return found if found is not None else command


class _TailBuffer:
    """Bounded byte tail buffer that preserves the most recent `max_bytes` bytes."""

    def __init__(self, max_bytes: int) -> None:
        self._max_bytes = max_bytes
        self._buf = bytearray()

    def push(self, chunk: bytes) -> None:
        if not chunk:
            return
        if len(chunk) >= self._max_bytes:
            self._buf = bytearray(chunk[-self._max_bytes :])
            return
        self._buf.extend(chunk)
        overflow = len(self._buf) - self._max_bytes
        if overflow > 0:
            del self._buf[:overflow]

    def text(self) -> str:
        return self._buf.decode("utf-8", errors="replace")


def _extract_exit_info(returncode: int | None) -> tuple[int | None, int | None]:
    if returncode is None:
        return None, None
    if sys.platform != "win32" and returncode < 0:
        return None, -returncode
    return returncode, None


class StdioTransport:
    """Asyncio subprocess transport speaking newline-delimited JSON-RPC over stdio."""

    def __init__(
        self,
        proc: asyncio.subprocess.Process,
        *,
        shutdown_timeout_ms: int = DEFAULT_SHUTDOWN_TIMEOUT_MS,
        kill_timeout_ms: int = DEFAULT_KILL_TIMEOUT_MS,
    ) -> None:
        self._proc = proc
        self._shutdown_timeout_s = max(0.0, shutdown_timeout_ms / 1000.0)
        self._kill_timeout_s = max(0.0, kill_timeout_ms / 1000.0)
        self._message_listeners: list[Callable[[str], None]] = []
        self._close_listeners: list[Callable[[TransportCloseInfo], None]] = []
        self._stderr_tail = _TailBuffer(STDERR_TAIL_BYTES)
        self._stdout_closed = False
        self._stdin_closed = False
        self._close_emitted = False
        self._closing = False
        self._exit_code: int | None = None
        self._exit_signal: int | None = None
        self._close_task: asyncio.Task[None] | None = None
        self._loop = asyncio.get_running_loop()

        self._stdout_task = self._loop.create_task(self._read_stdout())
        self._stderr_task = self._loop.create_task(self._read_stderr())
        self._wait_task = self._loop.create_task(self._watch_exit())
        for task in (self._stdout_task, self._stderr_task, self._wait_task):
            task.add_done_callback(self._consume_task_exception)

    @classmethod
    async def spawn(cls, options: StdioLaunchOptions | None = None) -> StdioTransport:
        """Spawn `mare --rpc` as a child process and start reading stdout and stderr."""
        opts = options or StdioLaunchOptions()
        command = resolve_mare_bin(opts.mare_bin)
        args = build_mare_args(opts)
        env = build_child_env(opts)
        executable = _locate_executable(command, env)
        child_cwd = os.path.abspath(opts.cwd) if opts.cwd is not None else None

        spawn_kwargs: dict[str, Any] = {
            "stdin": asyncio.subprocess.PIPE,
            "stdout": asyncio.subprocess.PIPE,
            "stderr": asyncio.subprocess.PIPE,
            "cwd": child_cwd,
            "env": env,
        }
        if sys.platform == "win32":
            spawn_kwargs["creationflags"] = subprocess.CREATE_NEW_PROCESS_GROUP
        else:
            spawn_kwargs["start_new_session"] = True

        try:
            proc = await asyncio.create_subprocess_exec(
                executable,
                *args,
                **spawn_kwargs,
            )
        except OSError as exc:
            detail = exc.strerror or type(exc).__name__
            raise TransportClosedError(
                f"failed to start mare binary ({command}): {detail}",
                cause=exc,
            ) from exc

        return cls(
            proc,
            shutdown_timeout_ms=opts.shutdown_timeout_ms,
            kill_timeout_ms=opts.kill_timeout_ms,
        )

    @property
    def pid(self) -> int | None:
        return self._proc.pid

    def send(self, line: str) -> None:
        if (
            self._proc.returncode is not None
            or self._stdout_closed
            or self._stdin_closed
            or self._proc.stdin is None
            or self._proc.stdin.is_closing()
        ):
            raise TransportClosedError(
                "transport is closed",
                stderr_tail=self._stderr_tail.text() or None,
                exit_code=self._exit_code,
                signal=self._exit_signal,
            )
        encoded = line.encode("utf-8")
        if len(encoded) > MAX_LINE_BYTES:
            raise TransportClosedError(
                f"outgoing JSON-RPC line exceeded {MAX_LINE_BYTES} byte limit"
            )
        try:
            self._proc.stdin.write(encoded + b"\n")
        except (BrokenPipeError, ConnectionResetError, OSError, RuntimeError) as exc:
            self._stdin_closed = True
            raise TransportClosedError(
                "transport is closed",
                stderr_tail=self._stderr_tail.text() or None,
                exit_code=self._exit_code,
                signal=self._exit_signal,
                cause=exc,
            ) from exc

    def on_message(self, listener: Callable[[str], None]) -> Callable[[], None]:
        self._message_listeners.append(listener)

        def off() -> None:
            try:
                self._message_listeners.remove(listener)
            except ValueError:
                pass

        return off

    def on_close(self, listener: Callable[[TransportCloseInfo], None]) -> Callable[[], None]:
        self._close_listeners.append(listener)
        if self._close_emitted:
            listener(self._make_close_info())

        def off() -> None:
            try:
                self._close_listeners.remove(listener)
            except ValueError:
                pass

        return off

    async def close(self) -> None:
        """Close stdin and reap the child process cleanly; idempotent and safe to share."""
        if self._close_task is None:
            self._closing = True
            self._close_task = self._loop.create_task(self._run_close_ladder())
            self._close_task.add_done_callback(self._consume_task_exception)
        await asyncio.shield(self._close_task)

    def __del__(self) -> None:
        try:
            if self._proc.returncode is None:
                self._proc.kill()
        except Exception:
            pass

    @staticmethod
    def _consume_task_exception(task: asyncio.Task[None]) -> None:
        if task.cancelled():
            return
        task.exception()

    async def _read_stderr(self) -> None:
        stream = self._proc.stderr
        if stream is None:
            return
        try:
            while True:
                chunk = await stream.read(STDERR_CHUNK_BYTES)
                if not chunk:
                    break
                self._stderr_tail.push(chunk)
        except asyncio.CancelledError:
            raise
        except Exception:
            return

    async def _read_stdout(self) -> None:
        stream = self._proc.stdout
        if stream is None:
            self._stdout_closed = True
            return
        buf = bytearray()
        close_reason = "stdout closed"
        close_error: BaseException | None = None
        try:
            while True:
                chunk = await stream.read(READ_CHUNK_BYTES)
                if not chunk:
                    break
                start = 0
                while True:
                    idx = chunk.find(b"\n", start)
                    if idx == -1:
                        break
                    segment = chunk[start:idx]
                    if buf:
                        buf.extend(segment)
                        raw_line = bytes(buf)
                        buf.clear()
                    else:
                        raw_line = segment
                    if len(raw_line) > MAX_LINE_BYTES:
                        close_error = TransportClosedError(
                            f"incoming JSON-RPC line exceeded {MAX_LINE_BYTES} byte limit"
                        )
                        self._stdout_closed = True
                        return
                    if raw_line.endswith(b"\r"):
                        raw_line = raw_line[:-1]
                    if raw_line:
                        try:
                            text = raw_line.decode("utf-8")
                        except UnicodeDecodeError as exc:
                            close_error = TransportClosedError(
                                "received invalid UTF-8 JSON-RPC message",
                                cause=exc,
                            )
                            self._stdout_closed = True
                            return
                        self._emit_message(text)
                    start = idx + 1
                if start < len(chunk):
                    tail = chunk[start:]
                    if len(buf) + len(tail) > MAX_LINE_BYTES:
                        close_error = TransportClosedError(
                            f"incoming JSON-RPC line exceeded {MAX_LINE_BYTES} byte limit"
                        )
                        self._stdout_closed = True
                        return
                    buf.extend(tail)
            if buf:
                raw_line = bytes(buf)
                buf.clear()
                if raw_line.endswith(b"\r"):
                    raw_line = raw_line[:-1]
                if raw_line:
                    try:
                        text = raw_line.decode("utf-8")
                    except UnicodeDecodeError as exc:
                        close_error = TransportClosedError(
                            "received invalid UTF-8 JSON-RPC message",
                            cause=exc,
                        )
                    else:
                        self._emit_message(text)
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            close_error = exc
        finally:
            self._stdout_closed = True
            if not self._closing:
                # Give process exit and stderr draining a brief bounded window.
                await self._await_exit_and_stderr(EXIT_WAIT_ON_EOF_S)
                self._emit_close(reason=close_reason, error=close_error)

    async def _watch_exit(self) -> None:
        try:
            rc = await self._proc.wait()
            self._exit_code, self._exit_signal = _extract_exit_info(rc)
            self._stdin_closed = True
        except asyncio.CancelledError:
            raise
        except Exception:
            pass

    async def _await_exit_and_stderr(self, timeout_s: float) -> None:
        pending = [t for t in (self._wait_task, self._stderr_task) if not t.done()]
        if not pending:
            return
        try:
            await asyncio.wait(pending, timeout=timeout_s)
        except asyncio.CancelledError:
            raise

    def _emit_message(self, line: str) -> None:
        for listener in list(self._message_listeners):
            try:
                listener(line)
            except Exception as exc:
                self._loop.call_exception_handler(
                    {"message": "unhandled exception in transport message listener", "exception": exc}
                )

    def _make_close_info(
        self,
        *,
        reason: str | None = None,
        error: BaseException | None = None,
    ) -> TransportCloseInfo:
        if self._exit_code is None and self._exit_signal is None and self._proc.returncode is not None:
            self._exit_code, self._exit_signal = _extract_exit_info(self._proc.returncode)
        tail = self._stderr_tail.text()
        return TransportCloseInfo(
            reason=reason,
            exit_code=self._exit_code,
            signal=self._exit_signal,
            stderr_tail=tail or None,
            error=error,
        )

    def _emit_close(
        self,
        *,
        reason: str | None = None,
        error: BaseException | None = None,
    ) -> None:
        if self._close_emitted:
            return
        self._close_emitted = True
        info = self._make_close_info(reason=reason, error=error)
        for listener in list(self._close_listeners):
            try:
                listener(info)
            except Exception as exc:
                self._loop.call_exception_handler(
                    {"message": "unhandled exception in transport close listener", "exception": exc}
                )

    def _close_stdin(self) -> None:
        self._stdin_closed = True
        stdin = self._proc.stdin
        if stdin is None:
            return
        try:
            if not stdin.is_closing():
                stdin.close()
        except (BrokenPipeError, ConnectionResetError, OSError, RuntimeError):
            pass

    async def _wait_exit(self, timeout_s: float) -> bool:
        if self._proc.returncode is not None:
            self._exit_code, self._exit_signal = _extract_exit_info(self._proc.returncode)
            return True
        if timeout_s <= 0:
            return False
        try:
            await asyncio.wait_for(asyncio.shield(self._wait_task), timeout=timeout_s)
            return True
        except TimeoutError:
            return self._proc.returncode is not None

    def _signal_process_tree(self, sig: int) -> None:
        if self._proc.returncode is not None:
            return
        pid = self._proc.pid
        if sys.platform != "win32" and pid is not None:
            try:
                os.killpg(pid, sig)
                return
            except ProcessLookupError:
                return
            except PermissionError:
                pass
        try:
            if sig == signal.SIGTERM:
                self._proc.terminate()
            else:
                self._proc.kill()
        except ProcessLookupError:
            pass

    async def _run_close_ladder(self) -> None:
        self._close_stdin()
        if not await self._wait_exit(self._shutdown_timeout_s):
            if sys.platform != "win32" and self._proc.returncode is None:
                self._signal_process_tree(signal.SIGTERM)
                await self._wait_exit(self._kill_timeout_s)
            if self._proc.returncode is None:
                self._signal_process_tree(signal.SIGKILL)
                await self._wait_exit(self._kill_timeout_s)

        # Ensure reader tasks and exit waiter finish so no pending task leaks at loop end.
        await self._await_exit_and_stderr(EXIT_WAIT_ON_EOF_S)
        for task in (self._stdout_task, self._stderr_task, self._wait_task):
            if not task.done():
                task.cancel()
        await asyncio.gather(
            self._stdout_task,
            self._stderr_task,
            self._wait_task,
            return_exceptions=True,
        )
        self._emit_close(reason="process exited")
