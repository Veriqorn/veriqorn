const base = process.env.RUST_RUNS_BASE_URL || "http://127.0.0.1:7801";
const token = process.env.RUST_RUNS_TOKEN;
if (!token) throw new Error("RUST_RUNS_TOKEN is required");
const warmup = 5;
const iterations = Number(process.env.RUST_BENCH_ITERATIONS || 50);
const latencies: number[] = [];
let last: any;
for (let index = 0; index < warmup + iterations; index++) {
  const started = performance.now();
  const response = await fetch(base + "/internal/v1/projects/proj-a/runs/7", {
    headers: { Authorization: "Bearer " + token },
  });
  if (!response.ok) throw new Error("Rust endpoint returned " + response.status);
  last = await response.json();
  const elapsed = performance.now() - started;
  if (last.stats?.total !== 10_000 || last.stats?.passRate !== 40) {
    throw new Error("Unexpected Rust stats result");
  }
  if (index >= warmup) latencies.push(elapsed);
}
const sorted = [...latencies].sort((a, b) => a - b);
console.log(JSON.stringify({
  engine: "Rust run reader HTTP",
  warmup,
  iterations,
  median_ms: sorted.length % 2 ? sorted[Math.floor(sorted.length / 2)] : (sorted[sorted.length / 2 - 1] + sorted[sorted.length / 2]) / 2,
  p95_ms: sorted[Math.ceil(sorted.length * 0.95) - 1],
  min_ms: sorted[0],
  max_ms: sorted.at(-1),
  stats: last?.stats,
}));

