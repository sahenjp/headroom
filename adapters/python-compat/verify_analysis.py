"""Paired parser and detector checks. Pinned fixture sources are data, never imported."""
from __future__ import annotations

import ast
from copy import deepcopy
from dataclasses import asdict
from hashlib import sha256
import inspect
import json
import logging
from pathlib import Path
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))

import headroom_analysis as local
from headroom_local import RustEstimator, Tokenizer
import headroom_parser as parser


def records(parsed):
    blocks, breakdown, waste = parsed
    return [asdict(part) for part in blocks], breakdown, asdict(waste)


def tool_pair(protocol, call_id, args, text):
    if protocol == "openai":
        return [
            {"role": "assistant", "tool_calls": [{"id": call_id, "function": {
                "name": "lookup", "arguments": json.dumps(args)}}]},
            {"role": "tool", "content": text, "tool_call_id": call_id},
        ]
    if protocol == "anthropic":
        return [
            {"role": "assistant", "content": [{"type": "tool_use", "name": "lookup",
                                              "input": args, "id": call_id}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": call_id,
                                          "content": [{"type": "text", "text": text}]}]},
        ]
    return [
        {"role": "assistant", "content": [{"toolUse": {"name": "lookup", "input": args,
                                                        "toolUseId": call_id}}]},
        {"role": "user", "content": [{"toolResult": {"toolUseId": call_id,
                                                     "content": [{"text": text}, {"json": {"n": 3}}]}}]},
    ]


class AnalysisTests(unittest.TestCase):
    def test_detector_keeps_private_values_out_of_warnings(self):
        tokenizer = SimpleNamespace(count_text=len, count_messages=len)
        aligner = local.CacheAligner(local.CacheAlignerConfig(enabled=True))
        dynamic = "2026-12-13T21:05:00Z"
        sample = [{"role": "system", "content": dynamic + " " + "b" * 64},
                  {"role": "user", "content": [{"type": "text", "text": "東京"}]}]
        with self.assertLogs("headroom_analysis", "WARNING") as logs:
            result = aligner.apply(sample, tokenizer)
        self.assertIn("hex_hash=1, iso8601=1", result.warnings[0])
        self.assertNotIn(dynamic, str(logs.output))
        self.assertNotIn("b" * 64, str(logs.output))
        self.assertEqual(result.messages, sample)
        self.assertEqual(result.transforms_summary, {})
        result.messages[1]["content"][0]["text"] = "changed"
        self.assertEqual(sample[1]["content"][0]["text"], "東京")

    def test_distant_rereads_not_polling_or_twice(self):
        text = "json result " * 20
        gap = [{"role": "user", "content": "next"}] * 3
        first = tool_pair("openai", "a", {"k": 1}, text)
        second = tool_pair("openai", "b", {"k": 1}, text)
        third = tool_pair("openai", "c", {"k": 1}, text)
        history = first + second + gap + third
        transformed = deepcopy(history)
        transformed[1]["content"] = "<<ccr:sample>>"
        _, _, waste = parser.parse_messages(history, SimpleNamespace(count_text=len), transformed)
        self.assertEqual(waste.total(), len(text) + 4)
        self.assertEqual(waste.reread_compressed_tokens, waste.reread_tokens)

    def test_unclosed_markup_and_thresholds(self):
        tokenizer = SimpleNamespace(count_text=len)
        for text in ("<" * 30000, "{" * 30000, "<!--" * 15000, "{" + ". " * 249 + "}"):
            self.assertEqual(parser.detect_waste_signals(text, tokenizer).total(), 0)
        waste = parser.detect_waste_signals("{" + ". " * 250 + "}", tokenizer)
        self.assertEqual(waste.json_bloat_tokens, 502)


