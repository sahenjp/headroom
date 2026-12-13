"""Opt-in local reference worker for the verified Headroom 0.46.0 Linux wheel.

No providers, model downloads, plugins, hooks, arbitrary Python or input paths.
This is explicit Python delegation, not a Rust implementation.
"""

from __future__ import annotations

import hashlib
import importlib.metadata
import importlib.util
import os
from pathlib import Path
import sys

_VERSION = "0.46.0"
# Derived from the CPython/Linux x86_64 SDK wheel pinned in the adapter lock.
# Sorted package-relative filenames, a space, SHA-256 of each file, and LF.
_PACKAGE_SHA256 = "f8f20bfc92cb62a66bde257b2b741fb1a3aabc0354f9322ea54dae0ba109a2a3"


def verify_runtime():
    """Check installed package content, not just an easily copied version string."""
    dist = importlib.metadata.distribution("headroom-ai")
    root = Path(dist.locate_file("headroom")).resolve(strict=True)
    spec = importlib.util.find_spec("headroom")
    if (dist.version != _VERSION or spec is None or not spec.origin
            or Path(spec.origin).resolve(strict=True) != root / "__init__.py"):
        raise RuntimeError("expected the pinned headroom-ai installation")
    entries = []
    for path in root.rglob("*"):
        if path.is_symlink():
            raise RuntimeError("unexpected SDK symlink")
        if not path.is_file() or "__pycache__" in path.relative_to(root).parts:
            continue
        digest = hashlib.sha256(path.read_bytes()).hexdigest()
        entries.append(f"{path.relative_to(root.parent).as_posix()} {digest}\n")
    if hashlib.sha256("".join(sorted(entries)).encode()).hexdigest() != _PACKAGE_SHA256:
        raise RuntimeError("SDK files do not match the pinned Linux x86_64 wheel")
    return len(entries)


def offline_environment(tmp):
    return dict(HOME=tmp, TMPDIR=tmp, HEADROOM_OFFLINE="1", HEADROOM_TELEMETRY="0",
                HF_HUB_OFFLINE="1", HF_HUB_DISABLE_TELEMETRY="1", OTEL_SDK_DISABLED="true",
                LANGSMITH_TRACING="false", LANGCHAIN_TRACING_V2="false",
                LITELLM_LOCAL_MODEL_COST_MAP="True", LITELLM_TELEMETRY="False",
                AWS_EC2_METADATA_DISABLED="true", PYTHON_DOTENV_DISABLED="1",
                TOKENIZERS_PARALLELISM="false", DO_NOT_TRACK="1")


def isolate_worker(tmp):
    """Child-process only. Block Python network and subprocess requests, even loopback."""
    if not sys.flags.isolated or not sys.dont_write_bytecode:
        raise RuntimeError("invoke the worker with -I -B")
    os.environ.clear()
    os.environ.update(offline_environment(tmp))
    os.chdir(tmp)
    sys.pycache_prefix = tmp
    blocked = []

    def audit(event, args):
        if (event.startswith("socket.") and event != "socket.__new__") or event in {
            "subprocess.Popen", "os.system", "os.posix_spawn", "os.exec", "os.fork"
        }:
            blocked.append(event)
            raise PermissionError("offline worker does not allow network or subprocess calls")

    sys.addaudithook(audit)
    return blocked


_LOCAL_MODEL = "local-estimation-v046"
_MAX_INPUT = 2 * 1024 * 1024
_MAX_OUTPUT = 4 * 1024 * 1024


def _arguments(messages, diagnostics):
    if (not isinstance(messages, list) or len(messages) > 2048
            or any(not isinstance(m, dict) for m in messages)
            or type(diagnostics) is not bool):
        raise ValueError("expected at most 2048 JSON messages and a boolean diagnostics flag")


def _worker():
    """Only this fixed process runs the original upstream compression pipeline."""
    import dataclasses
    import json

    blocked = isolate_worker(str(Path.cwd()))
    verify_runtime()
    from headroom import compress, densify

    raw = sys.stdin.buffer.read(_MAX_INPUT + 1)
    if len(raw) > _MAX_INPUT:
        raise ValueError("input too large")
    request = json.loads(raw)
    messages, diagnostics = request["messages"], request["diagnostics"]
    _arguments(messages, diagnostics)
    operation = {"compress": compress, "densify": densify}[request["operation"]]
    result = operation(messages, model=_LOCAL_MODEL, kompress_model="disabled",
                       verify_lossless=True, compress_system_messages=False, diagnostics=diagnostics)
    response = json.dumps(dataclasses.asdict(result), ensure_ascii=False, allow_nan=False,
                          separators=(",", ":")).encode()
    if blocked or len(response) > _MAX_OUTPUT:
        raise RuntimeError("unexpected I/O or oversized result")
    sys.stdout.buffer.write(response)


