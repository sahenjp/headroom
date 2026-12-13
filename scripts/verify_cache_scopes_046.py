"""Additional native 0.46.0 log-filter and list probes, synthetic loopback only."""
import argparse
from itertools import product
import json
from pathlib import Path
import runpy

CACHE = runpy.run_path(str(Path(__file__).with_name("verify_cache_control_046.py")))
body, marked, tools = (CACHE[name] for name in ("body", "marked", "tools"))
check, run = CACHE["check"], CACHE["run"]


def samples(cases):
    return [(CACHE["MESSAGES"], json.dumps(data).encode(), {}) for data, _, _ in cases]


def filters(candidate, native):
    # Each frame has one warning per field, plus a single floor event. Compare
    # exact bounded diagnostics; never print raw logs or caller-supplied TTLs.
    example = body(marked("5m", "1h"), system=marked(None, "1h"), tools=tools("5m", "1h"))
    rows = [(example, 1, ["messages", "system", "tools"])]
    requests = samples(rows)
    levels = [
        "debug", "off", "warn", "info", "trace", CACHE["CORE"], CACHE["PROXY"],
        "headroom_proxy", "headroom_proxy::compression", "unmatched", "headroom",
        "warn,headroom_proxy=debug", "error,headroom_core=warn", "error,headroom=debug",
        "headroom_proxy::compression::anth=debug", "headroom_core::cache=debug",
        "error,headroom_proxy", "error,headroom_core", "headroom_proxy,headroom_core",
        "headroom_proxy=trace,headroom_proxy=off", "off,headroom_proxy=DEBUG",
        "headroom_proxy=DEBUG,OFF", "off,headroom_proxy=4", "4", "2", "0", "", " ",
        "INFO,headroom_proxy::compression=deb", "bad=wat", "debug,", "debug,,",
        "foo=warn,debug,headroom_proxy=off", "debug,xxx=wat", "info, headroom_proxy=debug",
        "debug, headroom_core=off", "debug,headroom_core =off", "DEBUG,HEADROOM_PROXY=off",
        "debug,headroom_proxy::=off", "headroom_proxy=", "headroom_core::cache=",
        "0,headroom_proxy::compression=trace,headroom_proxy=1", "05",
    ]
    floors = warnings = 0
    for level in levels:
        reference, events = run(native, True, requests, level=level)
        actual, observed = run(candidate, False, requests, level=level)
        check(actual == reference == [requests[0][1]], "logging changed the wire")
        check(events == observed, f"log filter mismatch: {level!r}")
        floors += sum(row[0] == "floor" for row in events)
        warnings += sum(row[0] == "warning" for row in events)
    check(floors > 0 and warnings > 0, "missing reference events")
    return {"settings": len(levels), "floor_events": floors, "ttl_warnings": warnings}


def irregular():
    # Missing and non-array containers, content blocks without text, and
    # nested markers must not contaminate adjacent or separate field lists.
    for value in (None, False, True, 0, 3, [], [None], {}, "", {"cache_control": {}}, "plain"):
        yield {"messages": value, "system": value, "tools": value}, 0, []
        pair = [value, {"cache_control": {"ttl": "1h"}}]
        fields = ["system", "tools"] if value == {"cache_control": {}} else []
        messages = [value, {"content": value}, {"content": None}, {"content": True}]
        yield {"messages": messages, "tools": pair, "system": pair}, 0, fields
    yield {}, 0, []
    yield {"system": marked("5m", "1h"), "tools": tools(None, "1h")}, 0, ["system", "tools"]
    yield {"messages": [None, 0, [], [{"cache_control": {}}],
                        {"content": marked("5m", "1h")}]}, 5, ["messages"]
    yield {"messages": [{"content": marked("5m", "1h")}, {},
                        {"content": [{"cache_control": False}]}]}, 3, ["messages"]
    yield {"messages": [{"cache_control": {"ttl": "5m"}}, {"content": marked("1h")}]}, 2, []
    yield body({"cache_control": {"ttl": "5m"}}, marked("1h")), 2, []
    yield body([dict(type="tool_result", tool_use_id="fixture-private-id",
                     content=marked(None, "1h"))]), 0, []
    for block in [dict(type="image", source={"cache_control": {}}),
                  dict(type="tool_use", name="tool", input={"cache_control": {}})]:
        yield body([{**block, "cache_control": False}], marked("1h")), 2, ["messages"]
        yield body([block], marked("1h")), 2, []
    yield body(marked("5M", "1h", "5m", "1H", "1h ")), 1, []
    yield body(marked(42, "1h", "5m", "1h", "5m", "1h")), 1, ["messages"]
    yield body([{"type": "thinking", "cache_control": []}, *marked("1h"),
                ["cache_control"], None]), 1, ["messages"]


def permutations():
    # Each region sees all 8^3 combinations, with independent orderings.
    states = [{}, {"cache_control": {"ttl": "5m"}}, {"cache_control": {"ttl": "1h"}},
              {"cache_control": {}}, {"cache_control": None}, {"cache_control": {"ttl": []}},
              {"cache_control": {"ttl": "fixture-private-ttl"}},
              {"input": {"cache_control": {"ttl": "5m"}}}]

    def bad(order):
        return any(x in (1, 3, 4, 5) and 2 in order[i + 1:] for i, x in enumerate(order))

    for a, b, c in product(range(8), repeat=3):
        m, s, t = (a, b, c), (c, (a + 1) % 8, (b + 2) % 8), ((b + 4) % 8, (c + 5) % 8, (a + 6) % 8)
        count = max((n for n, k in zip((1, 3, 5), m) if k not in (0, 7)), default=0)
        fields = [name for name, xs in (("messages", m), ("system", s), ("tools", t)) if bad(xs)]
        blocks = [[None, dict(type="text", text="fixture-private-text", **states[k]),
                   [], {"embedded": states[k]}] for k in m]
        system = [dict(type="text", text="fixture-private-text", **states[k]) for k in s]
        defs = [dict(name=f"f{i}", input_schema={"properties": {"foo": states[k]}}, **states[k])
                for i, k in enumerate(t)]
        yield body(blocks[0], "between", blocks[1], {"cache_control": {}}, blocks[2],
                   system=system, tools=defs), count, fields


def regions(candidate, native):
    rows = [*irregular(), *permutations()]
    requests = samples(rows)
    raw = [req[1] for req in requests]
    warnings = 0
    for setting in ("enabled", "disabled"):
        reference, events = run(native, True, requests, cli=setting)
        expected = CACHE["expected"](rows, setting == "enabled", True, True)
        check(reference == raw and [row[:-1] for row in events] == expected, "oracle drift")
        for profile in ("tables-046", "tool-text-046"):
            actual, observed = run(candidate, False, requests, cli=setting, mode=profile)
            check(actual == raw and events == observed, f"{profile} mismatch: {setting}")
            warnings += sum(row[0] == "warning" for row in events)
    return {"shapes": len(rows), "profile_setting_pairs": len(rows) * 4, "ttl_warnings": warnings}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("candidate", "native-proxy", "upstream"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--standalone", action="store_true")
    parser.add_argument("--regions", action="store_true", help="also run the longer list matrix")
    args = parser.parse_args()
    CACHE["BASE"]["source_check"](args.upstream.resolve(strict=True))
    candidate = [args.candidate.resolve(strict=True)] + ([] if args.standalone else ["native-proxy"])
    native = [args.native_proxy.resolve(strict=True)]
    result = {"filters": filters(candidate, native), "dynamic_filters": False, "account_checks": False}
    if args.regions:
        result["regions"] = regions(candidate, native)
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main()