class PairedAnalysisTests(unittest.TestCase):
    def setUp(self):
        import headroom
        from headroom.tokenizers.estimator import EstimatingTokenCounter

        self.sdk = headroom
        self.ours = Tokenizer(EstimatingTokenCounter())
        self.theirs = headroom.Tokenizer(EstimatingTokenCounter())

    def test_three_protocols_and_repeated_calls(self):
        import headroom.parser as upstream

        for method in ("parse_messages", "parse_message_to_blocks", "detect_waste_signals"):
            self.assertEqual(inspect.signature(getattr(parser, method)), inspect.signature(getattr(upstream, method)))
        text = json.dumps([{"name": "item", "id": i} for i in range(120)])
        for protocol in ("openai", "anthropic", "bedrock"):
            first = tool_pair(protocol, "a", {"x": 1, "y": 2}, text)
            for distance, changed in ((0, False), (1, False), (2, False), (4, True)):
                with self.subTest(protocol=protocol, distance=distance, changed=changed):
                    gap = [{"role": "user", "content": "[Document 1] 文書"} for _ in range(distance)]
                    other = tool_pair(protocol, "b", {"y": 2, "x": 1}, text + ("!" if changed else ""))
                    history = first + gap + other
                    for replacement in ("<<ccr:sample>>", "Retrieve more: hash=abc", text, text + "<<ccr:a>>"):
                        wire = tool_pair(protocol, "a", {"x": 1, "y": 2}, replacement) + gap + other
                        actual = parser.parse_messages(history, self.ours, wire)
                        expected = upstream.parse_messages(history, self.theirs, wire)
                        self.assertEqual(records(actual), records(expected))
                        self.assertEqual(actual[2].reread_tokens > 0, distance >= 2)

    def test_block_order_overhead_and_waste(self):
        from headroom.parser import parse_messages

        history = [
            {"role": "user", "content": ["[Source: docs]", {"type": "tool_result", "tool_use_id": "x",
                "content": [{"type": "text", "text": "payload"}, {"type": "image"}]}]},
            {"role": "user", "content": [{"type": "tool_result", "content": {"v": 12}}]},
            {"role": "assistant", "tool_calls": [SimpleNamespace(id="c", function=SimpleNamespace(
                name="rows", arguments='{"q": 4}')), None]},
            {"role": "assistant", "content": "<p>hello</p><!--<a>copy</a>-->    \t" + "Z" * 64},
            {"role": "system", "content": "<!-- unclosed <html>  \n\n\n\n"},
            {"role": "user", "content": [{"type": "image", "source": {"data": "AA=="}}]},
            {"role": "custom", "content": 23},
            {},
        ]
        self.assertEqual(records(parser.parse_messages(history, self.ours)),
                         records(parse_messages(history, self.theirs)))

    def test_detector_scope_and_cache_policy(self):
        from headroom.utils import compute_messages_hash, compute_prefix_hash

        self.assertEqual(asdict(local.CacheAlignerConfig()), asdict(self.sdk.CacheAlignerConfig()))
        actual = local.CacheAligner(local.CacheAlignerConfig(enabled=True))
        expected = self.sdk.CacheAligner(self.sdk.CacheAlignerConfig(enabled=True))
        for frozen, text, tail in [(0, "最初", "a"), (2, "最初", "a"), (2, "最初", "b"),
                                   (2, "更新", "b"), (0, "更新", "b")]:
            source = [{"role": "system", "content": "固定"},
                      {"role": "tool", "content": text}, {"role": "user", "content": tail},
                      {"role": "system", "content": "補足"}]
            for allowed in (True, False):
                opts = dict(compression_policy=SimpleNamespace(cache_aligner_enabled=allowed))
                self.assertEqual(actual.should_apply(source, self.ours, **opts),
                                 expected.should_apply(source, self.theirs, **opts))
            ours = actual.apply(source, self.ours, frozen_message_count=frozen)
            theirs = expected.apply(source, self.theirs, frozen_message_count=frozen)
            self.assertEqual(asdict(ours), asdict(theirs))
            self.assertEqual(actual.get_alignment_score(source), expected.get_alignment_score(source))
            self.assertEqual(local.compute_messages_hash(source), compute_messages_hash(source))
            for count in (None, 0, 1, -1, len(source) + 2):
                self.assertEqual(local.compute_prefix_hash(source, count), compute_prefix_hash(source, count))
        self.assertEqual(local.compute_prefix_hash([]), compute_prefix_hash([]))
        date = "2024-03-23T11:00:00Z "
        for n in (0, 1, 9, 10, 13):
            source = [{"role": "system", "content": date * n}]
            self.assertEqual(actual.get_alignment_score(source), expected.get_alignment_score(source))


