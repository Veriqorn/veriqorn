import assert from "node:assert/strict";
import { DataSource } from "typeorm";

import { HttpError } from "../src/errors";
import { TestResultsQueryService } from "../src/domain/test-results-query";
import { RustRunsReaderClient } from "../src/rust-runs-client";
import type { AppServices } from "../src/services";
import {
  createMockRun,
  createProjectScopedServices,
  createTestConfig,
  createTestApp,
} from "../test/test-helpers";

const databaseUrl = process.env.VERIQORN_RUST_BENCH_DATABASE_URL;
const rustRunsUrl = process.env.VERIQORN_RUST_BENCH_RUST_URL;
const rustToken = process.env.VERIQORN_RUST_BENCH_RUST_TOKEN;
const resultCount = Number(process.env.VERIQORN_RUST_BENCH_RESULT_COUNT || 0);
const concurrency = Number(process.env.VERIQORN_RUST_BENCH_CONCURRENCY || 0);
const batches = Number(process.env.VERIQORN_RUST_BENCH_BATCHES || 0);
const repeats = Number(process.env.VERIQORN_RUST_BENCH_REPEATS || 0);
const phasePath = process.env.VERIQORN_RUST_BENCH_PHASE_PATH;
const outputPath = process.env.VERIQORN_RUST_BENCH_OUTPUT_PATH;

if (!databaseUrl || !rustRunsUrl || !rustToken || !phasePath || !outputPath) {
  throw new Error("The isolated Rust HTTP benchmark environment is incomplete");
}
if (
  !Number.isInteger(resultCount) || resultCount < 1 ||
  !Number.isInteger(concurrency) || concurrency < 1 || concurrency > 64 ||
  !Number.isInteger(batches) || batches < 1 || batches > 100 ||
  !Number.isInteger(repeats) || repeats < 2 || repeats > 20
) {
  throw new Error("The Rust HTTP benchmark workload settings are invalid");
}

const parsedDatabaseUrl = new URL(databaseUrl);
const databaseName = parsedDatabaseUrl.pathname.replace(/^\//, "");
if (
  !["127.0.0.1", "localhost"].includes(parsedDatabaseUrl.hostname) ||
  parsedDatabaseUrl.username !== "veriqorn_rust_reader" ||
  !databaseName.startsWith("veriqorn_rust_results_test")
) {
  throw new Error("Benchmark database must be the isolated loopback read-only test database");
}

const parsedRustUrl = new URL(rustRunsUrl);
if (
  !["127.0.0.1", "localhost"].includes(parsedRustUrl.hostname) ||
  rustToken.length < 32
) {
  throw new Error("Benchmark Rust service must use the isolated loopback endpoint and test token");
}

const dataSource = new DataSource({
  type: "postgres",
  url: databaseUrl,
  entities: [],
  synchronize: false,
  logging: false,
  extra: { max: Math.min(66, concurrency + 2), idleTimeoutMillis: 0 },
});

const authHeaders = {
  Authorization: "Bearer test-token",
  Origin: "http://localhost:3000",
};
let syntheticClientSequence = 0;

const normalizeVolatileFields = (value: unknown): unknown => {
  if (Array.isArray(value)) return value.map(normalizeVolatileFields);
  if (!value || typeof value !== "object") return value;

  const normalized: Record<string, unknown> = {};
  for (const [key, child] of Object.entries(value)) {
    if (["timestamp", "generatedAt", "traceTokenExpiresAt"].includes(key)) {
      normalized[key] = "<time>";
    } else if (["traceAssetUrl", "traceViewerUrl"].includes(key)) {
      normalized[key] = "<signed-trace-link>";
    } else {
      normalized[key] = normalizeVolatileFields(child);
    }
  }
  return normalized;
};

const percentile = (samples: number[], fraction: number): number | null => {
  if (!samples.length) return null;
  const sorted = [...samples].sort((left, right) => left - right);
  return sorted[Math.max(0, Math.ceil(sorted.length * fraction) - 1)];
};

const round = (value: number): number => Number(value.toFixed(3));

type EngineName = "bun-route" | "rust-snapshot-route";
type RequestSample = {
  elapsedMs: number;
  ok: boolean;
  status?: number;
  error?: string;
};

const createApp = (
  useRust: boolean,
  resultsQuery: TestResultsQueryService,
  rustClient: RustRunsReaderClient,
) => createTestApp({
  config: createTestConfig({ trustProxy: true, rustRunResultsEnabled: useRust }),
  services: createProjectScopedServices({
    projects: {
      resolveProjectId: async (projectId: string) => projectId,
    } as unknown as AppServices["projects"],
    projectAccess: {
      hasProjectAccess: async () => true,
    } as unknown as AppServices["projectAccess"],
    runs: {
      getTestRun: async (runId: number | string, projectId?: string) => {
        if (String(runId) !== "7" || projectId !== "project-a") {
          throw new HttpError(404, "RUN_NOT_FOUND", "Synthetic run not found");
        }
        return createMockRun({ id: 7, projectId });
      },
    } as unknown as AppServices["runs"],
    ...(useRust ? { rustRuns: rustClient } : {}),
    testResultsQuery: resultsQuery,
  }, "project-a"),
});

const createServer = (app: ReturnType<typeof createTestApp>) => {
  const server = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    fetch: (request) => app.handle(request),
  });
  return {
    server,
    routeUrl: new URL(
      "/api/v1/projects/project-a/runs/7/results",
      server.url,
    ).toString(),
  };
};

