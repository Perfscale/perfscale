import { describe, expect, it } from "vitest";
import { latency, runErrorRate, runRps, runStatus, type RunReport } from "./reports";

const report: RunReport = {
  schemaVersion: "report@v1",
  run: { run_id: "r1", engine: "native", perfscale_version: "test", started_at: "2026-01-01T00:00:00Z", duration_s: 10 },
  verdicts: [{ threshold: "http_req_failed", expression: "rate<0.01", pass: true, observed: 0 }],
  metrics: [
    { name: "http_reqs", family: "http", kind: "counter", unit: "", description: "", recorded: true, series: [{ value: 5000 }] },
    { name: "http_req_failed", family: "http", kind: "rate", unit: "", description: "", recorded: true, series: [{ total: 5000, failed: 5 }] },
    { name: "http_req_duration", family: "http", kind: "sample", unit: "ms", description: "", recorded: true, series: [{ quantiles: { p95: 0.025 } }] },
  ],
};

describe("run reports", () => {
  it("derives headline metrics and threshold status", () => {
    expect(runRps(report)).toBe(500);
    expect(runErrorRate(report)).toBe(0.001);
    expect(latency(report, "p95")).toBe(25);
    expect(runStatus(report)).toBe("passed");
    report.verdicts![0].pass = false;
    expect(runStatus(report)).toBe("failed");
  });
});
