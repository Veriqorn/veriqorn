import { DataSource, EntitySchema } from "typeorm";

const runSchema = new EntitySchema({
  name: "TestRun",
  tableName: "test_run",
  columns: {
    id: { type: Number, primary: true, generated: true },
    uuid: { type: "text", nullable: true },
    name: { type: "text" },
    status: { type: "enum", enum: ["passed", "failed", "skipped", "broken"] },
    tags: { type: "json", nullable: true },
    environment: { type: "text", nullable: true },
    branch: { type: "text", nullable: true },
    projectId: { type: "varchar", length: 64, nullable: true },
    startTime: { type: "timestamp", nullable: true },
    endTime: { type: "timestamp", nullable: true },
  },
});

const resultSchema = new EntitySchema({
  name: "TestResult",
  tableName: "test_result",
  columns: {
    id: { type: "uuid", primary: true },
    status: { type: "enum", enum: ["passed", "failed", "skipped", "broken"] },
    testRunId: { type: Number, nullable: true },
  },
});

const url = process.env.RUST_BENCH_DATABASE_URL;
if (!url) throw new Error("RUST_BENCH_DATABASE_URL is required");
const dataSource = new DataSource({
  type: "postgres",
  url,
  entities: [runSchema, resultSchema],
  synchronize: false,
  logging: false,
  extra: { max: 1 },
});
await dataSource.initialize();
const runRepository = dataSource.getRepository(runSchema);
const resultRepository = dataSource.getRepository(resultSchema);

async function getRunLikeRunsService(id: string, projectId: string) {
  const numericId = Number.parseInt(id, 10);
  const run = await runRepository
    .createQueryBuilder("run")
    .where("run.id = :id", { id: numericId })
    .andWhere(
      "(run.projectId = :projectId OR (:projectId = 'default' AND run.projectId IS NULL))",
      { projectId },
    )
    .getOne();
  if (!run) throw new Error("RUN_NOT_FOUND");

  const rows = await resultRepository
    .createQueryBuilder("testResult")
    .select("testResult.testRunId", "testRunId")
    .addSelect("testResult.status", "status")
    .addSelect("COUNT(*)", "count")
    .where("testResult.testRunId IN (:...runIds)", { runIds: [run.id] })
    .groupBy("testResult.testRunId")
    .addGroupBy("testResult.status")
    .getRawMany();

  const stats = { total: 0, passed: 0, failed: 0, skipped: 0, broken: 0, passRate: 0 };
  for (const row of rows as Array<{ status: string; count: string }>) {
    const count = Number.parseInt(row.count, 10);
    const status = row.status.toLowerCase();
    stats.total += count;
    if (status === "passed") stats.passed += count;
    else if (status === "failed") stats.failed += count;
    else if (status === "skipped") stats.skipped += count;
    else stats.broken += count;
    stats.passRate = stats.total > 0 ? Math.round((stats.passed / stats.total) * 100) : 0;
  }
  return { ...run, stats };
}

const warmup = 5;
const iterations = Number(process.env.RUST_BENCH_ITERATIONS || 50);
const latencies: number[] = [];
const cpuBefore = process.resourceUsage();
let last: Awaited<ReturnType<typeof getRunLikeRunsService>> | undefined;
for (let index = 0; index < warmup + iterations; index++) {
  const started = performance.now();
  last = await getRunLikeRunsService("7", "proj-a");
  const elapsed = performance.now() - started;
  if (last.stats.total !== 10_000 || last.stats.passRate !== 40) {
    throw new Error("Unexpected Bun stats result");
  }
  if (index >= warmup) latencies.push(elapsed);
}
const cpuAfter = process.resourceUsage();
const sorted = [...latencies].sort((a, b) => a - b);
console.log(JSON.stringify({
  engine: "Bun TypeORM query",
  warmup,
  iterations,
  median_ms: sorted.length % 2 ? sorted[Math.floor(sorted.length / 2)] : (sorted[sorted.length / 2 - 1] + sorted[sorted.length / 2]) / 2,
  p95_ms: sorted[Math.ceil(sorted.length * 0.95) - 1],
  min_ms: sorted[0],
  max_ms: sorted.at(-1),
  total_cpu_ms:
    (cpuAfter.userCPUTime + cpuAfter.systemCPUTime -
      cpuBefore.userCPUTime - cpuBefore.systemCPUTime) / 1000,
  peak_rss_mib: cpuAfter.maxRSS / 1024,
  stats: last?.stats,
}));
await dataSource.destroy();

