"""Independent, in-process v0.46.0 csv-schema reader (Python 3.11+).

Implements the wire grammar in headroom-core/.../compaction/formatter.rs
and public API of headroom/transforms/compaction_codec.py at af9f752c.
Adapted for the local SDK, © 2025 Headroom Contributors, Apache-2.0.
This is not a token counter, subprocess wrapper or general CSV importer.

Conservative local limits, stricter than upstream: 4 MiB input (including
a JSON envelope), 16,384 total table rows, 131,072 layout/value units,
4 MiB of charged UTF-8 and 32 MiB of projected materialization per render.
Each unit reserves 256 bytes and each charged UTF-8 byte reserves six for
escaping. Units include containers, columns, row slots even if missing,
path components, bucket runs and a preflight bound for JSON objects.
String charges include keys, expanded legend values and nested wire text.
These are admission limits, not measurements of Python heap or process RSS.
Any overrun returns None, not partial rows. The cheap detector accepts a
larger input; detection never guarantees that expansion will be admitted.
"""

from __future__ import annotations

import json
import re
from typing import Any

__all__ = ["expand_compacted", "is_compacted"]

_MAX_BYTES = 64 << 20
_MAX_DECODE_BYTES = 4 << 20
_MAX_ROWS = 16_384
_MAX_UNITS = 131_072
_MAX_OUTPUT_UTF8 = 4 << 20
_MAX_MATERIAL = 32 << 20
_MARKERS = ("<<ccr:", "__dropped:", "_ccr_dropped", "Retrieve more: hash=", "$serde_json::private::")
_INTEGER = re.compile(r"(?:0|[1-9][0-9]{0,17})")
_HEADER = re.compile(r"\[([0-9]+)(\+?)\]\{(.*)\}(?: __dict:([0-9]+))?")
_COLUMN_TYPES = {"int", "float", "bool", "json", "null", "table", "string"}
_SEPARATOR = re.compile('[,\n\r"]')
_NUMBER = re.compile(r"-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?")
_MISSING = object()


def _unwrap(text):
    if text[:1] == '"':
        try:
            return json.loads(text)
        except (ValueError, TypeError):
            pass
    return text


def _fits(text, limit=None):
    # Charge the wrapper before JSON decoding. Avoid an additional UTF-8
    # allocation proportional to an entire non-ASCII render.
    if limit is None:
        limit = _MAX_BYTES
    if not isinstance(text, str) or not text or len(text) > limit:
        return False
    if text.isascii():
        return True
    remaining = limit
    try:
        for offset in range(0, len(text), 32768):
            remaining -= len(text[offset:offset + 32768].encode("utf-8"))
            if remaining < 0:
                return False
    except UnicodeError:
        return False
    return True


def is_compacted(text: str) -> bool:
    """Structural check only. Reject invalid UTF-8 or input over 64 MiB.

    This local bound is stricter than the v0.46.0 detector. As with
    expand_compacted, it also applies to the JSON-string envelope.
    """
    if not _fits(text):
        return False
    inner = _unwrap(text)
    if inner is not text and not _fits(inner):
        return False
    first = inner.lstrip().partition("\n")[0]
    if first.startswith("__buckets:"):
        return True
    count, sep, rest = first.partition("]")
    return bool(sep and count.startswith("[") and count[1:].removesuffix("+").isdigit()
                and rest.startswith("{") and "}" in rest)


def _index(value):
    if not _INTEGER.fullmatch(value):
        raise ValueError
    return int(value)


def _reject_constant(_):
    raise ValueError


class _Pairs(list):
    """Preserve repeated object members until validation."""


