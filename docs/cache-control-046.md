# Anthropic frozen prefixes (native fixed-origin profiles)

Both `headroom native-proxy` and the standalone fixed proxy accept
`--cache-control-auto-frozen enabled|disabled`. The flag wins over
`HEADROOM_PROXY_CACHE_CONTROL_AUTO_FROZEN`; the default is `enabled`.
Neither setting activates compression. The check runs only on admitted
JSON POSTs to `/v1/messages` with an active local profile (`tables-046`
or [tool-text-046](tool-text-046.md)). Off mode skips it.

A direct `cache_control` key on a message content block, even a null
marker, freezes that message and all its predecessors. The first
unfrozen index is one past the last such message, or zero with no
markers. The pure helper is `headroom_core::compute_frozen_count`.
Top-level system and tool declarations never increase this index.

A default or five-minute marker before a one-hour marker causes one
warning in each affected region: all messages together, system, tools.
Non-string TTLs count as default; unknown strings are ignored. This
warning never rejects the request. Debug mode reports the policy and,
when enabled, the boundary. The port omits per-marker logs, raw TTLs and
request identifiers.

**Benchmark difference:** `disabled` selects floor zero and skips TTL
inspection, but does not relax the port's existing signed-input,
credential, tool-shape or archive permissions. In the pinned native
v0.46.0 comparison this leaves two marked tool outputs intact (table
and log) that upstream shortens with the floor disabled. This is not
full live-zone compatibility. No SDK, ordinary proxy or Vertex routing
behavior is selected by this switch.

## Local check

Use trusted offline builds from this tree and from the official
`af9f752c802aa9f249aa5be89e10f3f6bccb5623` source. For the numeric
comparison, build each `headroom-core` with
`cargo build --locked --offline -p headroom-core --lib` using the same
toolchain and separate targets.

```sh
python3 scripts/verify_cache_control_046.py \
  --candidate /path/to/headroom \
  --native-proxy /path/to/official/headroom-proxy \
  --upstream /path/to/official/source \
  --rustc /path/to/rustc \
  --native-core /path/to/official/debug/libheadroom_core.rlib \
  --candidate-core /path/to/port/debug/libheadroom_core.rlib
```

For the standalone port binary add `--standalone` and change
`--candidate` to that executable. Omit all three compiler/archive flags
for HTTP-only checks. The script uses synthetic loopback traffic, checks
the unchanged wire bodies and redacted diagnostic fields separately, and
reports deliberately preserved tool results as differences.

## Diagnostic filters and admission

The fixed listener supports static `--log-level` directives: named or
numeric levels (0–5), comma-separated target prefixes, and bare targets
(TRACE for that prefix only). Longer matching prefixes take priority;
the last directive wins a tie. For example,
`error,headroom_core::cache_control=warn,headroom_proxy::compression=debug`
selects the TTL warnings and boundary summaries.

For cache events a single static field-presence selector can narrow a
directive. For example, `[{rule}]=warn` selects the TTL warnings;
`headroom_proxy[{frozen_count}]=debug` selects boundary summaries only
when enabled. Prefix length takes priority over a field selector.
For a matching target the lexically greatest matching field takes
precedence; the last duplicate wins. Fields are fixed output labels,
never incoming keys or values. This is
not a general tracing subscriber: dynamic spans, value expressions and
multi-field matching are not implemented. Identifiers are not emitted.

With `--compression`, an admitted Anthropic POST with an empty
`messages` array or only empty user/assistant block lists can produce
one INFO decision. It requires a nonempty model without a trailing
`[1m]`, positive integer `max_tokens`, empty or absent `system` and
`tools`, and at most an optional boolean `stream`. Unknown fields or
blocks disqualify this diagnostic. Off mode reports `mode_off`;
the two active profiles report `no_block_compressed` with their actual
local mode names. These events do not change requests or authenticate
them, and do not claim general live-zone coverage.

The upstream mode name `live_zone` is **not** an alias for a local
profile. Select a local profile and enable `--compression` explicitly.
The port forwards top-level non-object JSON without inspecting it for
markers or reporting a floor; upstream logs a zero floor in DEBUG.

To probe filters and mixed lists, use the same trusted binaries and
source tree as above (omit `--regions` for the shorter filter check):

```sh
python3 scripts/verify_cache_scopes_046.py --regions \
  --candidate /path/to/headroom \
  --native-proxy /path/to/official/headroom-proxy \
  --upstream /path/to/official/source
```

To compare static selectors and empty-list decisions, run
`scripts/verify_cache_selectors_046.py` with the same three paths
(no `--regions`). It pins the fixture digest and checks actual wire
bytes separately from bounded event fields. The local mode names are
validated explicitly, not treated as upstream aliases.
