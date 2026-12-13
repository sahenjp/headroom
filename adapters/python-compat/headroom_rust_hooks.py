"""Private, lossless-only hook driver for RustSDK, never a provider or plug-in host.

Routing order adapted from headroom/transforms/content_router.py v0.46.0,
© 2025 Headroom Contributors, Apache-2.0. No compressed replies are reused.
"""

from collections import OrderedDict
from hashlib import blake2b
import sys
import threading
import time

from headroom_hooks import (
    CompressContext, CompressEvent, PipelineExtensionManager, PipelineStage, collect_protected,
)
from headroom_rust_compat import _LIMIT, _decode, _edits, _encode


def _check_view(original, view):
    # Equality alone would accept e.g. True -> 1, -0.0 -> 0 or reordered keys.
    if next(_edits(original, view), None) is not None:
        raise ValueError("hook changed message content")


class RouteHistory:
    """Per-client marker ordering, never a prompt or compression result store.

    v0.46 has separate router caches for default and agent mode. Charge the
    size of the *pre-factoring* result against the default 64 MiB LRU budget,
    but keep only its key digest, timestamp and cost. Idle hits refresh expiry.
    """

    _BUDGET = 64 * 1024 * 1024
    _TTL = 75 * 60

    def __init__(self):
        self._lock = threading.Lock()
        self._entries = {None: OrderedDict(), "agent": OrderedDict()}
        self._usage = {None: 0, "agent": 0}

    def immediate(self, mode, edits):
        """Return string slots routed in pass one, before deferred cache misses."""
        hits, pending = set(), []
        with self._lock:
            table = self._entries[mode]
            used = self._usage[mode]
            now = time.monotonic()

            def put(key, cost):
                nonlocal used
                if key in table:
                    used -= table.pop(key)[1]
                table[key] = (now, cost)
                used += cost
                while used > self._BUDGET and len(table) > 1:
                    used -= table.popitem(last=False)[1][1]

            for index, key, cost, block in edits:
                # Content blocks can warm later strings in the same history;
                # two identical cold strings both wait for the merge pass.
                if key in table and now - table[key][0] < self._TTL:
                    if not block:
                        hits.add(index)
                    table.move_to_end(key)
                    table[key] = (now, table[key][1])
                elif block:
                    put(key, cost)
                else:
                    pending.append((key, cost))
            for key, cost in pending:
                put(key, cost)
            self._usage[mode] = used
        return hits


def _verified_routes(messages, output, cfg, biases):
    """Fingerprint only independently verified JSON edits, not vetoed slots."""
    from headroom.config import DEFAULT_TOOL_PROFILES, unwrap_tool_call
    from headroom.utils import extract_user_query

    names, args = {}, {}

    def remember(key, name, raw):
        if not key or not name:
            return
        name, raw = unwrap_tool_call(name, raw)
        names[key] = name
        if isinstance(raw, dict):
            raw = " ".join(str(v) for v in raw.values() if isinstance(v, (str, int, float)))
        if isinstance(raw, str) and (text := " ".join(raw.split())[:300]):
            args[key] = text

    for message in messages:
        if message.get("role") != "assistant":
            continue
        for call in message.get("tool_calls") or ():
            fn = call.get("function") if isinstance(call, dict) else None
            if isinstance(fn, dict):
                remember(call.get("id"), fn.get("name"), fn.get("arguments"))
        content = message.get("content")
        if isinstance(content, list):
            for part in content:
                if isinstance(part, dict) and part.get("type") == "tool_use":
                    remember(part.get("id"), part.get("name"), part.get("input"))

    # Avoid re-hashing a large repeated user query for every tool result.
    query = extract_user_query(messages)
    context = blake2b(query.encode(), digest_size=32)
    model = "disabled" if cfg.mode == "agent" else cfg.kompress_model
    for i, (old, new) in enumerate(zip(messages, output, strict=True)):
        if old is new:
            continue
        for path, raw, rendered in _edits(old, new):
            block = old.get("role") == "user"
            if block:
                part = old["content"][path[1]]
                text = part.get("content")
                if isinstance(text, list) and len(text) != 1:
                    continue  # not one independently comparable SDK block
                key = part.get("tool_use_id")
            elif path == ("content",):
                key = old.get("tool_call_id")
            else:
                continue  # no string-router verdict for a list of chat parts
            name = names.get(key, "")
            profile = DEFAULT_TOOL_PROFILES.get(name)
            bias = profile.bias if profile else 1.0
            ctx = context.copy()
            if block and key in args:
                # Block routing enriches the query with the triggering call.
                call = " ".join(filter(None, (name.strip(), args[key])))
                ctx.update((("\n" if query else "") + call).encode())
            if not block and biases and i in biases:
                bias *= biases[i]
            digest = blake2b(ctx.digest() + _encode([model, bias]), digest_size=32)
            digest.update(raw.encode())
            yield i, digest.digest(), sys.getsizeof(rendered) + 256, block