def _json_value(value):
    # Deliberately separate "not JSON" (the original text) from a valid
    # but ambiguous/oversize tree (reject the whole render). Even members
    # later overwritten by a duplicate key must be examined.
    oversized = False

    def number(token):
        nonlocal oversized
        if len(token) + bool(re.search("[Ee][0-9]", token)) > 640:
            oversized = True
            return 0
        return float(token) if any(c in token for c in ".eE") else int(token)

    def collapse(node):
        if isinstance(node, _Pairs):
            return {key: collapse(entry) for key, entry in node}
        if isinstance(node, list):
            return [collapse(entry) for entry in node]
        return node

    try:
        root = json.loads(value, parse_float=number, parse_int=number,
                          parse_constant=_reject_constant, object_pairs_hook=_Pairs)
    except (ValueError, RecursionError):
        return value
    # Check all keys before falling back to opaque text for invalid
    # Unicode/depth. Do not recurse on invalid deeply nested input.
    valid = True
    pending = [(root, 0)]
    while pending:
        entry, depth = pending.pop()
        if isinstance(entry, str):
            try:
                entry.encode("utf-8")
            except UnicodeError:
                valid = False
        elif isinstance(entry, list):
            if depth >= 127:
                valid = False
            if isinstance(entry, _Pairs):
                for name, item in entry:
                    if name.startswith(_MARKERS[-1]):
                        raise ValueError
                    pending.append((name, depth))
                    pending.append((item, depth + 1))
            else:
                pending.extend((item, depth + 1) for item in entry)
    if not valid:
        return value
    parsed = collapse(root)
    if oversized or isinstance(parsed, dict) and "_compaction" in parsed:
        raise ValueError
    return parsed


