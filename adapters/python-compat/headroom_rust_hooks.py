"""Private, lossless-only hook driver for RustSDK, never a provider or plug-in host."""

from headroom_hooks import (
    CompressContext, CompressEvent, PipelineExtensionManager, PipelineStage, collect_protected,
)
from headroom_rust_compat import _LIMIT, _decode, _edits, _encode


def _check_view(original, view):
    # Equality alone would accept e.g. True -> 1, -0.0 -> 0 or reordered keys.
    if next(_edits(original, view), None) is not None:
        raise ValueError("hook changed message content")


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
        self.hooks.compute_biases(view, ctx)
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


def route_trace(messages, output, actions, counter, cfg, diagnostics):
    """Translate verified edits to v0.46 cold-route events, before value factoring.

    Only the caller's lossless JSON profile is represented. No extra compression,
    classifier, or shared response cache is invoked just to produce labels.
    """
    from headroom import MessageDecision
    from headroom.tokenizers.base import count_content_blocks

    def cost(content):
        if isinstance(content, list):
            return count_content_blocks(content, counter.count_text)
        return counter.count_text(str(content))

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
            # The cold router merges string jobs after synchronous block/veto decisions.
            tables.append(f"router:smart_crusher:{ratio:.2f}")
        elif not content or cost(content) < cfg.min_tokens_to_compress:
            action = "passthrough:small"
        if diagnostics is not None:
            diagnostics.append(MessageDecision(i, role, cost(content), cost(new.get("content", "")), action))
    return immediate + tables or ["router:noop"]
