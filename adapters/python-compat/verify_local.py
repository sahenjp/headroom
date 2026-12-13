"""Compare the independent SDK facade and the sdk_046 Rust example, offline."""
from __future__ import annotations

import inspect
import io
import json
import random
import subprocess
import sys
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))

import headroom_local as local


class LocalTests(unittest.TestCase):
    def test_rejects_stale_or_invalid_estimates(self):
        for bad in (b"", b"{}", b'{"ok":false}\n', b'{"ok":-1}\n', b"X" * 5000):
            reader = io.BytesIO(bad + (b'{"ok":99}\n' if bad else b''))
            counter = local.RustEstimator(stdin=io.BytesIO(), stdout=reader)
            with self.assertRaises((RuntimeError, ValueError)):
                counter.count_text("a")
            with self.assertRaises(RuntimeError):
                counter.count_text("b")

    def test_checked_dispatch_and_waste(self):
        tokenizer = local.Tokenizer(None)
        self.assertFalse(tokenizer.available)
        with self.assertRaises(AttributeError):
            tokenizer.count_text("a")
        signals = local.WasteSignals(1, 2, 3, 4, 5, 6, 7, 8)
        self.assertEqual(signals.total(), 28)
        self.assertEqual(signals.to_dict()["reread_compressed"], 8)


class PairedTests(unittest.TestCase):
    def test_sdk_dispatch_and_public_shapes(self):
        import headroom

        class Probe:
            def __bool__(self):
                return False

            def count_text(self, text):
                if text is None:
                    raise LookupError("counter stopped")
                return 41

            def count_message(self, message):
                return 73

            def count_messages(self, messages):
                self.last_batch = messages
                return 501

        for name in local.__all__:
            if name == "RustEstimator":
                continue
            target = getattr(headroom, name)
            supplied = getattr(local, name)
            self.assertIsNot(supplied, target)
            self.assertEqual(str(inspect.signature(supplied)), str(inspect.signature(target)))
        probe = Probe()
        batch = [{"role": "user", "content": "件名"}]
        for api in (local, headroom):
            self.assertIsInstance(probe, api.TokenCounter)
            self.assertNotIsInstance(object(), api.TokenCounter)
            tokenizer = api.Tokenizer(token_counter=probe, model="label")
            self.assertTrue(tokenizer.available)
            self.assertFalse(api.Tokenizer(None).available)
            self.assertEqual(tokenizer.model, "label")
            self.assertEqual(tokenizer.count_text(text="a"), 41)
            self.assertEqual(tokenizer.count_message(message=batch[0]), 73)
            self.assertEqual(tokenizer.count_messages(messages=batch), 501)
            self.assertIs(probe.last_batch, batch)
            self.assertEqual(api.count_tokens_text("a", token_counter=probe), 41)
            self.assertEqual(api.count_tokens_messages(batch, probe), 501)
            with self.assertRaisesRegex(LookupError, "counter stopped"):
                api.count_tokens_text(None, probe)
            with self.assertRaises(TypeError):
                api.count_tokens_messages(batch)

    def test_sdk_waste(self):
        import headroom
        for values in waste_cases():
            actual, expected = local.WasteSignals(*values), headroom.WasteSignals(*values)
            self.assertEqual(actual.total(), expected.total())
            self.assertEqual(list(actual.to_dict().items()), list(expected.to_dict().items()))
            actual.reread_compressed_tokens += 500
            self.assertEqual(actual.total(), expected.total())


def waste_cases():
    yield ()
    yield (2**63 - 1,) * 8
    yield (-2**63,) * 8
    rng = random.Random(4600)
    for _ in range(128):
        yield tuple(rng.randint(-100, 10000) for _ in range(8))