class _Reader:
    """One render cursor. Nested renders share a cumulative expansion allowance."""

    def __init__(self, text, size):
        self.remaining = 64 * len(text)
        self.size = size
        self.text, self.pos = text, 0
        self.rows_left = _MAX_ROWS
        self.units_left = _MAX_UNITS
        self.utf8_left = _MAX_OUTPUT_UTF8
        self.material_left = _MAX_MATERIAL

    def reserve(self, units=0, written=0):
        self.units_left -= units
        self.utf8_left -= written
        self.material_left -= 256 * units + 6 * written
        if min(self.units_left, self.utf8_left, self.material_left) < 0:
            raise ValueError

    def json_cell(self, value):
        # Before json.loads: each array/object may have a first element,
        # each comma adds a sibling and each colon a member value. Count
        # punctuation in strings too, and reserve for the collapsed copy.
        potential = 1 + sum(value.count(ch) for ch in "[{,:")
        self.reserve(units=2 * potential)
        return _json_value(value)

    def take(self, literal):
        if not self.text.startswith(literal, self.pos):
            raise ValueError
        self.pos += len(literal)

    def line(self):
        end = self.text.index("\n", self.pos)
        line = self.text[self.pos:end]
        self.pos = end + 1
        if "\r" in line:
            raise ValueError
        return line

    def cell(self, delimiter):
        start = self.pos
        quoted = self.text.startswith('"', start)
        if quoted:
            offset = start + 1
            while True:
                end = self.text.index('"', offset)
                if not self.text.startswith('"', end + 1):
                    break
                offset = end + 2
            field = self.text[start + 1:end].replace('""', '"')
            self.pos = end + 1
        else:
            match = _SEPARATOR.search(self.text, start)
            if match is None:
                raise ValueError
            self.pos = match.start()
            field = self.text[start:self.pos]
        self.take(delimiter)
        return quoted, field

    def render(self, depth=0):
        if self.text.startswith("__buckets:", self.pos):
            rows = self.buckets(depth)
        else:
            rows = self.table(depth)
        if self.pos != len(self.text):
            raise ValueError
        return rows

    def buckets(self, depth):
        self.take("__buckets:")
        self.cell("\n")
        self.take("__order:")
        runs = []
        counts = {}
        total = 0
        order = self.line()
        self.reserve(units=1 + order.count(","))
        for run in order.split(","):
            key, star, multiplicity = run.partition("*")
            key = _index(key)
            n = _index(multiplicity) if star else 1
            total += n
            if n == 0 or total > min(self.size, self.rows_left):
                raise ValueError
            counts[key] = counts.get(key, 0) + n
            runs.append((key, n))
        if max(counts) + 1 != len(counts):
            raise ValueError
        self.reserve(units=1 + total + len(counts))
        tables = []
        for key in range(len(counts)):
            self.take("__key:")
            self.cell("\n")
            part = self.table(depth)
            if len(part) != counts[key]:
                raise ValueError
            tables.append(iter(part))
        return [next(tables[key]) for key, n in runs for _ in range(n)]

    def table(self, depth):
        header = self.line()
        match = _HEADER.fullmatch(header)
        if not match:
            raise ValueError
        number, nested, spec, dictionary = match.groups()
        count = _index(number)
        if count > min(self.size, self.rows_left):
            raise ValueError
        self.rows_left -= count
        width = 1 + spec.count(",") if spec else 0
        # Reserve before splitting declarations, constructing path lists
        # or allocating any rows. All nested tables use this same reader.
        self.reserve(units=1 + width + spec.count(".") + count * (1 + width))
        columns = {}
        for declaration in spec.split(",") if spec else ():
            key, colon, tag = declaration.rpartition(":")
            kind = tag.removesuffix("?")
            if not colon or kind not in _COLUMN_TYPES or key in columns or key.count(".") >= 64:
                raise ValueError
            columns[key] = kind
        if bool(nested) != ("table" in columns.values()):
            raise ValueError

        legends = {}
        if dictionary is not None:
            n = _index(dictionary)
            if not 0 < n <= len(columns):
                raise ValueError
            for _ in range(n):
                self.take("@")
                name, sep, payload = self.line().partition("=")
                if not sep or columns.get(name) != "string" or name in legends:
                    raise ValueError
                self.reserve(written=len(payload.encode("utf-8")))
                legend = self.json_cell(payload)
                if not isinstance(legend, list) or not all(isinstance(x, str) for x in legend):
                    raise ValueError
                legends[name] = legend

        fields = [(name.split("."), kind, legends.get(name),
                   "\n" if i == len(columns) - 1 else ",")
                  for i, (name, kind) in enumerate(columns.items())]
        rows = []
        for _ in range(count):
            row = {}
            if not fields:
                self.take("\n")
            for path, kind, legend, end in fields:
                quoted, value = self.cell(end)
                entry = self.convert(path, kind, legend, quoted, value, depth)
                if entry is _MISSING:
                    continue
                parent = row
                for key in path[:-1]:
                    parent = parent.setdefault(key, {})
                    if not isinstance(parent, dict):
                        raise ValueError
                if path[-1] in parent:
                    raise ValueError
                parent[path[-1]] = entry
            rows.append(row)
        return rows

    def convert(self, path, kind, legend, quoted, value, depth):
        if not quoted and not value:
            return _MISSING
        null = not quoted and value == "null"
        if legend is not None and not quoted and not null:
            idx = _index(value)
            if idx >= len(legend):
                raise ValueError
            value = legend[idx]
        self.remaining -= sum(map(len, path)) + len(value)
        if self.remaining < 0:
            raise ValueError
        # Charge every written occurrence, even if a legend happens to
        # share a Python string or multiple fields share a path prefix.
        written = len(value.encode("utf-8")) + sum(len(key.encode("utf-8")) for key in path)
        self.reserve(units=len(path), written=written)
        if null:
            return None
        if kind == "string":
            return value
        if kind == "json":
            return self.json_cell(value)
        if kind == "bool" and not quoted and value in ("true", "false"):
            return value == "true"
        if kind in ("int", "float") and not quoted and len(value) <= 640 and _NUMBER.fullmatch(value):
            return json.loads(value)
        if kind == "table" and quoted and depth < 3:
            outer = self.text, self.pos
            self.text, self.pos = value, 0
            try:
                return self.render(depth + 1)
            finally:
                self.text, self.pos = outer
        raise ValueError


def expand_compacted(text: str) -> list[dict[str, Any]] | None:
    """Decode one complete table or bucket group. Refuse loss signals and partial input."""
    try:
        if not _fits(text, min(_MAX_BYTES, _MAX_DECODE_BYTES)):
            return None
        inner = _unwrap(text)
        size = len(inner.encode("utf-8"))
        if size > min(_MAX_BYTES, _MAX_DECODE_BYTES) or any(marker in inner for marker in _MARKERS):
            return None
        return _Reader(inner, size).render()
    except (ValueError, RecursionError, OverflowError):
        return None