const requestResult = async (
  routeUrl: string,
  expectedCount: number,
): Promise<RequestSample> => {
  const started = performance.now();
  try {
    syntheticClientSequence += 1;
    const response = await fetch(routeUrl, {
      headers: {
        ...authHeaders,
        "x-forwarded-for": `2001:db8::${syntheticClientSequence.toString(16)}`,
      },
    });
    if (!response.ok) {
      await response.arrayBuffer();
      return {
        elapsedMs: round(performance.now() - started),
        ok: false,
        status: response.status,
        error: `http_${response.status}`,
      };
    }

    const payload = await response.json() as {
      data?: { items?: unknown[] };
    };
    const items = payload.data?.items;
    if (!Array.isArray(items) || items.length !== expectedCount) {
      return {
        elapsedMs: round(performance.now() - started),
        ok: false,
        status: response.status,
        error: `unexpected_item_count:${Array.isArray(items) ? items.length : "missing"}`,
      };
    }

    return {
      elapsedMs: round(performance.now() - started),
      ok: true,
      status: response.status,
    };
  } catch (error) {
    return {
      elapsedMs: round(performance.now() - started),
      ok: false,
      error: error instanceof Error ? error.name : "unknown_error",
    };
  }
};

const setPhase = async (engine: string, repeat: number | null): Promise<void> => {
  const rows: Array<{ pid: number }> = await dataSource.query("SELECT pid FROM pg_stat_activity WHERE pid IS NOT NULL ORDER BY pid");
  const postgresPids = rows.map(({ pid }) => pid).filter((pid) => Number.isInteger(pid) && pid > 0);
  await Bun.write(phasePath, JSON.stringify({ engine, repeat, postgresPids, at: new Date().toISOString() }));
};