def compare_native(worker):
    import headroom
    from headroom.tokenizers.estimator import EstimatingTokenCounter

    check = unittest.TestCase()
    native = local.RustEstimator(stdin=worker.stdin, stdout=worker.stdout)
    official = EstimatingTokenCounter()
    rust, sdk = local.Tokenizer(native), headroom.Tokenizer(official)
    check.assertIsInstance(native, headroom.TokenCounter)
    texts = [
        "", "abcde", "レコード 条件", "🐧\n서울 𠀀", "ᄀᄂᄃᄅ", "文字" * 30001,
        "fn test() -> u8 { 42 }", "def ok():\n    return True",
        '  {"a":true,"b":22}', '[{"id":3}]', "[broken",
        "https://invalid.example/path?qa=3&next=p/q", "http://example.invalid",
        "550e8400-e29b-41d4-a716-446655440000", "if (x) { y();\n}\n",
    ]
    texts += ["https://a.b/a" + chr(code) + "//" for code in range(28, 32)]
    rng = random.Random(46)
    for size in range(256):
        texts.append("".join(rng.choices("名Σ9テ😀_\t\nkㄚ한ﾊ!}", k=size)))
    for text in texts:
        check.assertEqual(rust.count_text(text), sdk.count_text(text))
        check.assertEqual(local.count_tokens_text(text, native),
                          headroom.count_tokens_text(text, official))

    messages = [{"role": "user", "content": text} for text in texts[::5]]
    messages.extend([
        {}, {"content": None}, {"name": "a", "role": "assistant", "content": "hello"},
        {"content": {"type": "image"}}, {"content": [{"type": "audio"}, {"text": "a"}]},
        {"content": [{"type": "tool_result", "content": [{"type": "image"}, "x"]}]},
        {"role": "assistant", "tool_calls": [
            {"id": "abc", "function": {"name": "find", "arguments": '{"q":"京都"}'}}]},
        {"role": "assistant", "function_call": {"name": "x", "arguments": "1234"}},
        {"role": "assistant", "content": [{"type": "tool_use", "name": "tools",
                                            "input": {"features": ["京都", "🙂", False, 4]}}]},
        {"role": "user", "content": [{"toolResult": {"content": [{"text": "東京"}]}}]},
    ])
    for message in messages:
        check.assertEqual(rust.count_message(message), sdk.count_message(message))
    for index in range(len(messages) + 1):
        batch = messages[:index]
        check.assertEqual(rust.count_messages(batch), sdk.count_messages(batch))
        check.assertEqual(local.count_tokens_messages(batch, native),
                          headroom.count_tokens_messages(batch, official))

    signals = list(waste_cases())
    for values in signals:
        expected = headroom.WasteSignals(*values)
        check.assertEqual(native.waste(local.WasteSignals(*values)),
                          {"total": expected.total(), "values": expected.to_dict()})
    with check.assertRaises(ValueError):
        rust.count_message({"content": {"type": "document"}})
    with check.assertRaises(ValueError):
        rust.count_text("x" * (2 * 1024 * 1024))
    with ThreadPoolExecutor(max_workers=4) as pool:
        check.assertEqual(list(pool.map(rust.count_text, texts)), list(map(sdk.count_text, texts)))

    return dict(texts=len(texts), messages=len(messages), batches=len(messages) + 1,
                waste=len(signals), concurrent=len(texts))


def run(binary):
    from headroom_reference import isolate_worker, offline_environment, verify_runtime

    if not sys.flags.isolated or not sys.dont_write_bytecode or not __debug__:
        raise SystemExit("run with -I -B, without -O")
    with tempfile.TemporaryDirectory() as tmp:
        # Only the explicitly supplied local test executable; no shell, network
        # configuration, provider credentials, user environment, or downloads.
        with subprocess.Popen([str(binary)], cwd=tmp, env=offline_environment(tmp),
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE) as worker:
            try:
                blocked = isolate_worker(tmp)
                verify_runtime()
                suite = unittest.defaultTestLoader.loadTestsFromModule(sys.modules[__name__])
                if not unittest.TextTestRunner().run(suite).wasSuccessful():
                    raise SystemExit(1)
                report = compare_native(worker)
                worker.stdin.close()
                if worker.wait(timeout=10) or blocked:
                    raise SystemExit("worker failure or forbidden I/O")
                print(json.dumps(report, sort_keys=True))
            finally:
                if worker.poll() is None:
                    worker.kill()


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("usage: python -I -B verify_local.py /trusted/path/to/sdk_046")
    run(Path(sys.argv[1]).resolve(strict=True))
