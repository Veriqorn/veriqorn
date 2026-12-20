import { runsListResponseSchema } from "@veriqorn/contracts";

const base = process.env.RUST_RUNS_BASE_URL || "http://127.0.0.1:7801";
const token = process.env.RUST_RUNS_TOKEN;
if (!token || token.length < 32) throw new Error("RUST_RUNS_TOKEN must contain at least 32 characters");
const warmup = 10;
const iterations = Number(process.env.RUST_BENCH_ITERATIONS || 1000);
const options = new URLSearchParams({ page: "1", limit: "10" });
const url = `${base}/internal/v1/projects/proj-a/runs?${options}`;
const latencies: number[] = [];
let last: { total: number } | undefined;
for (let index = 0; index < warmup + iterations; index++) {
  const started = performance.now();
  const response = await fetch(url, { headers: { Authorization: `Bearer ${token}` } });
  if (!response.ok) throw new Error(`Run list returned ${response.status}`);
  const payload: any = await response.json();
  if (!Array.isArray(payload?.items)) throw new Error("Run list response has no items");
  const normalized = {
    ...payload,
    items: payload.items.map((item: Record<string, unknown>) => ({
      ...item,
      startTime: typeof item.startTime === "string" ? new Date(item.startTime).toISOString() : null,
      endTime: typeof item.endTime === "string" ? new Date(item.endTime).toISOString() : null,
      tags: Array.isArray(item.tags) ? item.tags : [],
    })),
  };
  const parsed = runsListResponseSchema.safeParse(normalized);
  if (!parsed.success) throw new Error("Run list response did not match the contract");
  if (parsed.data.total !== 3 || parsed.data.items[2]?.stats?.total !== 10_000) {
    throw new Error("Synthetic response did not match the fixture");
  }
  last = parsed.data;
  const elapsed = performance.now() - started;
  if (index >= warmup) latencies.push(elapsed);
}
const sorted = [...latencies].sort((a, b) => a - b);
const median = sorted.length % 2 ? sorted[Math.floor(sorted.length / 2)] : (sorted[sorted.length / 2 - 1] + sorted[sorted.length / 2]) / 2;
console.log(JSON.stringify({
  engine: base.includes(":17802") ? "Bun TypeORM run list HTTP" : "Rust run list HTTP",
  warmup,
  iterations,
  median_ms: median,
  p95_ms: sorted[Math.ceil(sorted.length * 0.95) - 1],
  min_ms: sorted[0],
  max_ms: sorted.at(-1),
  total: last?.total,
}));