class ReferenceSDK:
    """Explicit verified local Python execution. Never selected by RustSDK."""

    def __init__(self):
        if os.environ.get("HEADROOM_OFFLINE") != "1":
            raise RuntimeError("set HEADROOM_OFFLINE=1 before creating ReferenceSDK")
        verify_runtime()

    def compress(self, messages, *, diagnostics=False):
        return self._run("compress", messages, diagnostics)

    def densify(self, messages, *, diagnostics=False):
        return self._run("densify", messages, diagnostics)

    def shared_context(self, *, ttl=3600, max_entries=100):
        """An explicit, bounded in-memory Python handoff between local agents."""
        import time

        if os.environ.get("HEADROOM_OFFLINE") != "1":
            raise RuntimeError("the reference requires offline mode")
        if (type(ttl) is not int or ttl < 0 or type(max_entries) is not int
                or not 1 <= max_entries <= 100):
            raise ValueError("expected nonnegative TTL and 1 to 100 entries")
        from headroom import SharedContext
        from headroom.shared_context import ContextEntry

        reference = self

        class OfflineContext(SharedContext):
            # Reuse v0.46.0 retrieval, expiry, capacity and savings calculations.
            # Only writes change: compression must go through the verified worker.
            def put(self, key, content, *, agent=None):
                if (not isinstance(key, str) or len(key) > 256 or not isinstance(content, str)
                        or (agent is not None and (not isinstance(agent, str) or len(agent) > 256))):
                    raise ValueError("expected text with short string key and optional agent")
                result = reference.compress([{"role": "tool", "content": content}])
                entry = ContextEntry(
                    key=key, original=content, compressed=result.messages[0]["content"],
                    original_tokens=result.tokens_before, compressed_tokens=result.tokens_after,
                    agent=agent, timestamp=time.time(), transforms=result.transforms_applied,
                )
                with self._lock:
                    self._evict_if_needed(incoming_key=key)
                    self._entries[key] = entry
                return entry

        return OfflineContext(model=_LOCAL_MODEL, ttl=ttl, max_entries=max_entries)

    def _run(self, operation, messages, diagnostics):
        import subprocess
        import tempfile
        from headroom_rust_compat import _allowed, _decode, _edits, _encode

        if os.environ.get("HEADROOM_OFFLINE") != "1":
            raise RuntimeError("the reference requires offline mode")
        _arguments(messages, diagnostics)
        data = _encode({"operation": operation, "messages": messages, "diagnostics": diagnostics})
        if len(data) > _MAX_INPUT:
            raise ValueError("reference input exceeds 2 MiB")
        with tempfile.TemporaryDirectory() as tmp:
            try:
                proc = subprocess.run(
                    [sys.executable, "-I", "-B", str(Path(__file__).resolve()), "--offline-worker"],
                    cwd=tmp, env=offline_environment(tmp), input=data, stdout=subprocess.PIPE,
                    stderr=subprocess.DEVNULL, timeout=90, check=False,
                )
            except subprocess.TimeoutExpired:
                raise RuntimeError("offline reference timed out") from None
        if proc.returncode or len(proc.stdout) > _MAX_OUTPUT:
            raise RuntimeError("offline reference failed; no automatic fallback")

        from headroom import CompressResult, MessageDecision, expand_compacted
        from headroom.transforms.compaction_codec import same_json

        reply = _decode(proc.stdout)
        if reply["diagnostics"] is not None:
            reply["diagnostics"] = [MessageDecision(**d) for d in reply["diagnostics"]]
        result = CompressResult(**reply)
        # Validate against the caller's original tree, not the child's copy.
        for path, old, new in _edits(messages, result.messages):
            rows = expand_compacted(new)
            if (not _allowed(path[1:], messages[path[0]]) or rows is None
                    or not same_json(rows, _decode(old.encode()))):
                raise RuntimeError("unverified reference output")
        if ((messages and result.lossless is not True) or result.tokens_saved < 0
                or result.tokens_before - result.tokens_after != result.tokens_saved):
            raise RuntimeError("unverified reference result")
        return result


if __name__ == "__main__":
    if sys.argv[1:] != ["--offline-worker"]:
        raise SystemExit("use ReferenceSDK in a trusted, isolated environment")
    _worker()
