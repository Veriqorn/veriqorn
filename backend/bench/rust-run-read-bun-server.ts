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

const databaseUrl = process.env.RUST_BENCH_DATABASE_URL;
const token = process.env.RUST_RUNS_TOKEN;
if (!databaseUrl) throw new Error("RUST_BENCH_DATABASE_URL is required");
if (!token || token.length < 32) throw new Error("RUST_RUNS_TOKEN must contain at least 32 bytes");
const dataSource = new DataSource({
  type: "postgres",
  url: databaseUrl,
  entities: [runSchema, resultSchema],
  synchronize: false,
  logging: false,
  extra: { max: 1 },
});
await dataSource.initialize();
const runRepository = dataSource.getRepository(runSchema);
const resultRepository = dataSource.getRepository(resultSchema);

async function getRun(id: string, projectId: string) {
  const numericId = Number.parseInt(id, 10);
  const run = await runRepository
    .createQueryBuilder("run")
    .where("run.id = :id", { id: numericId })
    .andWhere(
      "(run.projectId = :projectId OR (:projectId = 'default' AND run.projectId IS NULL))",
      { projectId },
    )
    .getOne();
  if (!run) return undefined;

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
  return {
    branch: run.branch ?? null,
    endTime: run.endTime ? new Date(run.endTime).toISOString() : null,
    environment: run.environment ?? null,
    id: run.id,
    name: run.name,
    projectId: run.projectId ?? null,
    startTime: run.startTime ? new Date(run.startTime).toISOString() : null,
    stats,
    status: run.status,
    tags: Array.isArray(run.tags) ? run.tags : [],
    uuid: run.uuid ?? null,
  };
}

async function getRuns(projectId: string, params: URLSearchParams) {
  const page = Number(params.get("page") || 1);
  const limit = Number(params.get("limit") || 10);
  if (!Number.isInteger(page) || page < 1 || !Number.isInteger(limit) || limit < 1 || limit > 100) throw new Error("Invalid pagination");
  const query = runRepository.createQueryBuilder("run").where("(run.projectId = :projectId OR (:projectId = 'default' AND run.projectId IS NULL))", { projectId });
  const status = params.get("status")?.trim();
  if (status) query.andWhere("run.status = :status", { status });
  const search = params.get("search")?.trim();
  if (search) query.andWhere("run.name ILIKE :search", { search: `%${search}%` });
  const dateFrom = params.get("dateFrom");
  if (dateFrom) query.andWhere("run.startTime >= :dateFrom", { dateFrom: new Date(dateFrom).toISOString() });
  const dateTo = params.get("dateTo");
  if (dateTo) query.andWhere("run.startTime <= :dateTo", { dateTo: new Date(dateTo).toISOString() });
  const sortBy = ["startTime", "name", "status"].includes(params.get("sortBy") || "") ? params.get("sortBy")! : "startTime";
  const sortOrder = params.get("sortOrder") === "asc" ? "ASC" : "DESC";
  const [items, total] = await query.orderBy(`run.${sortBy}`, sortOrder).addOrderBy("run.id", sortOrder).skip((page - 1) * limit).take(limit).getManyAndCount();
  const stats = new Map<number, { total: number; passed: number; failed: number; skipped: number; broken: number; passRate: number }>();
  if (items.length) {
    const rows = await resultRepository.createQueryBuilder("testResult").select("testResult.testRunId", "testRunId").addSelect("testResult.status", "status").addSelect("COUNT(*)", "count").where("testResult.testRunId IN (:...runIds)", { runIds: items.map((run: any) => run.id) }).groupBy("testResult.testRunId").addGroupBy("testResult.status").getRawMany() as Array<{ testRunId: string; status: string; count: string }>;
    for (const run of items as any[]) stats.set(run.id, { total: 0, passed: 0, failed: 0, skipped: 0, broken: 0, passRate: 0 });
    for (const row of rows) {
      const value = stats.get(Number.parseInt(row.testRunId, 10))!;
      const count = Number.parseInt(row.count, 10);
      value.total += count;
      const key = row.status.toLowerCase() === "passed" ? "passed" : row.status.toLowerCase() === "failed" ? "failed" : row.status.toLowerCase() === "skipped" ? "skipped" : "broken";
      value[key] += count;
      value.passRate = value.total > 0 ? Math.round((value.passed / value.total) * 100) : 0;
    }
  }
  return {
    items: (items as any[]).map((run) => ({ branch: run.branch ?? null, endTime: run.endTime ? new Date(run.endTime).toISOString() : null, environment: run.environment ?? null, id: run.id, name: run.name, projectId: run.projectId ?? null, startTime: run.startTime ? new Date(run.startTime).toISOString() : null, stats: stats.get(run.id) ?? { total: 0, passed: 0, failed: 0, skipped: 0, broken: 0, passRate: 0 }, status: run.status, tags: Array.isArray(run.tags) ? run.tags : [], uuid: run.uuid ?? null })),
    total, page, limit,
  };
}
const server = Bun.serve({
  hostname: "127.0.0.1",
  port: 17802,
  async fetch(request) {
    if (request.headers.get("authorization") !== "Bearer " + token) {
      return Response.json({ error: { code: "UNAUTHORIZED" } }, { status: 401 });
    }
    const url = new URL(request.url);
    const listMatch = url.pathname.match(/^\/internal\/v1\/projects\/([^/]+)\/runs$/);
    if (listMatch) {
      try { return Response.json(await getRuns(decodeURIComponent(listMatch[1]), url.searchParams)); }
      catch { return Response.json({ error: { code: "INTERNAL_ERROR" } }, { status: 500 }); }
    }    const match = new URL(request.url).pathname.match(
      /^\/internal\/v1\/projects\/([^/]+)\/runs\/([^/]+)$/,
    );
    if (!match) return new Response(null, { status: 404 });
    try {
      const result = await getRun(decodeURIComponent(match[2]), decodeURIComponent(match[1]));
      return result
        ? Response.json(result)
        : Response.json({ error: { code: "RUN_NOT_FOUND" } }, { status: 404 });
    } catch {
      return Response.json({ error: { code: "INTERNAL_ERROR" } }, { status: 500 });
    }
  },
});
console.error("Bun TypeORM run reader listening on " + server.hostname + ":" + server.port);

