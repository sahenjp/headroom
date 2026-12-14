"""Metric history checks: python -IBS verify_metric_history.py; pinned -IB --reference."""

from __future__ import annotations

from dataclasses import asdict, replace
from datetime import datetime, timedelta, timezone
import inspect
import json
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from headroom_analysis import CacheAligner, RequestMetrics, compute_messages_hash, compute_prefix_hash
from headroom_local import Tokenizer
from headroom_metric_history import MetricHistory
from headroom_parser import parse_messages

_START = datetime(2026, 1, 1, microsecond=1234)
_JST = timezone(timedelta(hours=9))


def _records():
    records = []
    for i in range(105):
        stamp = _START + timedelta(seconds=i // 2)
        if i % 2:
            stamp = stamp.replace(tzinfo=timezone.utc).astimezone(_JST)
        records.append(RequestMetrics(
            f"id-{i:03d}", stamp, "東京" if i % 2 else "demo", False,
            "audit" if i == 2 else "simulate" if i % 7 == 0 else "optimize",
            1024 + i, 1026, tokens_output=i, cached_tokens=i // 3,
            cache_alignment_score=float(i % 10), transforms_applied=["local"],
            block_breakdown={"tool_result": 50},
            waste_signals={"json_bloat": 1, "repetition": 2, "reread": 50, "reread_compressed": 15},
        ))
    return records


def _threshold_rows(extra):
    # Reach all four strict recommendation boundaries together, then cross them.
    score = 50 - extra
    rows = [RequestMetrics("tool", _START, "demo", False, "optimize", 60_000 + 2 * extra, 0,
                           cache_alignment_score=score, waste_signals={"json_bloat": 10_000 + extra,
                                                                      "reread": 12, "reread_compressed": 8})]
    return rows + [RequestMetrics(str(i), _START, "demo", False, "audit", 0, 0,
                                  cache_alignment_score=score) for i in range(2 + extra)]


class HistoryTests(unittest.TestCase):
    def test_report_preview(self):
        for records, titles in (
            ([], ["Improve Cache Alignment", "Get Started"]),
            (_records()[:1], ["Improve Cache Alignment", "Get Started"]),
            (_threshold_rows(0), ["Continue Monitoring"]),
            (_threshold_rows(1), ["Improve Cache Alignment", "Enable Tool Output Compression",
                                  "Review Rolling Window Settings", "Switch to Optimize Mode", "Continue Monitoring"]),
        ):
            history = MetricHistory(records)
            view = history.report_preview()
            self.assertEqual([r["title"] for r in view["recommendations"]], titles)
            self.assertEqual(view["stats"]["estimated_savings"], "unavailable")
            self.assertEqual(view["period"], "All time")
            view["recommendations"].clear()
            self.assertEqual(len(history.report_preview()["recommendations"]), len(titles))
            self.assertNotIn("estimated_savings", history.report_data()["stats"])
            self.assertNotIn("estimated_savings", history.get_summary())
        # Calendar labels stay local even when the UTC interval crosses midnight.
        history = MetricHistory(_records())
        start = datetime(2026, 1, 1, tzinfo=_JST)
        end = _START.replace(tzinfo=timezone.utc)
        self.assertEqual(history.report_preview(start)["period"], "Since 2026-01-01")
        self.assertEqual(history.report_preview(end_time=end)["period"], "Until 2026-01-01")
        view = history.report_preview(start, end)
        self.assertEqual(view["period"], "2026-01-01 to 2026-01-01")
        self.assertEqual(view["stats"]["total_requests"], 2)

    def test_summary_is_not_page_limited_or_clamped(self):
        history = MetricHistory(_records())
        self.assertEqual(len(history.get_metrics()), 100)
        self.assertEqual(history.get_metrics(limit=0), [])
        self.assertEqual([r.request_id for r in history.get_metrics(_START, _START)], ["id-001", "id-000"])
        self.assertEqual(history.get_summary(_START, _START)["total_tokens_saved"], -3)
        stats = history.get_summary()
        self.assertEqual((stats["total_requests"], stats["total_tokens_saved"], stats["avg_tokens_saved"]),
                         (105, 5250, 50.0))
        self.assertEqual((stats["audit_count"], stats["optimize_count"]), (1, 89))
        report = history.report_data()
        self.assertEqual(report["stats"]["tpm_multiplier"], stats["total_tokens_before"] / stats["total_tokens_after"])
        totals = {bar["label"]: bar["tokens"] for bar in report["waste_histogram"]}
        self.assertEqual(totals["History Bloat"], 4950)
        self.assertEqual(totals["Re-served Tool Results"], 5250)
        self.assertEqual(totals["Re-served After Compression"], 1575)
        self.assertEqual([r["request_id"] for r in report["top_requests"]],
                         [f"id-{i:03d}" for i in range(104, 94, -1)])
        self.assertEqual(MetricHistory([]).report_data()["stats"]["tpm_multiplier"], 1.0)
        self.assertTrue(all(b["percentage"] == 0 for b in MetricHistory([]).report_data()["waste_histogram"]))

    def test_isolation_and_fail_closed(self):
        row = _records()[0]
        snapshot = MetricHistory([row])
        row.block_breakdown.clear()
        row.waste_signals.clear()
        row.transforms_applied.append("mutated")
        copy = snapshot.get_metrics()[0]
        copy.block_breakdown.clear()
        copy.waste_signals.clear()
        copy.transforms_applied.clear()
        self.assertEqual(snapshot.get_metrics(), _records()[:1])
        self.assertNotIn("id-000", repr(snapshot))
        with self.assertRaisesRegex(ValueError, "duplicate"):
            MetricHistory([row, row])
        with self.assertRaises(ValueError):
            MetricHistory([row] * 4097)

        class Foreign:
            def __deepcopy__(self, memo):
                raise AssertionError("foreign copy hook ran")

            def __iter__(self):
                raise AssertionError("foreign iterator ran")

        for records in (Foreign(), [replace(row, block_breakdown=Foreign())],
                        [replace(row, cache_alignment_score=float("nan"))],
                        [replace(row, request_id="x" * 4097)], [replace(row, tokens_input_before=True)],
                        [replace(row, transforms_applied=[Foreign()])], [replace(row, error=Foreign())]):
            with self.assertRaises(ValueError):
                MetricHistory(records)


class _Fixture:
    """Only test doubles at the final transport edge, no imports or networking."""

    def __init__(self):
        self.chat = SimpleNamespace(completions=SimpleNamespace(create=self.openai))
        self.messages = SimpleNamespace(create=self.anthropic)
        self.closed = 0

    def openai(self, *, model, messages, stream):
        if model == "fixture-error":
            raise ValueError("fixture rejection")
        if stream:
            def chunks():
                try:
                    yield "alpha"
                    yield "beta"
                finally:
                    self.closed += 1

            return chunks()
        if model == "local-estimation-v046":
            # Synthetic fixture only: remember the exact wire the SDK produced.
            self.wire = json.loads(json.dumps(messages))
        details = SimpleNamespace(cached_tokens=11)
        return SimpleNamespace(usage=SimpleNamespace(completion_tokens=42, prompt_tokens_details=details))

    def anthropic(self, *, model, messages, max_tokens):
        return SimpleNamespace(usage=SimpleNamespace(output_tokens=13, cache_read_input_tokens=7))


def _reference(path, original):
    import headroom as sdk
    from headroom.tokenizers.estimator import EstimatingTokenCounter

    class Local(sdk.Provider):
        name = "offline-history"

        def get_token_counter(self, model):
            return EstimatingTokenCounter()

        def get_context_limit(self, model):
            return 200_000

        def supports_model(self, model):
            return True

    config = sdk.HeadroomConfig(discover_pipeline_extensions=False, default_mode=sdk.HeadroomMode.AUDIT)
    config.cache_optimizer.enabled = False
    return sdk.HeadroomClient(original_client=original, provider=Local(), config=config,
                              store_url="sqlite://" + str(path))


class PairedHistoryTests(unittest.TestCase):
    def test_unpriced_report_inputs(self):
        import headroom as sdk
        from headroom.reporting.generator import (
            _build_waste_histogram, _generate_recommendations, _get_top_waste_requests,
        )
        from headroom.storage import SQLiteStorage

        for rows in ([], _records(), _threshold_rows(0), _threshold_rows(1)):
            history = MetricHistory(rows)
            with SQLiteStorage(":memory:") as store:
                for row in rows:
                    store.save(sdk.RequestMetrics(**asdict(row)))
                for lo, hi, period in ((None, None, "All time"), (_START, None, "Since 2026-01-01"),
                                       (None, _START, "Until 2026-01-01"),
                                       (_START + timedelta(days=1), _START, "2026-01-02 to 2026-01-01")):
                    stats = store.get_summary_stats(lo, hi)
                    before, after = stats["total_tokens_before"], stats["total_tokens_after"]
                    stats["tpm_multiplier"] = before / max(after, 1) if before else 1.0
                    stats["estimated_savings"] = "unavailable"
                    bars = _build_waste_histogram(store, lo, hi)
                    top = _get_top_waste_requests(store, lo, hi)
                    self.assertEqual(history.report_preview(lo, hi), dict(
                        period=period, stats=stats, waste_histogram=bars, top_requests=top,
                        recommendations=_generate_recommendations(stats, bars, top),
                    ))

    def test_public_create_usage_failure_and_stream_close(self):
        from headroom.tokenizers.estimator import EstimatingTokenCounter

        original = _Fixture()
        history = [{"role": "system", "content": "Use a stable prefix."},
                   {"role": "user", "content": "Local audit fixture."}]
        expected = []
        with tempfile.TemporaryDirectory() as tmp, _reference(Path(tmp) / "audit.db", original) as client:
            for model, output, cached, error in (
                ("fixture-openai", 42, 11, None), ("fixture-anthropic", 13, 7, None),
                ("fixture-stream", None, None, None), ("fixture-error", None, None, "fixture rejection"),
            ):
                if model == "fixture-anthropic":
                    client.messages.create(model=model, messages=history, max_tokens=123)
                elif model == "fixture-stream":
                    stream = client.chat.completions.create(model=model, messages=history, stream=True)
                    self.assertEqual(next(stream), "alpha")
                    self.assertEqual(client.get_metrics(model=model), [])
                    stream.close()
                    stream.close()
                    self.assertEqual(original.closed, 1)
                elif error is not None:
                    with self.assertRaisesRegex(ValueError, error):
                        client.chat.completions.create(model=model, messages=history)
                else:
                    client.chat.completions.create(model=model, messages=history)
                # The client chooses the opaque ID and clock; the other 23
                # fields are computed independently from the request fixture.
                row, = client.get_metrics(model=model)
                tok = Tokenizer(EstimatingTokenCounter(), model)
                _, breakdown, waste = parse_messages(history, tok)
                count = tok.count_messages(history)
                expected.append(RequestMetrics(
                    row.request_id, row.timestamp, model, model == "fixture-stream", "audit", count, count,
                    tokens_output=output, cached_tokens=cached, block_breakdown=breakdown,
                    waste_signals=waste.to_dict(), cache_alignment_score=CacheAligner().get_alignment_score(history),
                    stable_prefix_hash=compute_prefix_hash(history), messages_hash=compute_messages_hash(history),
                    error=error,
                ))
            local = MetricHistory(expected)
            self.assertEqual([asdict(r) for r in local.get_metrics()], [asdict(r) for r in client.get_metrics()])
            self.assertEqual(local.get_summary(), client.get_summary())
            self.assertEqual(client.get_stats()["session"]["requests_total"], 4)

    def test_optimized_wire_drives_signed_summary_and_report(self):
        from headroom import expand_compacted
        from headroom.reporting.generator import _build_waste_histogram, _get_top_waste_requests
        from headroom.storage import SQLiteStorage
        from headroom.tokenizers.estimator import EstimatingTokenCounter
        from headroom.transforms.compaction_codec import same_json

        model = "local-estimation-v046"
        rows = [{"id": i, "status": "正常", "amount": i / 4} for i in range(140)]
        history = [
            {"role": "assistant", "content": "", "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "list_rows", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "c1", "content": json.dumps(rows, ensure_ascii=False)},
            *({"role": "user", "content": str(i)} for i in range(4)),
        ]
        original = _Fixture()
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "wire.db"
            with _reference(target, original) as client, SQLiteStorage(str(target)) as storage:
                client.chat.completions.create(model=model, messages=json.loads(json.dumps(history)),
                                               headroom_mode="optimize")
                row, = client.get_metrics()
                self.assertTrue(same_json(expand_compacted(original.wire[1]["content"]), rows))
                tok = Tokenizer(EstimatingTokenCounter(), model)
                before, after = tok.count_messages(history), tok.count_messages(original.wire)
                self.assertGreater(before, after)
                _, breakdown, waste = parse_messages(history, tok)
                # Derive report inputs independently. Router label parity is
                # not asserted and no synthetic route names are injected.
                expected = RequestMetrics(
                    row.request_id, row.timestamp, model, False, "optimize", before, after,
                    tokens_output=42, cached_tokens=11, block_breakdown=breakdown,
                    waste_signals=waste.to_dict(), cache_alignment_score=CacheAligner().get_alignment_score(history),
                    messages_hash=compute_messages_hash(history), stable_prefix_hash=compute_prefix_hash(original.wire),
                )
                snapshot = MetricHistory([expected])
                self.assertEqual(snapshot.get_summary(), client.get_summary())
                self.assertEqual(snapshot.get_metrics()[0].stable_prefix_hash, row.stable_prefix_hash)
                self.assertEqual(row.messages_hash, expected.messages_hash)
                self.assertEqual(row.block_breakdown, breakdown)
                self.assertEqual(row.waste_signals, waste.to_dict())
                report = snapshot.report_data()
                self.assertEqual(report["waste_histogram"], _build_waste_histogram(storage, None, None))
                self.assertEqual(report["top_requests"], _get_top_waste_requests(storage, None, None))
                self.assertEqual(client.get_stats()["session"]["tokens_saved_total"], before - after)

    def test_public_query_and_sqlite_report_inputs(self):
        import headroom as sdk
        from headroom.reporting.generator import _build_waste_histogram, _get_top_waste_requests
        from headroom.storage import SQLiteStorage

        records = _records()
        snapshot = MetricHistory(records)
        for method in ("get_metrics", "get_summary"):
            self.assertEqual(str(inspect.signature(getattr(MetricHistory, method))),
                             str(inspect.signature(getattr(sdk.HeadroomClient, method))))
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "seed.db"
            with _reference(target, None) as client, SQLiteStorage(str(target)) as storage:
                for row in records:
                    storage.save(sdk.RequestMetrics(**asdict(row)))
                for filters in ({}, {"limit": 0}, {"limit": 101}, {"model": "東京", "limit": 7},
                                {"model": ""}, {"mode": "simulate"}, {"mode": "optimize", "model": "demo"}):
                    self.assertEqual([asdict(r) for r in snapshot.get_metrics(**filters)],
                                     [asdict(r) for r in client.get_metrics(**filters)])
                for owner in (client, snapshot):
                    with self.assertRaisesRegex(ValueError, "^limit must be non-negative, got -1$"):
                        owner.get_metrics(limit=-1)
                for lo, hi in ((None, None), (_START, _START), (_START, _START + timedelta(seconds=7)),
                               (_START + timedelta(days=1), _START), (records[1].timestamp, records[7].timestamp)):
                    self.assertEqual([asdict(r) for r in snapshot.get_metrics(lo, hi)],
                                     [asdict(r) for r in client.get_metrics(lo, hi)])
                    self.assertEqual(snapshot.get_summary(lo, hi), client.get_summary(lo, hi))
                    # The v0.46 report helpers compare naive UTC wall times.
                    if lo is not None and lo.tzinfo is not None:
                        continue
                    view = snapshot.report_data(lo, hi)
                    self.assertEqual(view["waste_histogram"], _build_waste_histogram(storage, lo, hi))
                    self.assertEqual(view["top_requests"], _get_top_waste_requests(storage, lo, hi))


if __name__ == "__main__":
    if not __debug__ or sys.argv[1:] not in ([], ["--reference"]):
        raise SystemExit("usage: python -IB verify_metric_history.py [--reference]")
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(HistoryTests)
    with tempfile.TemporaryDirectory() as tmp:
        if "--reference" in sys.argv:
            from headroom_reference import isolate_worker, verify_runtime

            blocked = isolate_worker(tmp)
            verify_runtime()
            suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(PairedHistoryTests))
        else:
            blocked = []
        if not unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful() or blocked:
            raise SystemExit(1)
