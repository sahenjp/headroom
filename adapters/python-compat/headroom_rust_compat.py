"""Opt-in local Python adapters for the Rust /v1/compress lossless endpoint.

Standard library only. No framework imports, API keys, proxies or network
configuration are read from the environment. A caller must name a local port.
"""

from __future__ import annotations

import asyncio
import http.client
import json
import re
from collections import deque
from dataclasses import dataclass

_LIMIT = 2 * 1024 * 1024
_PATHS = ("/v1/messages", "/v1/chat/completions", "/v1/responses", "/chat/completions")
_CALLS = {"completion", "acompletion", "anthropic_messages", "aanthropic_messages"}


def _encode(value):
    return json.dumps(value, ensure_ascii=False, allow_nan=False, separators=(",", ":")).encode()


def _unique(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("ambiguous JSON")
    return obj


def _decode(raw):
    # Also reject unsupported numbers, non-finite constants and lone surrogates.
    value = json.loads(raw.decode("utf-8"), object_pairs_hook=_unique)
    _encode(value)
    return value


def _render(text):
    # Accept the Rust codec's two wire forms, including its JSON wrapper.
    if text.startswith('"'):
        text = json.loads(text)
    return isinstance(text, str) and (
        text.startswith("__buckets:") or re.match(r"^\[[0-9]+\+?\]\{", text) is not None
    )


def _allowed(path, message):
    # Never apply role, metadata, tool identifier or ordinary prompt changes.
    if message.get("role") == "tool":
        return path == ("content",)
    if message.get("role") == "user" and len(path) == 3 and path[0] == path[2] == "content":
        block = message["content"][path[1]]
        return isinstance(block, dict) and block.get("type") == "tool_result" and not block.get("is_error")
    return False


def _edits(before, after, path=()):
    """Yield string edits only if all other JSON values and keys are intact."""
    if type(before) is not type(after):
        raise ValueError("value type changed")
    if isinstance(before, dict):
        if list(before) != list(after):
            raise ValueError("keys changed")
        for key in before:
            yield from _edits(before[key], after[key], path + (key,))
    elif isinstance(before, list):
        for i, (left, right) in enumerate(zip(before, after, strict=True)):
            yield from _edits(left, right, path + (i,))
    elif isinstance(before, str):
        if before != after:
            yield path, before, after
    elif _encode(before) != _encode(after):
        raise ValueError("scalar changed")


@dataclass(frozen=True, kw_only=True)
class RustCompressor:
    port: int

    def __post_init__(self):
        if type(self.port) is not int or not 1 <= self.port <= 65535:
            raise ValueError("expected a local TCP port")

    def compress(self, messages, model=""):
        """Return a strictly smaller local result, or None to leave input untouched."""
        if not isinstance(messages, list) or not messages or not isinstance(model, str):
            return None
        if not all(isinstance(m, dict) for m in messages):
            return None
        # HTTPConnection uses no proxy discovery and never follows redirects.
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=1.0)
        try:
            payload = _encode({"messages": messages, "model": model, "mode": "lossless"})
            if len(payload) > _LIMIT:
                return None
            conn.request("POST", "/v1/compress", payload, {"Content-Type": "application/json"})
            response = conn.getresponse()
            if response.status != 200 or response.headers.get_content_type() != "application/json":
                return None
            raw = response.read(_LIMIT + 1)
            if len(raw) > _LIMIT:
                return None
            result = _decode(raw)
            if not isinstance(result, dict):
                return None
            counts = [result.get("tokens_" + key) for key in ("before", "after", "saved")]
            if any(type(n) is not int or n < 0 for n in counts):
                return None
            before, after, saved = counts
            if not saved or before - after != saved or before > _LIMIT:
                return None
            updated = result.get("messages")
            if not isinstance(updated, list) or len(_encode(updated)) >= len(_encode(messages)):
                return None
            for path, old, new in _edits(messages, updated):
                if (not _allowed(path[1:], messages[path[0]]) or not _render(new)
                        or len(new.encode()) >= len(old.encode())):
                    return None
            transforms = result.get("transforms", [])
            if not isinstance(transforms, list) or not all(isinstance(s, str) for s in transforms):
                return None
            return {
                "messages": updated, "tokens_before": before, "tokens_after": after,
                "tokens_saved": saved, "compression_ratio": saved / before,
                "transforms": transforms,
            }
        except (OSError, http.client.HTTPException, ValueError, TypeError, OverflowError, RecursionError):
            return None
        finally:
            conn.close()


def _splice(raw, edits):
    """Preserve all other request bytes, including opaque provider fields.

    Refuse if a changed string occurs twice: it could also occur in a
    protected message. scanstring sees escaped spellings of the same string.
    """
    text = raw.decode("utf-8")
    replacements = _unique([(old, new) for _, old, new in edits])
    parts, seen = [], set()
    pos = start = 0
    while (quote := text.find('"', pos)) >= 0:
        value, pos = json.decoder.scanstring(text, quote + 1)
        if value in replacements:
            if value in seen:
                return None
            seen.add(value)
            parts.extend((text[start:quote], json.dumps(replacements[value], ensure_ascii=False)))
            start = pos
    if seen != replacements.keys():
        return None
    return ("".join(parts) + text[start:]).encode()


