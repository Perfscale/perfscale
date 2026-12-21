#!/usr/bin/env python3
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from bench_compare import collect


class BenchCompareTests(unittest.TestCase):
    def test_detects_rps_regression(self):
        old = {"throughput": [{"label": "perfscale", "rps": 1000}]}
        new = {"throughput": [{"label": "perfscale", "rps": 700}]}
        self.assertEqual(list(collect(old, new))[0], ("throughput/perfscale rps", 1000, 700, True))

    def test_latency_lower_is_better(self):
        old = {"http2": [{"label": "k6", "p95_ms": 10}]}
        new = {"http2": [{"label": "k6", "p95_ms": 20}]}
        self.assertEqual(list(collect(old, new))[0], ("http2/k6 p95_ms", 10, 20, False))

    def test_http3_error_rate_lower_is_better(self):
        old = {"http3": [{"label": "oha", "err_pct": 1.0}]}
        new = {"http3": [{"label": "oha", "err_pct": 5.0}]}
        self.assertEqual(list(collect(old, new))[0], ("http3/oha err_pct", 1.0, 5.0, False))

    def test_rss_lower_is_better(self):
        old = {"http3": [{"label": "quic-go", "rss_mib": 40}]}
        new = {"http3": [{"label": "quic-go", "rss_mib": 80}]}
        self.assertEqual(list(collect(old, new))[0], ("http3/quic-go rss_mib", 40, 80, False))

    def test_reporter_drops_lower_is_better(self):
        old = {"reporter": [{"label": "lifecycle", "dropped": 5}]}
        new = {"reporter": [{"label": "lifecycle", "dropped": 50}]}
        self.assertEqual(list(collect(old, new))[0], ("reporter/lifecycle dropped", 5, 50, False))

    def test_new_solution_is_skipped(self):
        old = {"http2": [{"label": "perfscale", "rps": 100}]}
        new = {"http2": [{"label": "perfscale", "rps": 100}, {"label": "oha", "rps": 200}]}
        self.assertEqual(len(list(collect(old, new))), 1)

    def test_missing_suite_is_skipped(self):
        self.assertEqual(list(collect({}, {"http3": [{"label": "oha", "rps": 1}]})), [])

    def test_criterion_is_compared(self):
        old = {"criterion": {"http_parse": 10}}
        new = {"criterion": {"http_parse": 12}}
        self.assertEqual(list(collect(old, new))[0], ("criterion/http_parse ns", 10, 12, False))

    def test_non_numeric_metrics_are_skipped(self):
        old = {"http2": [{"label": "k6", "rps": "fast"}]}
        new = {"http2": [{"label": "k6", "rps": 100}]}
        self.assertEqual(list(collect(old, new)), [])

    def test_malformed_rows_are_skipped(self):
        old = {"http2": [None, {"rps": 100}]}
        new = {"http2": [{"label": "k6", "rps": 100}]}
        self.assertEqual(list(collect(old, new)), [])


if __name__ == "__main__":
    unittest.main()
