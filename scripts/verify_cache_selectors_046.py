"""Offline v0.46.0 static field selectors and empty-list decisions, not full live_zone."""
import argparse
import hashlib
from itertools import product
import json
from pathlib import Path
import runpy

C = runpy.run_path(str(Path(__file__).with_name("verify_cache_control_046.py")))
body, marked, tools, check = (C[key] for key in ("body", "marked", "tools", "check"))
DISPATCH = "headroom_proxy::compression::live_zone_anthropic"
FIELDS = ["message", "path", "method", "decision", "reason", "body_bytes"]
ACTIVE = ["frozen_message_count", "messages_total", "latest_user_message_index",
          "live_zone_blocks", "live_zone_blocks_excluded"]


def events(logs, reference):
    cache = C["diagnostics"](logs, reference)
    decisions = []
    for line in logs.splitlines():
        try:
            record = json.loads(line)
        except (ValueError, UnicodeError):
            continue
        fields = record.get("fields", {})
        if record.get("target") != DISPATCH or "decision" not in fields:
            continue
        check(record["level"] == "INFO", "wrong decision level")
        if reference:
            fields.pop("request_id", None)
        mode = fields.pop("compression_mode")
        allowed = FIELDS if mode == "off" else FIELDS + ACTIVE
        check(set(fields) == set(allowed), "unexpected empty-list fields")
        decisions.append((mode, fields))
    return cache, decisions


def sample(value):
    return C["MESSAGES"], json.dumps(value).encode(), {}


def run(command, ref, samples, **kwargs):
    wire, records = C["run"](command, ref, samples, read_events=events, **kwargs)
    check(wire == [s[1] for s in samples], "unexpected body mutation")
    return records


def empty_cases():
    for length in range(4):
        for roles in product(("user", "assistant"), repeat=length):
            for extra in ({}, dict(system=[], tools=[], stream=True)):
                frame = body(**extra)
                frame["messages"] = [dict(role=role, content=[]) for role in roles]
                yield sample(frame)


def compare(candidate, native, samples, *, profile="tables-046", **kwargs):
    active = profile in ("tables-046", "tool-text-046")
    oracle_mode = "active" if active else profile
    cache, reference = run(native, True, samples, mode=oracle_mode, **kwargs)
    observed, local = run(candidate, False, samples, mode=profile, **kwargs)
    check(cache == observed, f"cache events differ for {kwargs}")
    check(len(local) == len(reference), f"decision count differs for {kwargs}")
    for (mode, event), (actual_mode, actual_event) in zip(reference, local):
        # Profile names are intentionally different. Never report full-mode equality.
        check(mode == ("live_zone" if active else "off") and actual_mode == profile,
              "unexpected profile name")
        check(event == actual_event, f"bounded decision fields differ for {kwargs}")
    return len(local)


def selector_matrix(candidate, native):
    marker = sample(body(marked("5m", "1h"), system=marked(None, "1h"), tools=tools("5m", "1h")))
    selectors = [
        "[{cache_control_auto_frozen}]=debug", "[{frozen_count}]=debug", "[{rule}]=warn",
        "[{field}]=warn", "[{message}]=debug", "[{nonexistent}]=trace", "[{message}]",
        C["CORE"] + "[{rule}]=warn", C["PROXY"] + "[{frozen_count}]=debug",
        "debug,[{rule}]=off", "debug,[{cache_control_auto_frozen}]=off", "off,[{frozen_count}]=trace",
        "error,headroom_proxy[{cache_control_auto_frozen}]=debug", "error,headroom_core[{field}]=warn",
        "headroom_proxy=off,[{message}]=debug", "[{cache_control_auto_frozen}]=debug,[{frozen_count}]=off",
        "[{cache_control_auto_frozen}]=off,[{frozen_count}]=debug",
        "[{frozen_count}]=debug,[{cache_control_auto_frozen}]=off",
        "[{rule}]=warn,[{field}]=off", "[{rule}]=off,[{field}]=warn",
        "error,[{rule}]=off,[{message}]=trace", "[{frozen_count}]=off,headroom_proxy=debug",
    ]
    rows = [(level, "enabled") for level in selectors] + [(level, "disabled") for level in selectors[:2]]
    selected = 0
    for level, setting in rows:
        opts = dict(level=level, cli=setting)
        reference, _ = run(native, True, [marker], **opts)
        actual, decisions = run(candidate, False, [marker], **opts)
        check(actual == reference and not decisions, f"selector mismatch: {opts}")
        selected += len(actual)
    check(selected > 0, "selector oracle missing")
    cases = ["[{" + field + "}]=info" for field in FIELDS + ACTIVE + ["compression_mode"]]
    cases += [DISPATCH + "[{decision}]=info", "debug,[{decision}]=off", "[{unknown}]=debug"]
    n = sum(compare(candidate, native, [sample(body())], level=level) for level in cases)
    check(n == len(cases) - 2, "empty-list selector oracle drift")
    return {"marker_pairs": len(rows), "marker_events": selected, "empty_pairs": len(cases),
            "empty_decisions": n}