_FIXTURES = {
    "test_parser.py": "e02f4a1c757200b4c2e2abeeb5193a14c88e85a6d2772c4dce5c465f9f865fb7",
    "test_cache_aligner_detector_only.py": "1d8fb1c4f7562046a934c139a4879c5771fd0b177104f2bbb5d6b6e84b97d234",
}


def fixture_data(root):
    trees = {}
    for name, digest in _FIXTURES.items():
        raw = (root / name).read_bytes()
        if sha256(raw).hexdigest() != digest:
            raise ValueError("expected v0.46.0 fixture file: " + name)
        trees[name] = ast.parse(raw)
    messages, systems = [], []
    for fn in trees["test_parser.py"].body:
        if (isinstance(fn, ast.FunctionDef) and fn.name.endswith("_message")
                and isinstance(fn.body[-1], ast.Return)):
            messages.append(ast.literal_eval(fn.body[-1].value))
    for fn in trees["test_cache_aligner_detector_only.py"].body:
        if not isinstance(fn, ast.FunctionDef):
            continue
        literals = {}
        for node in fn.body:
            if not isinstance(node, ast.Assign) or not isinstance(node.targets[0], ast.Name):
                continue
            key = node.targets[0].id
            if isinstance(node.value, ast.Constant) and isinstance(node.value.value, str):
                literals[key] = node.value.value
            if key == "system_text":
                if isinstance(node.value, ast.JoinedStr):
                    systems.append("".join(part.value if isinstance(part, ast.Constant)
                                           else literals[part.value.id] for part in node.value.values))
                else:
                    systems.append(literals[key])
    if len(messages) != 7 or len(systems) != 7:
        raise ValueError("upstream fixture extraction changed")
    return messages, systems


def cross_check(root, process):
    import headroom
    from headroom.parser import parse_messages
    from headroom.tokenizers.estimator import EstimatingTokenCounter

    native = RustEstimator(stdin=process.stdin, stdout=process.stdout)
    ours, theirs = Tokenizer(native), headroom.Tokenizer(EstimatingTokenCounter())
    messages, systems = fixture_data(root)
    check = unittest.TestCase()
    for message in messages:
        check.assertEqual(records(parser.parse_messages([message], ours)), records(parse_messages([message], theirs)))
    left, right = local.CacheAligner(), headroom.CacheAligner()
    for text in systems:
        source = [{"role": "system", "content": text}, {"role": "user", "content": "hello"}]
        check.assertEqual(asdict(left.apply(source, ours)), asdict(right.apply(source, theirs)))
        check.assertEqual(left.get_alignment_score(source), right.get_alignment_score(source))
    return dict(fixture_sha256=_FIXTURES, parser_inputs=len(messages), detector_inputs=len(systems))


def run(root, binary):
    from headroom_reference import isolate_worker, offline_environment, verify_runtime

    if not sys.flags.isolated or not sys.dont_write_bytecode or not __debug__:
        raise SystemExit("use -I -B without -O")
    with tempfile.TemporaryDirectory() as tmp:
        with subprocess.Popen([binary], cwd=tmp, env=offline_environment(tmp),
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE) as process:
            try:
                blocked = isolate_worker(tmp)
                verify_runtime()
                suite = unittest.defaultTestLoader.loadTestsFromModule(sys.modules[__name__])
                if not unittest.TextTestRunner().run(suite).wasSuccessful():
                    raise SystemExit(1)
                logging.disable(logging.WARNING)
                report = cross_check(root, process)
                process.stdin.close()
                if process.wait(timeout=10) or blocked:
                    raise SystemExit("estimator failed or forbidden I/O")
                print(json.dumps(report, sort_keys=True))
            finally:
                if process.poll() is None:
                    process.kill()


if __name__ == "__main__":
    if len(sys.argv) != 3:
        raise SystemExit("usage: python -I -B verify_analysis.py /path/to/tests /trusted/path/to/sdk_046")
    run(*[Path(path).resolve(strict=True) for path in sys.argv[1:]])