class HookRun:
    """One call. Expose only detached snapshots, never adopt a hook's edits."""

    def __init__(self, hooks, model):
        self.hooks = hooks
        self.model = model
        self.events = PipelineExtensionManager(hooks=hooks, discover=False)

    def _emit(self, stage, messages, **metadata):
        if self.events.enabled:
            view = _decode(_encode(messages))
            event = self.events.emit(stage, operation="compress", model=self.model,
                                     messages=view, metadata=metadata)
            _check_view(messages, view)
            if event.messages is not None and event.messages is not view:
                _check_view(messages, event.messages)

    def prepare(self, messages):
        if not isinstance(messages, list) or not all(isinstance(m, dict) for m in messages):
            raise ValueError("expected a message list")
        encoded = _encode(dict(messages=messages, model=self.model, mode="lossless"))
        if len(encoded) > _LIMIT:
            raise ValueError("hook input exceeds bridge limit")
        ctx = CompressContext(model=self.model)
        view = self.hooks.pre_compress(_decode(encoded)["messages"], ctx)
        _check_view(messages, view)
        # This deterministic JSON-only path has no soft pruning to tune.
        self.biases = self.hooks.compute_biases(view, ctx)
        veto = collect_protected(self.hooks, view, ctx) or set()
        _check_view(messages, view)
        self._emit(PipelineStage.INPUT_RECEIVED, messages)
        return veto

    def candidates(self, client, messages, veto):
        # The local endpoint selects one wire format from the first tool
        # indicator. An earlier vetoed result can leave just its assistant
        # call and accidentally disqualify a later result of the other kind.
        # Project mixed histories per wire without moving any message or
        # importing edits from a different wire. All requests stay local.
        slots, targets = {}, {}
        for i, message in enumerate(messages):
            if i in veto:
                continue
            chat = message.get("role") == "tool" or "tool_calls" in message or "tool_call_id" in message
            content = message.get("content")
            parts = set()
            if isinstance(content, list):
                parts = {part.get("type") for part in content if isinstance(part, dict)}
            blocks = not parts.isdisjoint(("tool_use", "tool_result"))
            if chat and blocks:
                return None  # ambiguous within one message
            if chat or blocks:
                slots[i] = "chat" if chat else "blocks"
                if message.get("role") == "tool" or "tool_result" in parts:
                    targets.setdefault(slots[i], []).append(i)

        if len(set(slots.values())) < 2 or not targets:
            targets = {None: range(len(messages))}
        output = list(messages)
        for family, indices in targets.items():
            request = [
                {"role": "user", "content": ""}
                if i in veto or (family and slots.get(i, family) != family) else message
                for i, message in enumerate(messages)
            ]
            result = client._request(request, self.model)
            if result is None:
                return None
            for i in indices:
                if i not in veto:
                    output[i] = result["messages"][i]
        return output

    def routed(self, messages, before, after, markers):
        self._emit(PipelineStage.INPUT_ROUTED, messages,
                   routing_markers=list(markers), transforms_applied=list(markers))
        self._emit(PipelineStage.INPUT_COMPRESSED, messages,
                   tokens_before=before, tokens_after=after, transforms_applied=list(markers))

    def post(self, result):
        if result.tokens_saved > 0:
            self.hooks.post_compress(CompressEvent(
                tokens_before=result.tokens_before, tokens_after=result.tokens_after,
                tokens_saved=result.tokens_saved, compression_ratio=result.compression_ratio,
                transforms_applied=list(result.transforms_applied), model=self.model,
            ))


def route_trace(messages, output, actions, counter, cfg, diagnostics, *, history=None, biases=None):
    """Translate verified edits to v0.46 route events, before value factoring.

    Only the caller's lossless JSON profile is represented. No extra compression,
    classifier, or shared response cache is invoked just to produce labels.
    """
    from headroom import MessageDecision
    from headroom.tokenizers.base import count_content_blocks

    def cost(content):
        if isinstance(content, list):
            return count_content_blocks(content, counter.count_text)
        return counter.count_text(str(content))

    warm = set()
    if history is not None:
        edits = list(_verified_routes(messages, output, cfg, biases))
        warm = history.immediate(cfg.mode, edits)

    immediate, tables = [], []
    for i, (old, new, reason) in enumerate(zip(messages, output, actions, strict=True)):
        content = old.get("content", "")
        role = old.get("role", "")
        action = reason
        if reason == "protected:frozen_prefix":
            action = "passthrough:frozen"
        elif reason == "protected:hook":
            immediate.append("router:protected:hook")
            # This route has a marker, but no per-message action in v0.46.
            action = "uninstrumented"
        elif reason == "reverted:unverified":
            pass
        elif isinstance(content, list):
            if new is not old:
                action = "compressed:content_blocks"
                for _ in _edits(old, new):
                    immediate.append("router:tool_result:smart_crusher")
            else:
                action = "protected:content_blocks_unchanged"
        elif not isinstance(content, str):
            action = "passthrough:non_string"
        elif role == "user" or (role in ("system", "developer") and not cfg.compress_system_messages):
            action = f"protected:{role}_message"
            immediate.append("router:" + action)
        elif new is not old:
            ratio = cost(new["content"]) / max(1, cost(content))
            action = f"compressed:smart_crusher:{ratio:.2f}"
            # Warm strings join synchronous block/veto decisions; only
            # cache misses wait until after all other messages are routed.
            target = immediate if i in warm else tables
            target.append(f"router:smart_crusher:{ratio:.2f}")
        elif not content or cost(content) < cfg.min_tokens_to_compress:
            action = "passthrough:small"
        if diagnostics is not None:
            diagnostics.append(MessageDecision(i, role, cost(content), cost(new.get("content", "")), action))
    return immediate + tables or ["router:noop"]
