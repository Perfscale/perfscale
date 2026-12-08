import unittest

from bench_metrics import parse_grpc_stream_text, parse_llm_text, parse_tpc_text


class ProtocolMetricTests(unittest.TestCase):
    def test_grpc_stream_uses_message_rtt(self):
        parsed = parse_grpc_stream_text(
            "grpc_msgs_sent.........: 120 12.5/s\n"
            "grpc_msg_rtt...........: avg=1.5ms p(50)=1.2ms p(95)=3.4ms\n"
            "grpc_req_duration......: avg=9ms p(50)=9ms p(95)=9ms\n"
        )
        self.assertEqual(parsed["requests"], 120)
        self.assertEqual(parsed["rps"], 12.5)
        self.assertEqual(parsed["p95_ms"], 3.4)
        self.assertEqual(parsed["parse_ok"], 1)

    def test_tpc_counts_committed_transactions(self):
        parsed = parse_tpc_text(
            "db_tpcab_transactions..: 90 9.5/s\n"
            "db_tpcab_duration......: avg=2ms p(50)=1.5ms p(95)=4ms\n"
            "db_tpcab_errors........: 3 0.3/s\n"
        )
        self.assertEqual(parsed["requests"], 90)
        self.assertEqual(parsed["rps"], 9.5)
        self.assertAlmostEqual(parsed["err_pct"], 100 / 30)
        self.assertEqual(parsed["p95_ms"], 4.0)

    def test_llm_extracts_ttft_tokens_and_failures(self):
        parsed, extra = parse_llm_text(
            "iterations.............: 40 4.0/s\n"
            "llm....................: reqs=40 4.0/s failed=2 tokens_out=640\n"
            "llm_ttft_ms............: avg=3ms p(50)=2ms p(95)=8ms\n"
            "llm_tokens_per_sec.....: avg=120.5 p(50)=119.0 p(95)=150.0\n"
            "llm_completion_tokens..: 640 64.0/s\n"
        )
        self.assertEqual(parsed["requests"], 40)
        self.assertEqual(parsed["err_pct"], 5.0)
        self.assertEqual(extra["ttft_p95_ms"], 8.0)
        self.assertEqual(extra["token_avg"], 120.5)
        self.assertEqual(extra["output_tokens"], 640)


if __name__ == "__main__":
    unittest.main()