await dataSource.initialize();
try {
  const resultsQuery = new TestResultsQueryService(dataSource);
  const rustClient = new RustRunsReaderClient(rustRunsUrl, rustToken);
  const routePath = "/api/v1/projects/project-a/runs/7/results";
  const engineNames: EngineName[] = ["bun-route", "rust-snapshot-route"];
  const rawRequests: Record<EngineName, RequestSample[]> = {
    "bun-route": [],
    "rust-snapshot-route": [],
  };
  const totalLatencyWindows: Record<EngineName, number> = {
    "bun-route": 0,
    "rust-snapshot-route": 0,
  };
  const rounds: Array<{ repeat: number; order: EngineName[] }> = [];

  const parityResponses: Record<EngineName, unknown> = {
    "bun-route": null,
    "rust-snapshot-route": null,
  };
  for (const engine of engineNames) {
    const { server, routeUrl } = createServer(
      createApp(engine === "rust-snapshot-route", resultsQuery, rustClient),
    );
    try {
      const response = await fetch(routeUrl, { headers: authHeaders });
      if (!response.ok) throw new Error(`${engine} parity request returned HTTP ${response.status}`);
      parityResponses[engine] = await response.json();
    } finally {
      server.stop(true);
    }
  }
  assert.deepStrictEqual(
    normalizeVolatileFields(parityResponses["rust-snapshot-route"]),
    normalizeVolatileFields(parityResponses["bun-route"]),
    "The full public HTTP response must match before any benchmark samples are collected",
  );
  const parityItems = (parityResponses["bun-route"] as { data?: { items?: unknown[] } })
    .data?.items;
  assert(Array.isArray(parityItems), "The synthetic public response must contain result items");
  assert.equal(parityItems.length, resultCount, "The synthetic fixture count must match the requested workload");

  const warmupRequests = concurrency;
  for (const engine of engineNames) {
    const { server, routeUrl } = createServer(
      createApp(engine === "rust-snapshot-route", resultsQuery, rustClient),
    );
    try {
      await setPhase("warmup", null);
      const warmup = await Promise.all(
        Array.from({ length: warmupRequests }, () => requestResult(routeUrl, resultCount)),
      );
      if (warmup.some((sample) => !sample.ok)) {
        throw new Error(`${engine} warmup failed: ${JSON.stringify(warmup.filter((sample) => !sample.ok))}`);
      }
    } finally {
      server.stop(true);
    }
  }

  for (let repeat = 0; repeat < repeats; repeat++) {
    const order: EngineName[] = repeat % 2 === 0
      ? ["bun-route", "rust-snapshot-route"]
      : ["rust-snapshot-route", "bun-route"];
    rounds.push({ repeat, order });

    for (const engine of order) {
      const { server, routeUrl } = createServer(
        createApp(engine === "rust-snapshot-route", resultsQuery, rustClient),
      );
      try {
        await setPhase(engine, repeat);
        const engineStarted = performance.now();
        for (let batch = 0; batch < batches; batch++) {
          const samples = await Promise.all(
            Array.from({ length: concurrency }, () => requestResult(routeUrl, resultCount)),
          );
          rawRequests[engine].push(...samples);
        }
        totalLatencyWindows[engine] += performance.now() - engineStarted;
      } finally {
        await setPhase("idle", null);
        server.stop(true);
      }
    }
  }

  const report = {
    schemaVersion: 1,
    generatedAt: new Date().toISOString(),
    command: "powershell -ExecutionPolicy Bypass -File .\\bench\\run-rust-results-postgres-parity.ps1 -Benchmark",
    platform: `${process.platform} ${process.arch}`,
    runtime: {
      bun: Bun.version,
      nodeCompatibility: process.version,
    },
    route: routePath,
    workload: {
      databaseName,
      resultCount,
      readOnlyRole: "veriqorn_rust_reader",
      concurrency,
      batchesPerEnginePerRepeat: batches,
      repeats,
      alternatingOrder: true,
      warmupRequestsPerEngine: warmupRequests,
      sameSyntheticPostgresData: true,
      requestedResponseParityVerified: true,
      rateLimitHandling: "Rate limiting remains enabled; each measured request uses a unique reserved 2001:db8::/32 source address so backend comparisons do not measure the per-IP 120/minute throttle.",
    },
    limitations: [
      "Synthetic Windows HTTP benchmark only; this is not a shipping Linux image or release candidate.",
      "Measures the public results route plus Bun, Rust reader, and isolated PostgreSQL processes only; it excludes the frontend, object storage, AI providers, background jobs, writes, and production network topology.",
      "Authorization, project access, and run lookup use the same deterministic synthetic test doubles in both modes.",
      "The route rate limiter remains enabled, but each measured request uses a distinct reserved synthetic client address; this run does not measure same-client throttling behavior.",
      "CPU and memory are sampled externally for Bun, Rust, the isolated PostgreSQL postmaster, and isolated PostgreSQL backend PIDs reported at phase boundaries. Short-lived processes and samples during phase transitions may be missed.",
      "No performance winner is inferred; results are workload-specific and require repeat measurements on the target Linux installation.",
    ],
    rounds,
    measurements: Object.fromEntries(engineNames.map((engine) => {
      const samples = rawRequests[engine];
      const elapsedMs = round(totalLatencyWindows[engine]);
      const failures = samples.filter((sample) => !sample.ok);
      const latencies = samples.map((sample) => sample.elapsedMs);
      return [engine, {
        requests: samples.length,
        successes: samples.length - failures.length,
        errors: failures.length,
        errorDetails: failures,
        totalElapsedMs: elapsedMs,
        throughputRequestsPerSecond: elapsedMs > 0 ? round(samples.length / (elapsedMs / 1000)) : null,
        latencyMs: {
          p50: percentile(latencies, 0.5),
          p95: percentile(latencies, 0.95),
          p99: percentile(latencies, 0.99),
          min: latencies.length ? Math.min(...latencies) : null,
          max: latencies.length ? Math.max(...latencies) : null,
          rawPerRequest: samples,
        },
      }];
    })),
  };

  await setPhase("complete", null);
  await Bun.write(outputPath, `${JSON.stringify(report, null, 2)}\n`);
  console.log(JSON.stringify({
    resultCount,
    concurrency,
    requestsPerEngine: rawRequests["bun-route"].length,
    bunErrors: report.measurements["bun-route"].errors,
    rustErrors: report.measurements["rust-snapshot-route"].errors,
    parity: "passed",
    outputPath,
  }));
} finally {
  await dataSource.destroy();
}
