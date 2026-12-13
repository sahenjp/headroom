"""Local SDK message analysis, not a transport, prompt store, or identity system.

Contracts adapted from the v0.46.0 Headroom parser.py and config.py,
© 2025 Headroom Contributors, Apache-2.0. Hashes are diagnostic labels only.
"""

from __future__ import annotations

from collections import Counter, defaultdict
from dataclasses import dataclass, field
from hashlib import md5
import json
import re
from typing import Any, Literal

from headroom_local import Tokenizer, WasteSignals

__all__ = ["Block"]

_RAG = re.compile(r"\[Document\s*\d+\]|\[Source:\s*|<context>|<document>|Retrieved from:|"
                  r"From the knowledge base:", re.I)
_RETRIEVE = re.compile(r"Retrieve (?:more|original): hash=|<<ccr:[^>]+>>")
_BLOB = re.compile(r"[A-Za-z0-9+/]{50,}={0,2}")
_SPACE = re.compile(r"[ \t]{4,}|\n{3,}")
_POLLING_GAP = 3
_MIN_REREAD = 50


@dataclass
class Block:
    kind: Literal["system", "user", "assistant", "tool_call", "tool_result", "rag", "unknown"]
    text: str
    tokens_est: int
    content_hash: str
    source_index: int
    flags: dict[str, Any] = field(default_factory=dict)


def compute_hash(text: str) -> str:
    # Match the SDK's non-security content identifier; do not use for trust.
    return md5(text.encode(), usedforsecurity=False).hexdigest()[:16]


def _html_noise(text):
    # Remove comments before scanning tags. Advancing past a complete match
    # avoids repeatedly scanning long runs of unmatched '<' characters.
    comments, outside = [], []
    cursor = 0
    while (start := text.find("<!--", cursor)) >= 0:
        end = text.find("-->", start + 4)
        if end < 0:
            break
        comments.append(text[start:end + 3])
        outside.append(text[cursor:start])
        cursor = end + 3
    outside.append(text[cursor:])
    body = "".join(outside)
    tags = []
    cursor = 0
    while (start := body.find("<", cursor)) >= 0:
        end = body.find(">", start + 1)
        if end < 0:
            break
        if end > start + 1:
            tags.append(body[start:end + 1])
        cursor = end + 1
    return "".join(tags + comments)


def detect_waste_signals(text: str, tokenizer: Tokenizer) -> WasteSignals:
    result = WasteSignals()
    if not text:
        return result
    count = tokenizer.count_text
    if html := _html_noise(text):
        result.html_noise_tokens = count(html)
    if blobs := _BLOB.findall(text):
        result.base64_tokens = count("".join(blobs))
    if runs := _SPACE.findall(text):
        result.whitespace_tokens = max(0, count("".join(runs)) - count(" " * len(runs)))
    # The SDK matches greedily from the first '{' through the last '}',
    # with at least 500 intervening characters, then tests actual token count.
    begin, end = text.find("{"), text.rfind("}")
    if begin >= 0 and end - begin > 500:
        tokens = count(text[begin:end + 1])
        if tokens > 500:
            result.json_bloat_tokens = tokens
    return result


def is_rag_content(text: str) -> bool:
    return _RAG.search(text) is not None


def _result_text(value):
    if isinstance(value, dict):
        return json.dumps(value, default=str)
    if not isinstance(value, list):
        return "" if value is None else str(value)
    pieces = []
    for part in value:
        if isinstance(part, str):
            pieces.append(part)
        elif isinstance(part, dict):
            if part.get("type") == "text":
                pieces.append(part.get("text", ""))
            elif "type" not in part and isinstance(part.get("text"), str):
                pieces.append(part["text"])
            elif "type" not in part and "json" in part:
                pieces.append(json.dumps(part["json"], default=str))
    return "\n".join(pieces)


def _call_key(name, arguments):
    if isinstance(arguments, str):
        try:
            arguments = json.loads(arguments)
        except ValueError:
            pass
    if isinstance(arguments, (dict, list)):
        arguments = json.dumps(arguments, sort_keys=True, separators=(",", ":"), default=str)
    return compute_hash(f"{name or 'unknown'}\0{arguments}")


def _openai_call(item):
    if isinstance(item, dict):
        return item.get("id"), item.get("function", {})
    func = getattr(item, "function", None)
    if func is None:
        func = {}
    elif not isinstance(func, dict):
        func = dict(name=getattr(func, "name", None), arguments=getattr(func, "arguments", ""))
    return getattr(item, "id", None), func


