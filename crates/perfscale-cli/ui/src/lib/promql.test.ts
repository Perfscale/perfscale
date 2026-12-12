import { describe, expect, it } from "vitest";
import { evaluateMetricQuery } from "./promql";
import type { RunReport } from "./reports";

const report = {
  run: { run_id: "run", engine: "native", perfscale_version: "test", started_at: "", duration_s: 10 },
  metrics: [{ name: "dropped_iterations", family: "engine", kind: "counter", unit: "iterations", description: "", recorded: true, series: [{ count: 3 }] }, { name: "http_reqs", family: "http", kind: "counter", unit: "requests", description: "", recorded: true, series: [{ labels: { method: "GET" }, count: 100 }] }],
} as RunReport;

describe("evaluateMetricQuery", () => {
  it("evaluates counters, label filters and rates", () => {
    expect(evaluateMetricQuery(report, 'sum(rate(http_reqs_total{method="GET"}[1m]))')).toBe(10);
    expect(evaluateMetricQuery(report, 'http_reqs{method="POST"}')).toBe(0);
    expect(evaluateMetricQuery(report, 'perfscale_dropped_iterations')).toBe(3);
  });
});
