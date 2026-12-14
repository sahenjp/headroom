"""Explicit offline codec for a trusted read-only Linux Headroom installation."""
from __future__ import annotations

import hashlib
import json
import os
import re
import selectors
import stat
import subprocess
import sys
import time
from dataclasses import dataclass
from typing import Any

__all__ = ["bind_cli", "CodecError", "CodecUnavailable", "CodecLimit", "CodecTransport"]

_INPUT = 64 * 1024
_OUTPUT = 4 * 1024 * 1024
_PREFIX = b'{"format":"headroom.csv-schema/0.46.0:1","rows":'
_FACTOR_PREFIX = b'{"format":"headroom.csv-schema.factor/0.46.0:1","render":'


class CodecError(RuntimeError):
    """A setup or operational failure, never a decoder rejection."""


class CodecUnavailable(CodecError):
    """The pinned executable cannot be safely used on this installation."""


class CodecLimit(CodecError):
    """The request or result exceeds this local profile."""


class CodecTransport(CodecError):
    """No complete, valid protocol response was received."""


def _reject(_):
    raise CodecTransport()


def _object(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise CodecTransport()
    return result


def _rows(data):
    if (len(data) > _OUTPUT or not data.startswith(_PREFIX) or not data.endswith(b"}\n")
            or data.count(b"\n") != 1 or b"\r" in data):
        raise CodecTransport()
    body = data[len(_PREFIX):-2]
    if body == b"null":
        return None
    if not body.startswith(b"[") or not body.endswith(b"]"):
        raise CodecTransport()
    try:
        rows = json.loads(body.decode("utf-8"), object_pairs_hook=_object, parse_constant=_reject)
        if type(rows) is not list or any(type(item) is not dict for item in rows):
            raise CodecTransport()
        # json.loads accepts escaped lone surrogates. Rust strings cannot contain them.
        stack = [rows]
        while stack:
            item = stack.pop()
            if isinstance(item, str):
                item.encode("utf-8")
            elif isinstance(item, list):
                stack.extend(item)
            elif isinstance(item, dict):
                stack.extend(item)
                stack.extend(item.values())
    except (ValueError, RecursionError, OverflowError):
        raise CodecTransport() from None
    return rows


def _factor_limit(size):
    # At worst one JSON \u0000 escape per input byte, plus quotes, brace and LF.
    return len(_FACTOR_PREFIX) + size * 6 + 4


def _render(frame, source):
    if (len(frame) > _factor_limit(len(source)) or not frame.startswith(_FACTOR_PREFIX)
            or not frame.endswith(b'"}\n')):
        raise CodecTransport()
    body = frame[len(_FACTOR_PREFIX):-2]
    if not body.startswith(b'"'):
        raise CodecTransport()
    try:
        text = json.loads(body.decode("utf-8"))
        raw = text.encode("utf-8")
        if json.dumps(text, ensure_ascii=False).encode("utf-8") != body:
            raise CodecTransport()
    except (ValueError, RecursionError):
        raise CodecTransport() from None
    # Only the pinned Rust core decides semantic equivalence. A protocol
    # violation must never be mistaken for an ordinary unchanged result.
    if raw != source and not 0 < len(raw) < len(source):
        raise CodecTransport()
    return text


def _remaining(deadline):
    seconds = deadline - time.monotonic()
    if seconds <= 0:
        raise CodecTransport()
    return seconds


def _exchange(process, data, deadline, *, factor=False):
    limit = _factor_limit(len(data)) if factor else _OUTPUT
    # A child may close early. Never block writing before draining both output pipes.
    source = memoryview(data)
    reply = bytearray()
    with selectors.DefaultSelector() as events:
        for stream in (process.stdin, process.stdout, process.stderr):
            os.set_blocking(stream.fileno(), False)
            if stream is process.stdin and not source:
                stream.close()
            else:
                events.register(stream, selectors.EVENT_WRITE if stream is process.stdin
                                else selectors.EVENT_READ)
        while events.get_map():
            for key, _ in events.select(_remaining(deadline)):
                stream = key.fileobj
                try:
                    if stream is process.stdin:
                        n = os.write(key.fd, source)
                        if not n:
                            raise CodecTransport()
                        source = source[n:]
                        if not source:
                            events.unregister(stream)
                            stream.close()
                        continue
                    size = 4096 if stream is process.stderr else min(65536, limit + 1 - len(reply))
                    block = os.read(key.fd, size)
                except BlockingIOError:
                    continue
                if not block:
                    events.unregister(stream)
                elif stream is process.stderr or len(reply) + len(block) > limit:
                    raise CodecTransport()
                else:
                    reply.extend(block)
    status = process.wait(timeout=_remaining(deadline))
    if status == 3 and not reply:
        raise CodecLimit()
    if status != 0:
        raise CodecTransport()
    return _render(bytes(reply), data) if factor else _rows(bytes(reply))


def _open_binary(path, pin):
    # The operator controls the immutable installation and the independent pin.
    # Hold the same open regular file for hashing and exec; never resolve PATH.
    if (sys.platform != "linux" or not os.path.isabs(path)
            or os.path.realpath(path, strict=True) != path
            or not stat.S_ISREG(os.stat(path, follow_symlinks=False).st_mode)):
        raise CodecUnavailable()

    def opener(name, flags):
        return os.open(name, flags | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)

    binary = open(path, "rb", opener=opener)
    try:
        fd = binary.fileno()
        info = os.fstat(fd)
        mount = os.fstatvfs(fd).f_flag
        if (not stat.S_ISREG(info.st_mode) or not info.st_mode & 0o111 or info.st_mode & 0o6022
                or not mount & os.ST_RDONLY or mount & os.ST_NOEXEC
                or not 0 < info.st_size <= 256 * 1024 * 1024):
            raise CodecUnavailable()
        os.set_blocking(fd, True)
        proc_path = f"/proc/self/fd/{fd}"
        if os.readlink(proc_path) != path or binary.read(4) != b"\x7fELF":
            raise CodecUnavailable()
        binary.seek(0)
        if hashlib.file_digest(binary, "sha256").hexdigest() != pin:
            raise CodecUnavailable()
        stamp = (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns)
        return binary, proc_path, stamp
    except BaseException:
        binary.close()
        raise


@dataclass(frozen=True, slots=True, repr=False)
class _Codec:
    path: str
    pin: str
    stamp: tuple

    def expand_compacted(self, text: str) -> list[dict[str, Any]] | None:
        """Decode a single render. None means not decodable, never an I/O error."""
        if not isinstance(text, str) or str.__len__(text) > 64 << 20:
            return None
        # Count bytes without allocating a second large string.
        data = bytearray()
        size = 0
        try:
            for pos in range(0, str.__len__(text), _INPUT):
                chunk = str.__getitem__(text, slice(pos, pos + _INPUT)).encode("utf-8")
                size += len(chunk)
                if size > 64 << 20:
                    return None
                if size <= _INPUT:
                    data.extend(chunk)
        except UnicodeEncodeError:
            return None
        if size > _INPUT:
            raise CodecLimit()

        return self._invoke(data, factor=False)

    def factor_if_smaller(self, text: str) -> str:
        """Factor repeated strings in one UTF-8 render, or preserve its exact text.

        Unchanged text is not proof that the input was decodable. This checks
        byte savings, not token savings. Transport failures raise CodecError.
        """
        if type(text) is not str:
            raise TypeError("expected a UTF-8 string")
        if len(text) > _INPUT:
            raise CodecLimit()
        data = text.encode("utf-8")
        if len(data) > _INPUT:
            raise CodecLimit()
        return self._invoke(data, factor=True)

    def _invoke(self, data, *, factor):
        command = "factor-if-smaller-046" if factor else "expand-compacted-046"
        try:
            binary, proc_path, stamp = _open_binary(self.path, self.pin)
            with binary:
                if stamp != self.stamp:
                    raise CodecUnavailable()
                deadline = time.monotonic() + 5.0
                process = subprocess.Popen(
                    [self.path, command], executable=proc_path,
                    shell=False, close_fds=True, pass_fds=(binary.fileno(),),
                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                    cwd="/", env={"TOKIO_WORKER_THREADS": "1"}, bufsize=0,
                )
        except (OSError, ValueError, NotImplementedError, AttributeError):
            raise CodecUnavailable() from None
        try:
            with process:
                try:
                    return _exchange(process, data, deadline, factor=factor)
                finally:
                    if process.poll() is None:
                        process.kill()
        except (OSError, subprocess.SubprocessError):
            raise CodecTransport() from None


def bind_cli(*, executable: str | os.PathLike[str], sha256: str) -> _Codec:
    """Bind a trusted installation explicitly. No global state or upstream fallback."""
    if type(sha256) is not str or not re.fullmatch("[0-9a-f]{64}", sha256):
        raise CodecUnavailable()
    try:
        path = os.fspath(executable)
        if type(path) is not str:
            raise CodecUnavailable()
        binary, _, stamp = _open_binary(path, sha256)
        binary.close()
    except (OSError, ValueError, TypeError, NotImplementedError, AttributeError):
        raise CodecUnavailable() from None
    sdk = _Codec(path, sha256, stamp)
    if sdk.expand_compacted("[0]{a:int}\n") != []:
        raise CodecTransport()
    return sdk