def parse_message_to_blocks(message: dict[str, Any], index: int, tokenizer: Tokenizer) -> list[Block]:
    def block(kind, text, **flags):
        if kind != "tool_call":
            waste = detect_waste_signals(text, tokenizer)
            if waste.total() > 0:
                flags["waste_signals"] = waste.to_dict()
        overhead = 10 if kind == "tool_call" else 4
        return Block(kind, text, tokenizer.count_text(text) + overhead, compute_hash(text), index, flags)

    blocks, calls = [], []
    content, role = message.get("content"), message.get("role")
    if content:
        parts, results = [], []
        for item in content if isinstance(content, list) else [str(content)]:
            if isinstance(item, str):
                parts.append(item)
            elif isinstance(item, dict):
                tag = item.get("type")
                if tag == "text":
                    parts.append(item.get("text", ""))
                elif tag == "tool_result" or "toolResult" in item:
                    data = item.get("toolResult", item)
                    if isinstance(data, dict) and (text := _result_text(data.get("content"))):
                        key = "toolUseId" if "toolResult" in item else "tool_use_id"
                        results.append(block("tool_result", text, tool_call_id=data.get(key)))
                elif tag == "tool_use" or "toolUse" in item:
                    data = item.get("toolUse", item)
                    if isinstance(data, dict):
                        key = "toolUseId" if "toolUse" in item else "id"
                        calls.append((data.get(key), data.get("name") or "unknown", data.get("input", {})))
        text = "\n".join(parts)
        if text or not results:
            kind = role if role in ("system", "assistant", "user") else "unknown"
            if role == "user" and is_rag_content(text):
                kind = "rag"
            if role == "tool":
                blocks.append(block("tool_result", text, tool_call_id=message.get("tool_call_id")))
            else:
                blocks.append(block(kind, text))
        blocks.extend(results)

    for call_id, name, args in calls:
        try:
            rendered = json.dumps(args, sort_keys=True, default=str)
        except (TypeError, ValueError):
            rendered = str(args)
        blocks.append(block("tool_call", f"{name}({rendered})", tool_call_id=call_id,
                            function_name=name, call_key=_call_key(name, args)))
    for item in message.get("tool_calls") or ():
        call_id, fn = _openai_call(item)
        args = fn.get("arguments", "")
        blocks.append(block("tool_call", f"{fn.get('name', 'unknown')}({args})", tool_call_id=call_id,
                            function_name=fn.get("name"), call_key=_call_key(fn.get("name"), args)))
    return blocks or [Block("unknown", "", 4, compute_hash(""), index)]


def _repeated(group):
    # Each poll advances the baseline, even when it did not count as waste.
    for previous, current in zip(group, group[1:]):
        if current.source_index - previous.source_index > _POLLING_GAP:
            yield current


def parse_messages(
    messages: list[dict[str, Any]], tokenizer: Tokenizer,
    compressed_messages: list[dict[str, Any]] | None = None,
) -> tuple[list[Block], dict[str, int], WasteSignals]:
    blocks = [part for i, message in enumerate(messages) for part in parse_message_to_blocks(message, i, tokenizer)]
    breakdown, totals = Counter(), Counter()
    results, served, calls = {}, defaultdict(list), defaultdict(list)
    for part in blocks:
        breakdown[part.kind] += part.tokens_est
        totals.update(part.flags.get("waste_signals", {}))
        if part.kind == "tool_call":
            calls[part.flags["call_key"]].append(part)
        elif part.kind == "tool_result":
            if key := part.flags.get("tool_call_id"):
                results.setdefault(key, part)
            if part.tokens_est >= _MIN_REREAD:
                served[part.content_hash].append(part)

    waste = WasteSignals(**{f"{key}_tokens": value for key, value in totals.items()})
    counted = set()
    for group in served.values():
        repeated = list(_repeated(group))
        if not repeated:
            continue
        counted.update(map(id, repeated))
        tokens = sum(part.tokens_est for part in repeated)
        waste.reread_tokens += tokens
        # Attribute only a missing first serve replaced by a retrieval marker.
        if compressed_messages is not None and len(messages) == len(compressed_messages):
            i = group[0].source_index
            updated = parse_message_to_blocks(compressed_messages[i], i, tokenizer)
            text = "\n".join(part.text for part in updated)
            if _RETRIEVE.search(text) and group[0].text not in text:
                waste.reread_compressed_tokens += tokens

    # Reissued calls count even when output changes. Never charge twice.
    for group in calls.values():
        for call in _repeated(group):
            result = results.get(call.flags["tool_call_id"] or "")
            if result and result.tokens_est >= _MIN_REREAD and id(result) not in counted:
                counted.add(id(result))
                waste.reread_tokens += result.tokens_est
    return blocks, dict(breakdown), waste