def guard_matrix(candidate):
    raw = sample(body())[1]
    protected = [(C["MESSAGES"], raw, header) for header in (
        {"content-digest": "protected"}, {"x-signature": "protected"},
        {"Authorization": "Bearer opaque"}, {"Content-Type": "text/plain"},
        {"x-headroom-bypass": "true"})]
    protected.extend([(C["MESSAGES"] + "?signature=fixture-private", raw, {}),
                      (C["MESSAGES"], raw.replace(b'"messages":', b'"messages":[],"messages":'), {})])
    protected.extend((C["MESSAGES"], data, {}) for data in
                     (b"null", b"false", b"0", b"[]", b'"text"', b"{", b""))
    wrong = [sample(value) for value in (
        {}, {"messages": []}, body(None), body(""), body([{}]), body([], tools=[{}]),
        body([], system=None), body([], stream="true"), body([], extra=[]),
        {**body(), "messages": None}, {**body(), "max_tokens": 0},
        {**body(), "messages": [{"role": "assistant", "content": [], "extra": "fixture-private"}]},
    )]
    total = 0
    for mode in ("tables-046", "tool-text-046", "off"):
        for setting in ("enabled", "disabled"):
            check(run(candidate, False, protected, mode=mode, cli=setting) == ([], []),
                  "protected or unparsable body inspected")
            _, decisions = run(candidate, False, wrong, mode=mode, cli=setting)
            check(not decisions, "nonconforming body misreported as an empty list")
            total += len(protected) + len(wrong)
    return total


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("candidate", "native-proxy", "upstream"):
        parser.add_argument("--" + name, required=True, type=Path)
    parser.add_argument("--standalone", action="store_true")
    args = parser.parse_args()
    C["BASE"]["source_check"](args.upstream.resolve(strict=True))
    native = [args.native_proxy.resolve(strict=True)]
    candidate = [args.candidate.resolve(strict=True)] + ([] if args.standalone else ["native-proxy"])
    samples = list(empty_cases())
    digest = hashlib.sha256(b"".join(raw for _, raw, _ in samples)).hexdigest()
    check(digest == "418da7496007c36e0cdd99e160fe0b98393dc7915a29a9f37191b85d273ba65c",
          "empty-list fixture drift")
    counts = {}
    for profile in ("tables-046", "tool-text-046", "off", "default"):
        n = sum(compare(candidate, native, samples, profile=profile, cli=setting)
                for setting in ("enabled", "disabled"))
        check(n == (0 if profile == "default" else len(samples) * 2), "unexpected decision count")
        counts[profile] = n
    result = {"upstream_revision": C["BASE"]["RELEASE"],
              "candidate_sha256": C["BASE"]["sha256"](candidate[0]),
              "native_sha256": C["BASE"]["sha256"](native[0]),
              "empty_sample_sha256": digest,
              "decisions": counts, "empty_wire_pairs": len(samples) * 8,
              "selector_checks": selector_matrix(candidate, native),
              "negative_checks": guard_matrix(candidate), "account_checks": False,
              "scope": "bounded fields, excluding request IDs and local profile names",
              "full_live_zone": False}
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main()