class CompressionMiddleware:
    """Local ASGI adapter. Only POST requests with a messages array qualify."""

    def __init__(self, app, *, client: RustCompressor):
        self.app = app
        self.client = client

    async def aclose(self):
        pass  # no persistent transport

    async def __call__(self, scope, receive, send):
        headers = scope.get("headers", [])
        if (scope["type"] != "http" or scope.get("method") != "POST"
                or not scope.get("path", "").endswith(_PATHS)
                or any(k.lower() == b"content-encoding" for k, _ in headers)):
            return await self.app(scope, receive, send)

        buffered = deque()

        async def replay():
            return buffered.popleft() if buffered else await receive()

        size = 0
        while True:
            chunk = await receive()
            if chunk["type"] != "http.request":
                return  # early disconnect
            buffered.append(chunk)
            size += len(chunk.get("body", b""))
            if size > _LIMIT or len(buffered) > 1024:
                return await self.app(scope, replay, send)
            if not chunk.get("more_body"):
                break
        raw = b"".join(c.get("body", b"") for c in buffered)
        try:
            data = _decode(raw)
            if not isinstance(data, dict):
                raise ValueError("request is not an object")
            messages = data.get("messages")
            result = await asyncio.to_thread(self.client.compress, messages, data.get("model", ""))
            new = _splice(raw, _edits(messages, result["messages"])) if result else None
        except (ValueError, TypeError, OverflowError, RecursionError):
            new = None
        if not new or len(new) >= len(raw):
            return await self.app(scope, replay, send)
        buffered.clear()
        buffered.append({"type": "http.request", "body": new, "more_body": False})
        length = str(len(new)).encode("ascii")
        scope = {**scope, "headers": [
            (k, length if k.lower() == b"content-length" else v) for k, v in headers
        ]}

        async def metrics_send(event):
            if event["type"] == "http.response.start":
                extra = [(b"x-headroom-compressed", b"true")]
                for key in ("before", "after", "saved"):
                    extra.append((b"x-headroom-tokens-" + key.encode(), str(result["tokens_" + key]).encode()))
                event = {**event, "headers": [*event.get("headers", []), *extra]}
            await send(event)

        return await self.app(scope, replay, metrics_send)


class HeadroomCallback:
    """LiteLLM hook mixin. Combine with your installed CustomLogger explicitly."""

    def __init__(self, *, client: RustCompressor):
        super().__init__()
        self.client = client
        self.total_tokens_saved = 0

    async def async_pre_call_hook(self, user_api_key_dict=None, cache=None, data=None,
                                  call_type="", *args, **kwargs):
        if isinstance(cache, dict) and isinstance(data, str):
            data, call_type = cache, data
        if isinstance(data, dict) and isinstance(call_type, str) and call_type in _CALLS:
            result = await asyncio.to_thread(self.client.compress, data.get("messages"), data.get("model", ""))
            if result:
                data["messages"] = result["messages"]
                self.total_tokens_saved += result["tokens_saved"]
        return data

    async def async_post_call_success_hook(self, data, user_api_key_dict, response):
        return response

    async def async_success_handler(self, kwargs, response, start_time, end_time):
        pass

    async def async_failure_handler(self, kwargs, response, start_time, end_time):
        pass

    async def aclose(self):
        pass


def _history_row(message):
    # Only send content and call binding fields. Message IDs, artifacts and provider
    # metadata are retained on the native objects, never sent to the bridge.
    role = {"human": "user", "system": "system", "ai": "assistant", "tool": "tool"}[message.type]
    if not isinstance(message.content, str):
        raise ValueError("unsupported structured history")
    row = {"role": role, "content": message.content}
    if role == "tool":
        if getattr(message, "status", None) == "error":
            raise ValueError("error result")
        row["tool_call_id"] = message.tool_call_id
    if role == "assistant" and message.tool_calls:
        row["tool_calls"] = [
            {"id": call["id"], "type": "function",
             "function": {"name": call["name"], "arguments": _encode(call["args"]).decode()}}
            for call in message.tool_calls
        ]
    return row


def optimize_messages(messages, *, client: RustCompressor, model="gpt-4o"):
    """LangChain history adapter. Clone only changed native ToolMessages."""
    original = list(messages)
    unchanged = (original, {"tokens_before": 0, "tokens_after": 0, "tokens_saved": 0,
                            "savings_percent": 0.0, "transforms_applied": []})
    try:
        result = client.compress([_history_row(m) for m in original], model)
        if not result:
            return unchanged
        restored = [
            m if m.content == row["content"] else m.model_copy(update={"content": row["content"]})
            for m, row in zip(original, result["messages"], strict=True)
        ]
    except (AttributeError, KeyError, TypeError, ValueError, OverflowError, RecursionError):
        return unchanged
    return restored, {"tokens_before": result["tokens_before"], "tokens_after": result["tokens_after"],
                      "tokens_saved": result["tokens_saved"],
                      "savings_percent": 100 * result["compression_ratio"],
                      "transforms_applied": result["transforms"]}
