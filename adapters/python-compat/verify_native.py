"""Isolated local SDK checks. No wheel, Rust, service, model or Python site.

    python3 -IBS verify_native.py [path/to/compaction_codec/cases.json]

With the optional pinned upstream fixture file, also run the same public
codec checks used by verify_codec.py. This is a supplementary suite; it does
not assert class identity with or replace any existing bridge test.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import sys
import unittest
from dataclasses import asdict, replace
from pathlib import Path


class NoBridge:
    """Fail even on an optional attempt to import a reference implementation."""

    def find_spec(self, fullname, path=None, target=None):
        if fullname.split(".")[0] in {"headroom", "headroom_reference", "headroom_rust_sdk"}:
            raise AssertionError(f"unexpected dependency: {fullname}")


class NativeTests(unittest.TestCase):
    def test_exports(self):
        self.assertEqual(len(set(sdk.__all__)), len(sdk.__all__))
        for name in sdk.__all__:
            self.assertIsNotNone(getattr(sdk, name))
        for name in ("headroom", "headroom_reference", "headroom_rust_sdk"):
            self.assertNotIn(name, sys.modules)

    def test_options(self):
        base = sdk.CompressConfig()
        self.assertTrue(base.compress_system_messages)
        self.assertFalse(base.compress_user_messages)
        self.assertEqual((base.protect_recent, base.min_tokens_to_compress), (4, 250))
        agent = replace(base, mode="agent", diagnostics=True, verify_lossless=True)
        self.assertIsNone(base.mode)
        self.assertEqual(agent, sdk.CompressConfig(**asdict(agent)))
        self.assertRaises(TypeError, sdk.CompressConfig, unknown=True)

    def test_results(self):
        messages = [{"role": "tool", "content": "[0]{}\n"}]
        d = sdk.MessageDecision(1, "tool", 70, 30, "compressed")
        r = sdk.CompressResult(messages, 70, 30, 40, diagnostics=[d], lossless=True)
        r.transforms_applied.append("smart_crusher")
        self.assertEqual(sdk.CompressResult(messages).transforms_applied, [])
        self.assertIs(r.messages, messages)
        self.assertEqual(asdict(r)["diagnostics"][0]["action"], "compressed")
        s = sdk.SimulationResult(70, 30, 40, r.transforms_applied, "estimate",
                                 messages, {"tool": 30}, {}, "hash", 0.5)
        self.assertEqual(s, sdk.SimulationResult(**asdict(s)))
        self.assertRaises(TypeError, sdk.SimulationResult)
        self.assertRaises(TypeError, sdk.CompressResult)

    def test_errors(self):
        for cls in (sdk.ConfigurationError, sdk.ProviderError, sdk.StorageError,
                    sdk.CompressionError, sdk.TokenizationError, sdk.CacheError,
                    sdk.ValidationError, sdk.TransformError):
            err = cls("invalid", {"column": "値", "index": 2})
            self.assertIsInstance(err, sdk.HeadroomError)
            self.assertEqual(err.args, ("invalid",))
            self.assertEqual(str(err), "invalid (column=値, index=2)")
            self.assertEqual(str(cls("invalid")), "invalid")

    def test_provider(self):
        class TinyProvider(sdk.Provider):
            name = "test"

            def get_token_counter(self, model):
                raise NotImplementedError

            def get_context_limit(self, model):
                return 4096

            def supports_model(self, model):
                return model == "example"

        self.assertRaises(TypeError, sdk.Provider)
        provider = TinyProvider()
        self.assertIsNone(provider.estimate_cost(10, 1, "example"))
        self.assertEqual(provider.get_output_buffer("example"), 4000)
        self.assertEqual(provider.get_output_buffer("example", 512), 512)

    def test_memory_config(self):
        self.assertEqual(sdk.ScopeLevel("session"), sdk.ScopeLevel.SESSION)
        self.assertEqual(sdk.MemoryConfig(db_path="sample.db").db_path, Path("sample.db"))
        for field in ("vector_dimension", "hnsw_m", "hnsw_ef_search",
                      "hnsw_ef_construction", "cache_max_size"):
            with self.assertRaisesRegex(ValueError, field):
                sdk.MemoryConfig(**{field: 0})
        self.assertRaises(ValueError, sdk.MemoryConfig, embedder_backend=sdk.EmbedderBackend.OPENAI)
        self.assertNotIn("placeholder", repr(sdk.MemoryConfig(openai_api_key="placeholder")))

    def test_structural_gate(self):
        for render in ("[1]{n:int}\n", "__buckets:kind", " [３+]{a:table}\n"):
            self.assertTrue(sdk.is_compacted(render))
            self.assertTrue(sdk.is_compacted(json.dumps(render)))
            self.assertIsNone(sdk.expand_compacted(render))
        for text in ("", "[]", "[+]{a:table}", "[1]{\n}"):
            self.assertFalse(sdk.is_compacted(text))

    def test_detector_budget(self):
        from unittest.mock import patch
        import headroom_decoder as decoder

        self.assertEqual(decoder._MAX_BYTES, 64 << 20)
        for text in ("[0]{}\n", "__buckets:界", "[1]{v:string}\n" + "界" * 32769 + "\n"):
            for value in (text, json.dumps(text, ensure_ascii=False), json.dumps(text)):
                size = len(value.encode())
                with patch.object(decoder, "_MAX_BYTES", size):
                    self.assertTrue(sdk.is_compacted(value))
                with patch.object(decoder, "_MAX_BYTES", size - 1), patch.object(
                    decoder, "_unwrap", side_effect=AssertionError("decoded over-budget input")
                ):
                    self.assertFalse(sdk.is_compacted(value))
        for bad in (None, b"[0]{}", "[0]{}\n\ud800", json.dumps("[0]{}\n\ud800")):
            self.assertFalse(sdk.is_compacted(bad))

    def test_total_limits(self):
        from unittest.mock import patch
        import headroom_decoder as decoder

        empty = "[1]{}\n\n"
        value = "[1]{k:string}\n界\n"
        nested = '[1+]{data:table}\n"[2]{}\n\n\n"\n'
        buckets = "__buckets:k\n__order:0,1\n__key:a\n" + empty + "__key:b\n" + empty
        for limit, admitted, text in (
            ("_MAX_DECODE_BYTES", len(value.encode()), value),
            ("_MAX_DECODE_BYTES", len(json.dumps(value)), json.dumps(value)),
            ("_MAX_ROWS", 3, nested),
            ("_MAX_ROWS", 2, buckets),
            ("_MAX_UNITS", 2, empty),
            ("_MAX_OUTPUT_UTF8", 4, value),
            ("_MAX_MATERIAL", 512, empty),
        ):
            with self.subTest(limit=limit), patch.object(decoder, limit, admitted):
                self.assertIsNotNone(sdk.expand_compacted(text))
            with self.subTest(limit=limit), patch.object(decoder, limit, admitted - 1):
                self.assertIsNone(sdk.expand_compacted(text))

    def test_expanded_values_and_json_budget(self):
        from unittest.mock import patch
        import headroom_decoder as decoder

        text = '[2]{k:string} __dict:1\n@k=["界"]\n0\n0\n'
        # Legend payload (7 bytes) plus two written key/value pairs (4 each).
        with patch.object(decoder, "_MAX_OUTPUT_UTF8", 15):
            self.assertEqual(sdk.expand_compacted(text), [{"k": "界"}, {"k": "界"}])
        with patch.object(decoder, "_MAX_OUTPUT_UTF8", 14):
            self.assertIsNone(sdk.expand_compacted(text))
        cell = '[1]{v:json}\n"[1,2]"\n'
        self.assertEqual(sdk.expand_compacted(cell), [{"v": [1, 2]}])
        with patch.object(decoder, "_MAX_UNITS", 6), patch.object(
            decoder.json, "loads", side_effect=AssertionError("JSON parsed before admission")
        ):
            self.assertIsNone(sdk.expand_compacted(cell))

    def test_legend(self):
        table = '[5]{v:string?} __dict:1\n@v=["界"]\n0\n\nnull\n""\n"null"\n'
        values = [{"v": "界"}, {}, {"v": None}, {"v": ""}, {"v": "null"}]
        self.assertEqual(sdk.expand_compacted(table), values)
        self.assertEqual(sdk.expand_compacted(json.dumps(table)), values)
        self.assertIsNone(sdk.expand_compacted(table.replace("\n0\n", "\n1\n")))

    def test_nested(self):
        table = '[1+]{a.x:table,a.y:bool}\n"[1]{s:string}\n""a,b""\n",true\n'
        row = sdk.expand_compacted(table)[0]["a"]
        self.assertIs(row["y"], True)
        self.assertEqual(row["x"], [{"s": "a,b"}])
        self.assertIsNone(sdk.expand_compacted(table.replace("1+", "1")))

    def test_buckets(self):
        table = ("__buckets:name\n__order:1,0*2\n"
                 "__key:a\n[2]{k:int}\n2\n3\n__key:b\n[1]{v:json}\n[1]\n")
        self.assertEqual(sdk.expand_compacted(table), [{"v": [1]}, {"k": 2}, {"k": 3}])
        self.assertIsNone(sdk.expand_compacted(table.replace("0*2", "0*3")))

    def test_strict(self):
        for raw in ("[1]{n:int}\n1\ntrailing", "[1]{n:int}\ntrue\n",
                    "[1]{t:string}\n__dropped:1\n", "[1]{v:json}\n" + "1" * 641 + "\n",
                    '[1]{v:json}\n"{""_compaction"":1}"\n', "[1]{a:int,a.b:int}\n1,2\n"):
            self.assertIsNone(sdk.expand_compacted(raw))
        self.assertEqual(sdk.expand_compacted("[1]{n:json}\nNaN\n"), [{"n": "NaN"}])
        self.assertEqual(repr(sdk.expand_compacted("[1]{n:float}\n-0.0\n")[0]["n"]), "-0.0")


def main():
    global sdk
    if not (sys.flags.isolated and sys.flags.no_site and sys.dont_write_bytecode):
        raise SystemExit("run with python3 -IBS")
    parser = argparse.ArgumentParser()
    parser.add_argument("cases", type=Path, nargs="?")
    args = parser.parse_args()
    sys.meta_path.insert(0, NoBridge())
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import headroom_native as sdk

    suite = unittest.defaultTestLoader.loadTestsFromTestCase(NativeTests)
    if not unittest.TextTestRunner().run(suite).wasSuccessful():
        raise SystemExit(1)
    if args.cases:
        from verify_codec import FIXTURE, check, public

        with args.cases.open("rb") as fp:
            data = fp.read(498469)
        check(len(data) == 498468 and hashlib.sha256(data).hexdigest() == FIXTURE)
        cases = json.loads(data)
        check(len(cases) == len({case["name"] for case in cases}) == 193)
        arrays, rejected, exact = public(sdk.expand_compacted, cases)
        print(f"codec {FIXTURE} arrays={arrays} rejected={rejected} exact={exact}")


if __name__ == "__main__":
    main()
