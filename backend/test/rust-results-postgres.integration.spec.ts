import { afterAll, beforeAll, describe, expect, it, setSystemTime } from "bun:test";
import type { IndexJobTerminalReceipt } from "@veriqorn/extension-sdk";
import { DataSource } from "typeorm";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { tmpdir } from "node:os";

import { Project as ProjectEntity } from "../src/entities/project.entity";
import { ProjectMembership } from "../src/entities/project-membership.entity";
import { User } from "../src/entities/user.entity";
import { ProjectsService } from "../src/domain/projects";

import { createDataSource } from "../src/config";
import { RunsService } from "../src/services";
import { TestRun } from "../src/entities/test-run.entity";
import { TestResult } from "../src/entities/test-result.entity";
import { HttpError } from "../src/errors";
import { TestResultsQueryService } from "../src/domain/test-results-query";
import { TestCaseIdRegistryService } from "../src/domain/test-case-id-registry";
import { AllureImportService } from "../src/domain/allure-import";
import { RerunsService } from "../src/domain/reruns";
import { TestCaseIdRegistry } from "../src/entities/test-case-id-registry.entity";
import { Settings } from "../src/entities/settings.entity";
import { SimpleSettingsService } from "../src/services";
import { NotificationDelivery } from "../src/entities/notification-delivery.entity";
import { NotificationsNativeService } from "../src/services";
import { TestRerunJob } from "../src/entities/test-rerun-job.entity";
import { TestRerunJobItem } from "../src/entities/test-rerun-job-item.entity";
import { CreateAiIndexJobShadowState1763900000000 } from "../migrations/1763900000000-CreateAiIndexJobShadowState";
import { CreateAiIndexJobQueue1764000000000 } from "../migrations/1764000000000-CreateAiIndexJobQueue";
import { CreateAiIndexJobTerminal1764100000000 } from "../migrations/1764100000000-CreateAiIndexJobTerminal";
import { RustRunsReaderClient, type RustCoverageBreakdownItem, type RustCoverageGapItem, type RustCoverageModuleAggregate, type RustCoverageSummaryAggregate, type RustKnowledgeBaseArticle } from "../src/rust-runs-client";
import { parseTraceToken, type AppServices } from "../src/services";
import {
  createMockRun,
  createProjectScopedServices,
  createTestApp,
  createTestConfig,
  defaultAuthUser,
} from "./test-helpers";

const databaseUrl = process.env.VERIQORN_RUST_RESULTS_TEST_DATABASE_URL;
const writerDatabaseUrl = process.env.VERIQORN_RUST_RESULTS_TEST_WRITER_URL;
const rustRunsUrl = process.env.VERIQORN_RUST_RESULTS_TEST_RUST_URL;
const rustToken = process.env.VERIQORN_RUST_RESULTS_TEST_RUST_TOKEN;
const enabled = Boolean(databaseUrl && writerDatabaseUrl && rustRunsUrl && rustToken);
const authHeaders = {
  Authorization: "Bearer test-token",
  Origin: "http://localhost:3000",
};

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

describe.skipIf(!enabled)("live Rust results snapshot parity on isolated PostgreSQL", () => {
  let dataSource: DataSource;
  let migrationDataSource: DataSource | undefined;
  let indexJobMigrationsCommitted = false;
  let resultsQuery: TestResultsQueryService;
  let rustClient: RustRunsReaderClient;
  const indexJobShadowMigration = new CreateAiIndexJobShadowState1763900000000();
  const indexJobQueueMigration = new CreateAiIndexJobQueue1764000000000();
  const indexJobTerminalMigration = new CreateAiIndexJobTerminal1764100000000();

  beforeAll(async () => {
    const parsedDatabaseUrl = new URL(databaseUrl!);
    const databaseName = parsedDatabaseUrl.pathname.replace(/^\//, "");
    if (
      !["127.0.0.1", "localhost"].includes(parsedDatabaseUrl.hostname) ||
      !databaseName.startsWith("veriqorn_rust_results_test")
    ) {
      throw new Error("Live Rust parity tests require an isolated loopback database named veriqorn_rust_results_test*");
    }
    const fixtureUrl = new URL(writerDatabaseUrl!);
    if (fixtureUrl.protocol !== parsedDatabaseUrl.protocol || fixtureUrl.host !== parsedDatabaseUrl.host
      || fixtureUrl.pathname !== parsedDatabaseUrl.pathname || fixtureUrl.username === parsedDatabaseUrl.username) {
      throw new Error("The fixture writer must use a separate role on the same isolated PostgreSQL database");
    }

    const parsedRustUrl = new URL(rustRunsUrl!);
    if (!["127.0.0.1", "localhost"].includes(parsedRustUrl.hostname) || rustToken!.length < 32) {
      throw new Error("Live Rust parity tests require a loopback Rust service and internal test token");
    }

    dataSource = new DataSource({
      type: "postgres",
      url: databaseUrl,
      entities: [TestCaseIdRegistry],
      synchronize: false,
      logging: false,
    });
    await dataSource.initialize();
    migrationDataSource = new DataSource({
      type: "postgres",
      url: writerDatabaseUrl,
      entities: [Settings],
      synchronize: false,
      logging: false,
    });
    await migrationDataSource.initialize();
    const migrationRunner = migrationDataSource.createQueryRunner();
    try {
      await migrationRunner.connect();
      await migrationRunner.startTransaction();
      const existingTable = await migrationRunner.query(
        "SELECT to_regclass('public.enterprise_ai_index_job_shadow_state') AS table_name",
      ) as Array<{ table_name: string | null }>;
      if (existingTable[0]?.table_name) throw new Error("The isolated test database already contains the index-job shadow table");
      const existingQueue = await migrationRunner.query(
        "SELECT to_regclass('public.enterprise_ai_index_job_queue') AS table_name",
      ) as Array<{ table_name: string | null }>;
      if (existingQueue[0]?.table_name) throw new Error("The isolated test database already contains the index-job queue table");
      await indexJobShadowMigration.up(migrationRunner);
      await indexJobQueueMigration.up(migrationRunner);
      await indexJobTerminalMigration.up(migrationRunner);
      await migrationRunner.query("GRANT SELECT ON public.enterprise_ai_index_job_shadow_state TO veriqorn_rust_reader");
      await migrationRunner.query("GRANT SELECT ON public.enterprise_ai_index_job_catalog_watermark TO veriqorn_rust_reader");
      await migrationRunner.query("GRANT SELECT, INSERT, UPDATE ON public.enterprise_ai_index_job_shadow_state TO veriqorn_rust_writer");
      await migrationRunner.query("GRANT SELECT, INSERT ON public.enterprise_ai_index_job_queue TO veriqorn_rust_writer");
      await migrationRunner.query("GRANT UPDATE (status, lease_owner, lease_claim_id, lease_expires_at, fencing_token, attempt_count) ON public.enterprise_ai_index_job_queue TO veriqorn_rust_writer");
      await migrationRunner.query("GRANT USAGE ON SEQUENCE public.enterprise_ai_index_job_queue_created_order_seq TO veriqorn_rust_writer");
      await migrationRunner.query("GRANT SELECT, INSERT ON public.enterprise_ai_index_job_terminal_receipt TO veriqorn_rust_writer");
      await migrationRunner.query("GRANT SELECT, INSERT, UPDATE (created_order) ON public.enterprise_ai_index_job_catalog_watermark TO veriqorn_rust_writer");
      await migrationRunner.query("GRANT EXECUTE ON FUNCTION public.finish_enterprise_ai_index_job(text, text, text, text, bigint, text, bytea, text, text, text, text, jsonb, jsonb) TO veriqorn_rust_writer");
      await migrationRunner.commitTransaction();
      indexJobMigrationsCommitted = true;
    } catch (error) {
      if (migrationRunner.isTransactionActive) await migrationRunner.rollbackTransaction();
      throw error;
    } finally {
      await migrationRunner.release();
    }
    resultsQuery = new TestResultsQueryService(dataSource);
    rustClient = new RustRunsReaderClient(rustRunsUrl!, rustToken!);
  });

  it("calls the supplied Rust HTTP process for notification, Allure and failure synthesis", async () => {
    const project = "project-a";
    expect(await rustClient.scoreRetrieval({
      projectId: project, topK: 4,
      terms: [{ token: "alpha", idfBits: "3fef62f40794a7b9" }, { token: "alpha", idfBits: "3fef62f40794a7b9" }],
      chunks: [{ tokens: ["alpha", "alpha"], boost: 0 }, { tokens: ["alpha", "alpha"], boost: 0 }, { tokens: [], boost: 1 }, { tokens: [], boost: 0 }],
    })).toEqual([{ index: 0, relevance: 1 }, { index: 1, relevance: 1 }, { index: 2, relevance: 1 / ((2 / 3.2) * 0.9808292530117263 * 2) }]);
    const scoreUrl = new URL('/internal/v1/projects/project-a/ai/retrieval-score', rustRunsUrl);
    const scoreBody = JSON.stringify({ projectId: "project-b", topK: 1, terms: [{ token: "a", idfBits: "3fef62f40794a7b9" }], chunks: [] });
    expect((await fetch(scoreUrl, { method: "POST", headers: { Authorization: "Bearer wrong", "Content-Type": "application/json" }, body: scoreBody })).status).toBe(401);
    expect((await fetch(scoreUrl, { method: "POST", headers: { Authorization: "Bearer " + rustToken, "Content-Type": "application/json" }, body: scoreBody })).status).toBe(400);
    expect(await rustClient.scoreRetrieval({ projectId: project, topK: 2, terms: [{ token: "a", idfBits: "3fef62f40794a7b9" }], chunks: [{ tokens: [], boost: 0 }] })).toEqual([]);
    const events = ["run-broken", "run-failed", "run-completion"] as const;
    expect(await rustClient.selectNotificationEvent(project, [...events], 1, 2)).toBe("run-broken");
    expect(await rustClient.selectNotificationEvent(project, ["run-completion"], 1, 2)).toBe("run-completion");
    const message = {
      name: "Тест 測試", status: "failed", passed: "undefined", total: "2",
      failed: "1", broken: "0", skipped: "0", branch: "", environment: "stage",
    };
    expect(await rustClient.composeNotificationMessage(project, "run-failed", message)).toEqual({
      title: "Test run failed: Тест 測試",
      message: "Status: failed\nPassed: undefined/2\nFailed: 1\nBroken: 0\nSkipped: 0\nEnvironment: stage",
    });
    const fallbackUuid = "11111111-1111-4111-8111-111111111111";
    expect(await rustClient.normalizeAllureScalars(project, [
      { filename: "synthetic-result.json", uuid: "bad", name: "", status: null, fallbackUuid },
    ])).toEqual([
      { filename: "synthetic-result.json", uuid: fallbackUuid, originalUuid: "bad", name: "synthetic", status: "unknown" },
    ]);
    expect((await rustClient.normalizeAllureScalars(project, [{
      filename: "labels-result.json", uuid: "bad", name: "", status: null, fallbackUuid,
      labelCandidates: [null, { name: " suite ", value: '{"z":1,"a":2}', isString: false }, { name: " blank ", value: " ", isString: true }, { name: "zero", value: "0", isString: false }],
    }]))?.[0]?.labels).toEqual([{ name: "suite", value: '{"z":1,"a":2}' }, { name: "zero", value: "0" }]);
    expect((await rustClient.normalizeAllureScalars(project, [{
      filename: "synthetic-result.json", uuid: "bad", name: "", status: null, fallbackUuid,
      labelCandidates: [{ name: "TESTCASEID", value: "old", isString: true }],
      syntheticLabels: { sourceUuid: "bad", testCaseId: "42" },
    }]))?.[0]?.labels).toEqual([{ name: "TESTCASEID", value: "old" }, { name: "allureUuid", value: "bad" }]);
    const identityInputs = [
      {
        filename: "explicit-result.json", uuid: null, name: "", status: null, fallbackUuid,
        identityContext: { labels: [{ name: " VERIQORN.TEST.IDENTITY ", value: " chosen " }, { name: "veriqorn.test.identity", value: "later" }], historyId: "history", fullName: "full" },
      },
      {
        filename: "history-result.json", uuid: null, name: "named", status: null, fallbackUuid,
        identityContext: { labels: [{ name: "veriqorn.test.identity", value: " " }], historyId: " history ", fullName: "full" },
      },
      {
        filename: "full-name-result.json", uuid: null, name: "named", status: null, fallbackUuid,
        identityContext: { labels: [], historyId: " ", fullName: " full-name " },
      },
      {
        filename: "filename-fallback-result.json", uuid: null, name: "", status: null, fallbackUuid,
        identityContext: { labels: [], historyId: null, fullName: null },
      },
    ];
    expect((await rustClient.normalizeAllureScalars(project, identityInputs))?.map((item) => item.testIdentity)).toEqual([
      "chosen", "history", "full-name", "filename-fallback",
    ]);
    const wrongToken = new RustRunsReaderClient(rustRunsUrl!, "invalid-synthetic-token");
    expect(await wrongToken.composeNotificationMessage(project, "run-failed", message)).toBeUndefined();
    expect(await wrongToken.normalizeAllureScalars(project, identityInputs)).toBeUndefined();
    const evidence = [{ source: "repository", title: "fixture\\checkout.ts" }, { source: "trace", title: "synthetic stack" }];
    expect(await rustClient.synthesizeFailureEvidence(evidence, 7)).toEqual({
      summary: "Likely failure area identified from 2 ranked evidence item(s) for run 7.",
      likelyRootCauses: ["1. Potential issue localized near checkout.", "2. Stack trace frames point to synthetic stack."],
    });
    expect(await wrongToken.synthesizeFailureEvidence(evidence, 7)).toBeUndefined();
    const promptInput = { testName: "fixture", failureMessage: "failed", stackTrace: "", evidence: [{ source: "trace", title: "frame", uri: "", relevanceScore: 0.89 }, { source: "trace", title: "round", uri: "", relevanceScore: 1.005 }] };
    const prompt = await rustClient.buildFailureAnalysisPrompt(project, 7, "fixture-result", promptInput);
    expect(prompt).toContain("(0.89)");
    expect(prompt).toContain("(1.00)");
    expect(await wrongToken.buildFailureAnalysisPrompt(project, 7, "fixture-result", promptInput)).toBeUndefined();
    expect(await rustClient.parseFailureProviderReply('```json\n{"summary":"fixture","rootCauses":["", "fallback label"],"confidence":0.5}\n```')).toEqual({
      summary: "fixture", likelyRootCauses: ["fallback label"], confidence: 0.5,
    });
    expect(await rustClient.parseFailureProviderReply('{"summary":"fixture","likelyRootCauses":[],"rootCauses":["unused"],"confidence":null}')).toEqual({
      summary: "fixture", likelyRootCauses: [], confidence: null,
    });
    expect(await rustClient.parseFailureProviderReply(" \t\n\v\f\r")).toEqual({ summary: "", likelyRootCauses: [], confidence: null });
    expect(await rustClient.parseFailureProviderReply(" \tplain ASCII\n")).toEqual({ summary: "plain ASCII", likelyRootCauses: [], confidence: null });
    expect(await rustClient.parseFailureProviderReply(" " + "x".repeat(281) + " ")).toEqual({ summary: "x".repeat(280), likelyRootCauses: [], confidence: null });
    expect(await rustClient.parseFailureProviderReply("text {")).toBeUndefined();
    expect(await rustClient.parseFailureProviderReply("text }")).toBeUndefined();
    expect(await rustClient.parseFailureProviderReply("\ufeff\u00a0ошибка 🚀\u3000")).toEqual({ summary: "ошибка 🚀", likelyRootCauses: [], confidence: null });
    expect(await rustClient.parseFailureProviderReply("x".repeat(278) + "🚀!")).toEqual({ summary: "x".repeat(278) + "🚀", likelyRootCauses: [], confidence: null });
    expect(await rustClient.parseFailureProviderReply("x".repeat(279) + "🚀")).toBeUndefined();
    expect(await rustClient.parseFailureProviderReply("x".repeat(280) + "🚀")).toEqual({ summary: "x".repeat(280), likelyRootCauses: [], confidence: null });
    expect(await rustClient.parseFailureProviderReply("x".repeat(2 * 1024 * 1024))).toBeUndefined();
    expect(await rustClient.parseFailureProviderReply('{"likelyRootCauses":["", "text", null, true, false, 0, -0, -0.0, 9007199254740991, -9007199254740991]}')).toEqual({
      summary: "", likelyRootCauses: ["text", "null", "true", "false", "0", "0", "0", "9007199254740991", "-9007199254740991"], confidence: null,
    });
    for (const item of ["0.0", "1.5", "1.0", "1e0", "1e+21", "9007199254740992", "-9007199254740992", "{}", "[]"]) {
      expect(await rustClient.parseFailureProviderReply(`{"likelyRootCauses":[${item}]}`)).toBeUndefined();
    }
    expect(await rustClient.parseFailureProviderReply('{"summary":"partial')).toBeUndefined();
    expect(await wrongToken.parseFailureProviderReply('{"summary":"fixture"}')).toBeUndefined();
    expect(await rustClient.tokenizeIndexChunks(["3HTTP_Server 🚀 fooBar", "the and", "xx_xx 89_88"])).toEqual([
      ["http_server", "http", "server", "foobar"], [], ["xx_xx", "xx", "xx", "_88", "88"],
    ]);
    expect(await wrongToken.tokenizeIndexChunks(["fixture"])).toBeUndefined();
    expect(await rustClient.tokenizeIndexChunks(["x".repeat(256 * 1024)])).toBeUndefined();
    expect(await rustClient.tokenizeIndexChunks(["\ud800"])).toBeUndefined();
  });

  it("writes and reads exact AI catalog settings while isolating project keys", async () => {
    const suffix = crypto.randomUUID().replace(/-/g, "");
    const projectA = `index-a-${suffix}`;
    const projectB = `index-b-${suffix}`;
    const summaryA = JSON.stringify({ generatedAt: "2026-12-19T00:00:00.000Z", repositoryIds: ["fixture-a"], chunkCount: 1 });
    const fullA = JSON.stringify({ generatedAt: "2026-12-19T00:00:00.000Z", repositoryIds: ["fixture-a"], chunks: [
      { filePath: "src/a.ts", content: "alpha", chunkIndex: 0, repositoryId: "fixture-a", tokens: ["alpha"] },
    ] });
    const fullB = JSON.stringify({ generatedAt: "2026-12-19T00:00:01.000Z", repositoryIds: ["fixture-b"], chunks: [] });
    expect(await rustClient.trySetAiIndexCatalog(projectA, "summary", summaryA)).toBe(true);
    expect(await rustClient.trySetAiIndexCatalog(projectA, "full", fullA)).toBe(true);
    expect(await rustClient.trySetAiIndexCatalog(projectB, "full", fullB)).toBe(true);
    const rows = await dataSource.query(
      "SELECT key, value FROM public.settings WHERE key IN ($1, $2, $3) ORDER BY key",
      [`aiAnalysisIndexCatalog:${projectA}`, `aiAnalysisIndexCatalogFull:${projectA}`, `aiAnalysisIndexCatalogFull:${projectB}`],
    ) as Array<{ key: string; value: string }>;
    expect(rows).toEqual([
      { key: `aiAnalysisIndexCatalog:${projectA}`, value: summaryA },
      { key: `aiAnalysisIndexCatalogFull:${projectA}`, value: fullA },
      { key: `aiAnalysisIndexCatalogFull:${projectB}`, value: fullB },
    ]);
    expect(await rustClient.getAiIndexCatalog(projectA, "summary")).toBe(summaryA);
    expect(await rustClient.getAiIndexCatalog(projectA, "full")).toBe(fullA);
    expect(await rustClient.getAiIndexCatalog(projectB, "full")).toBe(fullB);
    expect(await rustClient.getAiIndexCatalog(projectA, "full")).not.toBe(fullB);
    expect(await rustClient.getAiIndexCatalogPair(projectB)).toBeUndefined();
    const pairProbe = await fetch(new URL(`/internal/v1/projects/${projectA}/ai/index-catalog-pair`, rustRunsUrl), {
      headers: { Authorization: `Bearer ${rustToken}` },
    });
    const pairProbeBody = await pairProbe.text();
    expect(pairProbe.status, `catalog pair probe returned ${pairProbe.status}: ${pairProbeBody}`).toBe(200);
    const pairA = await rustClient.getAiIndexCatalogPair(projectA);
    expect(pairA).toEqual({ projectId: projectA, summary: summaryA, full: fullA, createdOrder: null });
    const summaryB = JSON.stringify({ generatedAt: "2026-12-19T00:00:01.000Z", repositoryIds: ["fixture-b"], chunkCount: 0 });
    await migrationDataSource!.query("INSERT INTO public.settings (key, value) VALUES ($1, $2)", [`aiAnalysisIndexCatalog:${projectB}`, summaryA]);
    expect(await rustClient.getAiIndexCatalogPair(projectB)).toBeUndefined();
    await migrationDataSource!.query("UPDATE public.settings SET value = $2 WHERE key = $1", [`aiAnalysisIndexCatalog:${projectB}`, summaryB]);
    expect(await rustClient.getAiIndexCatalogPair(projectB)).toEqual({ projectId: projectB, summary: summaryB, full: fullB, createdOrder: null });
    await migrationDataSource!.query("UPDATE public.settings SET value = $2 WHERE key = $1", [`aiAnalysisIndexCatalog:${projectB}`, "not-json"]);
    expect(await rustClient.getAiIndexCatalogPair(projectB)).toBeUndefined();
    const oversized = " ".repeat(8 * 1024 * 1024 + 1);
    await migrationDataSource!.query("UPDATE public.settings SET value = $2 WHERE key = $1", [`aiAnalysisIndexCatalog:${projectB}`, oversized]);
    expect(await rustClient.getAiIndexCatalogPair(projectB)).toBeUndefined();
    await migrationDataSource!.query("DELETE FROM public.settings WHERE key = $1", [`aiAnalysisIndexCatalog:${projectB}`]);
    const wrongPairToken = new RustRunsReaderClient(rustRunsUrl!, "invalid-synthetic-token");
    expect(await wrongPairToken.getAiIndexCatalogPair(projectA)).toBeUndefined();
    expect(await rustClient.getAiIndexCatalog(`missing-${suffix}`, "full")).toBeNull();
    const wrongToken = new RustRunsReaderClient(rustRunsUrl!, "invalid-synthetic-token");
    await expect(wrongToken.trySetAiIndexCatalog(projectA, "summary", summaryA)).rejects.toThrow("HTTP 401");
    expect(await wrongToken.getAiIndexCatalog(projectA, "summary")).toBeUndefined();
  });

  it("computes ordered document frequencies only for the requested project receipt", async () => {
    const suffix = crypto.randomUUID().replace(/-/g, "");
    const projectA = `frequency-a-${suffix}`;
    const projectB = `frequency-b-${suffix}`;
    const chunks = [["alpha", "alpha", "🚀", ""], [], ["alpha", "beta", "🚀"]];
    const expected = [
      { token: "alpha", count: 2 },
      { token: "🚀", count: 2 },
      { token: "", count: 1 },
      { token: "beta", count: 1 },
    ];
    expect(await rustClient.computeAiIndexDocFrequency(projectA, chunks)).toEqual(expected);
    expect(await rustClient.computeAiIndexDocFrequency(projectB, [["alpha"]])).toEqual([{ token: "alpha", count: 1 }]);
    const wrongToken = new RustRunsReaderClient(rustRunsUrl!, "invalid-synthetic-token");
    expect(await wrongToken.computeAiIndexDocFrequency(projectA, chunks)).toBeUndefined();
    const mismatch = await fetch(new URL(`/internal/v1/projects/${projectA}/ai/index-doc-frequency`, rustRunsUrl), {
      method: "POST",
      headers: { Authorization: `Bearer ${rustToken}`, "Content-Type": "application/json" },
      body: JSON.stringify({ projectId: projectB, chunks }),
    });
    expect(mismatch.status).toBe(400);
  });

  it("scores path hints with project-bound receipts and internal bearer authorization", async () => {
    const suffix = crypto.randomUUID().replace(/-/g, "");
    const projectA = `path-hints-a-${suffix}`;
    const projectB = `path-hints-b-${suffix}`;
    const filePaths = ["src\\auth.ts", "docs/auth.ts", "src/profile.ts", "src/Файл.ts"];
    const hints = ["src/auth.ts", "auth.ts", "auth.ts", "./src/auth.ts", "", "Файл.ts"];
    expect(await rustClient.scoreAiIndexPathHints(projectA, filePaths, hints)).toEqual([60, 60, 0, 15]);
    expect(await rustClient.scoreAiIndexPathHints(projectB, filePaths, ["auth.ts"])).toEqual([15, 15, 0, 0]);
    const wrongToken = new RustRunsReaderClient(rustRunsUrl!, "invalid-synthetic-token");
    expect(await wrongToken.scoreAiIndexPathHints(projectA, filePaths, hints)).toBeUndefined();
    const mismatch = await fetch(new URL(`/internal/v1/projects/${projectA}/ai/index-path-hints`, rustRunsUrl), {
      method: "POST",
      headers: { Authorization: `Bearer ${rustToken}`, "Content-Type": "application/json" },
      body: JSON.stringify({ projectId: projectB, filePaths, hints }),
    });
    expect(mismatch.status).toBe(400);
  });

  it("scores legacy retrieval path hints with project-bound receipts and internal bearer authorization", async () => {
    const suffix = crypto.randomUUID().replace(/-/g, "");
    const projectA = `retrieval-path-hints-a-${suffix}`;
    const projectB = `retrieval-path-hints-b-${suffix}`;
    const filePaths = ["src/auth.ts", "src/Файл.ts", "src/other.ts"];
    const hints = ["auth", "auth", "", "AUTH", "Файл"];
    expect(await rustClient.scoreAiRetrievalPathHints(projectA, filePaths, hints)).toEqual([6, 4, 2]);
    expect(await rustClient.scoreAiRetrievalPathHints(projectB, filePaths, ["AUTH"])).toEqual([0, 0, 0]);
    const wrongToken = new RustRunsReaderClient(rustRunsUrl!, "invalid-synthetic-token");
    expect(await wrongToken.scoreAiRetrievalPathHints(projectA, filePaths, hints)).toBeUndefined();
    const mismatch = await fetch(new URL(`/internal/v1/projects/${projectA}/ai/retrieval-path-hints`, rustRunsUrl), {
      method: "POST",
      headers: { Authorization: `Bearer ${rustToken}`, "Content-Type": "application/json" },
      body: JSON.stringify({ projectId: projectB, filePaths, hints }),
    });
    expect(mismatch.status).toBe(400);
  });

  it("scores legacy retrieval symbol hints with project-bound receipts and internal bearer authorization", async () => {
    const suffix = crypto.randomUUID().replace(/-/g, "");
    const projectA = `retrieval-symbol-hints-a-${suffix}`;
    const projectB = `retrieval-symbol-hints-b-${suffix}`;
    const chunks = [
      { filePath: "src/a.ts", content: "export function renewProject() {}" },
      { filePath: "src/Файл.ts", content: "Файл" },
      { filePath: "src/other.ts", content: "no match" },
    ];
    const hints = ["renew", "renew", "", "RENEW", "Файл"];
    expect(await rustClient.scoreAiRetrievalSymbolHints(projectA, chunks, hints)).toEqual([9, 6, 3]);
    expect(await rustClient.scoreAiRetrievalSymbolHints(projectB, chunks, ["RENEW"])).toEqual([0, 0, 0]);
    const wrongToken = new RustRunsReaderClient(rustRunsUrl!, "invalid-synthetic-token");
    expect(await wrongToken.scoreAiRetrievalSymbolHints(projectA, chunks, hints)).toBeUndefined();
    const mismatch = await fetch(new URL(`/internal/v1/projects/${projectA}/ai/retrieval-symbol-hints`, rustRunsUrl), {
      method: "POST",
      headers: { Authorization: `Bearer ${rustToken}`, "Content-Type": "application/json" },
      body: JSON.stringify({ projectId: projectB, chunks, hints }),
    });
    expect(mismatch.status).toBe(400);
  });

  it("reads one KB article by canonical project and slug with full Bun row parity", async () => {
    const normalizeArticle = (row: Record<string, unknown>): RustKnowledgeBaseArticle => ({
      ...row,
      generatedAt: new Date(row.generatedAt as string | Date).toISOString(),
      createdAt: new Date(row.createdAt as string | Date).toISOString(),
      updatedAt: new Date(row.updatedAt as string | Date).toISOString(),
    } as RustKnowledgeBaseArticle);
    const columns = `id, "projectId", slug, title, content, category, "order", "generatedAt", "indexVersion", metadata, "createdAt", "updatedAt"`;
    for (const projectId of ["project-a", "project-b"]) {
      const [bunArticle] = await dataSource.query(
        `SELECT ${columns} FROM public.kb_article WHERE "projectId" = $1 AND slug = $2`,
        [projectId, "installation"],
      ) as Array<Record<string, unknown>>;
      const rustArticle = await rustClient.getKnowledgeBaseArticle(projectId, "installation");
      expect(rustArticle).toEqual(normalizeArticle(bunArticle!));
    }
    expect((await rustClient.getKnowledgeBaseArticle("project-a", "installation"))?.title).toBe("Install A");
    expect((await rustClient.getKnowledgeBaseArticle("project-b", "installation"))?.title).toBe("Install B");
    expect(await rustClient.getKnowledgeBaseArticle("project-a", "missing")).toBeNull();
    const wrongToken = new RustRunsReaderClient(rustRunsUrl!, "invalid-synthetic-token");
    expect(await wrongToken.getKnowledgeBaseArticle("project-a", "installation")).toBeUndefined();
  });

  it("lists KB category counts within one project without depending on incidental order", async () => {
    const normalizeCategories = (rows: Array<{ category: string; count: number }>) =>
      rows.map(({ category, count }) => ({ category, count })).sort((left, right) =>
        left.category < right.category ? -1 : left.category > right.category ? 1 : 0);
    for (const projectId of ["project-a", "project-b", "project-empty"]) {
      const bunCategories = await dataSource.query(
        `SELECT category, COUNT(*)::integer AS count FROM public.kb_article WHERE "projectId" = $1 GROUP BY category`,
        [projectId],
      ) as Array<{ category: string; count: number }>;
      const directResponse = await fetch(`${rustRunsUrl}/internal/v1/projects/${encodeURIComponent(projectId)}/kb/categories`, {
        method: "POST", headers: { Authorization: `Bearer ${rustToken}` },
      });
      const directBody = await directResponse.text();
      if (!directResponse.ok) throw new Error(`Rust KB categories returned HTTP ${directResponse.status}: ${directBody}`);
      const directCategories = (JSON.parse(directBody) as { categories?: unknown }).categories;
      expect(Array.isArray(directCategories)).toBe(true);
      expect(normalizeCategories(directCategories as typeof bunCategories)).toEqual(normalizeCategories(bunCategories));
      const rustCategories = await rustClient.listKnowledgeBaseCategories(projectId);
      expect(rustCategories).toBeDefined();
      expect(normalizeCategories(rustCategories!)).toEqual(normalizeCategories(bunCategories));
    }
    expect(normalizeCategories((await rustClient.listKnowledgeBaseCategories("project-a"))!)).toEqual([
      { category: "setup", count: 2 }, { category: "troubleshooting", count: 1 },
    ]);
    expect(await rustClient.listKnowledgeBaseCategories("project-empty")).toEqual([]);
    const wrongToken = new RustRunsReaderClient(rustRunsUrl!, "invalid-synthetic-token");
    expect(await wrongToken.listKnowledgeBaseCategories("project-a")).toBeUndefined();
  });

  it("lists complete KB articles with Bun ordering, filtering and project isolation", async () => {
    const normalizeArticles = (rows: Array<Record<string, unknown>>) => rows.map((row) => ({
      ...row,
      generatedAt: new Date(row.generatedAt as string | Date).toISOString(),
      createdAt: new Date(row.createdAt as string | Date).toISOString(),
      updatedAt: new Date(row.updatedAt as string | Date).toISOString(),
    }));
    const columns = `id, "projectId", slug, title, content, category, "order", "generatedAt", "indexVersion", metadata, "createdAt", "updatedAt"`;
    const cases = [
      { projectId: "project-a", category: undefined },
      { projectId: "project-a", category: "setup" },
      { projectId: "project-a", category: "troubleshooting" },
      { projectId: "project-a", category: "missing" },
      { projectId: "project-b", category: undefined },
      { projectId: "project-empty", category: undefined },
    ];
    for (const { projectId, category } of cases) {
      const categoryClause = category ? ` AND category = $2` : "";
      const parameters = category ? [projectId, category] : [projectId];
      const bunArticles = await dataSource.query(
        `SELECT ${columns} FROM public.kb_article WHERE "projectId" = $1${categoryClause} ORDER BY "order" ASC, category ASC`,
        parameters,
      ) as Array<Record<string, unknown>>;
      const rustArticles = await rustClient.listKnowledgeBaseArticles(projectId, category);
      expect(rustArticles).toBeDefined();
      expect(normalizeArticles(rustArticles!)).toEqual(normalizeArticles(bunArticles));
    }
    expect((await rustClient.listKnowledgeBaseArticles("project-a"))?.map(({ slug, title }) => ({ slug, title }))).toEqual([
      { slug: "installation", title: "Install A" },
      { slug: "quick-start", title: "Quick start A" },
      { slug: "troubleshooting", title: "Troubleshooting A" },
    ]);
    expect((await rustClient.listKnowledgeBaseArticles("project-b"))?.[0]?.title).toBe("Install B");
    expect(await rustClient.listKnowledgeBaseArticles("project-empty")).toEqual([]);
    const wrongToken = new RustRunsReaderClient(rustRunsUrl!, "invalid-synthetic-token");
    expect(await wrongToken.listKnowledgeBaseArticles("project-a")).toBeUndefined();
  });

  it("reads project-scoped KB status snapshots with Bun count and latest-row parity", async () => {
    for (const projectId of ["project-a", "project-b", "project-empty"]) {
      const [countRow] = await dataSource.query(
        `SELECT COUNT(*)::integer AS count FROM public.kb_article WHERE "projectId" = $1`,
        [projectId],
      ) as Array<{ count: number }>;
      const [latest] = await dataSource.query(
        `SELECT "generatedAt", "indexVersion" FROM public.kb_article WHERE "projectId" = $1 ORDER BY "generatedAt" DESC LIMIT 1`,
        [projectId],
      ) as Array<{ generatedAt: string | Date; indexVersion: string | null }>;
      const expected = {
        articleCount: countRow!.count,
        lastGeneratedAt: latest?.generatedAt ? new Date(latest.generatedAt).toISOString() : null,
        indexVersion: latest?.indexVersion ?? null,
      };
      const directResponse = await fetch(`${rustRunsUrl}/internal/v1/projects/${encodeURIComponent(projectId)}/kb/status-snapshot`, {
        method: "POST", headers: { Authorization: `Bearer ${rustToken}` },
      });
      const directBody = await directResponse.json() as { snapshot?: Record<string, unknown> };
      expect(directResponse.status).toBe(200);
      expect(directBody.snapshot?.projectId).toBe(projectId);
      expect(directBody.snapshot?.articleCount).toBe(expected.articleCount);
      expect(directBody.snapshot?.lastGeneratedAt === null ? null : new Date(String(directBody.snapshot?.lastGeneratedAt)).toISOString())
        .toBe(expected.lastGeneratedAt);
      expect(directBody.snapshot?.indexVersion).toBe(expected.indexVersion);
      expect(await rustClient.getKnowledgeBaseStatusSnapshot(projectId)).toEqual(expected);
    }
    expect(await rustClient.getKnowledgeBaseStatusSnapshot("project-a")).toMatchObject({ articleCount: 3, indexVersion: null });
    expect(await rustClient.getKnowledgeBaseStatusSnapshot("project-b")).toMatchObject({ articleCount: 1, indexVersion: null });
    expect(await rustClient.getKnowledgeBaseStatusSnapshot("project-empty")).toEqual({
      articleCount: 0, lastGeneratedAt: null, indexVersion: null,
    });
    const wrongToken = new RustRunsReaderClient(rustRunsUrl!, "invalid-synthetic-token");
    expect(await wrongToken.getKnowledgeBaseStatusSnapshot("project-a")).toBeUndefined();
  });

  it("computes Enterprise coverage breakdown rows by exact project key and falls back for unsupported values", async () => {
    const projectA = "coverage-breakdown-a-" + crypto.randomUUID();
    const projectB = "coverage-breakdown-b-" + crypto.randomUUID();
    const projectEmpty = "coverage-breakdown-empty-" + crypto.randomUUID();
    const projectMissing = "coverage-breakdown-missing-" + crypto.randomUUID();
    const projectMalformed = "coverage-breakdown-malformed-" + crypto.randomUUID();
    const unitA = {
      unitId: "synthetic-a", displayName: "Synthetic A", moduleKey: "synthetic", isCritical: false,
      evidence: { codePresence: 0, indexedTestPresence: 0, testPresence: 1, executionFreshness: 0, executionStability: 0, assertionDepth: 0, incidentLink: 0 },
    };
    const unitB = {
      unitId: "synthetic-b", displayName: "Synthetic B", moduleKey: "synthetic", isCritical: true,
      evidence: { codePresence: 1, indexedTestPresence: 1, testPresence: 1, executionFreshness: 1, executionStability: 1, assertionDepth: 1, incidentLink: 1 },
    };
    const rawA = JSON.stringify({ units: [unitA, unitB] });
    const rawB = JSON.stringify({ units: [unitB] });
    const rawEmpty = JSON.stringify({ units: [] });
    const keys = [projectA, projectB, projectEmpty, projectMalformed].map((projectId) => "testCoverageInventory:" + projectId);
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl!, entities: [Settings], synchronize: false });
    await writer.initialize();
    try {
      await writer.query(
        "INSERT INTO public.settings (key, value) VALUES ($1, $2), ($3, $4), ($5, $6), ($7, $8) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        [keys[0], rawA, keys[1], rawB, keys[2], rawEmpty, keys[3], "not-json"],
      );
      for (const [projectId, expected] of [
        [projectA, [
          { ...unitA, effectiveCoverage: 0.3, riskWeight: 0.46, unitConfidence: 0.335 },
          { ...unitB, effectiveCoverage: 1, riskWeight: 0.945, unitConfidence: 0.895 },
        ]],
        [projectB, [{ ...unitB, effectiveCoverage: 1, riskWeight: 0.945, unitConfidence: 0.895 }]],
      ] as Array<[string, Array<RustCoverageBreakdownItem & { isCritical: boolean }>]>) {
        const response = await fetch(
          rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectId) + "/test-coverage/breakdown",
          { method: "POST", headers: { Authorization: `Bearer ${rustToken}` } },
        );
        const body = await response.json() as { projectId?: string; breakdown?: RustCoverageBreakdownItem[] | null };
        expect(response.status).toBe(200);
        expect(body.projectId).toBe(projectId);
        const actual = body.breakdown;
        if (!actual) throw new Error("Rust coverage breakdown was missing");
        expect(actual).toHaveLength(expected.length);
        for (const [index, item] of expected.entries()) {
          const received = actual[index];
          if (!received) throw new Error(`Rust coverage breakdown row ${index} was missing`);
          expect(received).toMatchObject({
            unitId: item.unitId, displayName: item.displayName, moduleKey: item.moduleKey, evidence: item.evidence,
          });
          expect(received.effectiveCoverage).toBeCloseTo(item.effectiveCoverage, 14);
          expect(received.riskWeight).toBeCloseTo(item.riskWeight, 14);
          expect(received.unitConfidence).toBeCloseTo(item.unitConfidence, 14);
        }
        expect(await rustClient.getCoverageBreakdown(projectId)).toEqual(actual);
      }
      expect(await rustClient.getCoverageBreakdown(projectEmpty)).toEqual([]);
      expect(await rustClient.getCoverageBreakdown(projectMissing)).toEqual([]);
      expect(await rustClient.getCoverageBreakdown(projectMalformed)).toBeUndefined();
      const wrongToken = new RustRunsReaderClient(rustRunsUrl!, "invalid-synthetic-token");
      expect(await wrongToken.getCoverageBreakdown(projectA)).toBeUndefined();
      const malformedProject = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectA + ":foreign") + "/test-coverage/breakdown",
        { method: "POST", headers: { Authorization: `Bearer ${rustToken}` } },
      );
      expect(malformedProject.status).toBe(400);
    } finally {
      await writer.query("DELETE FROM public.settings WHERE key = ANY($1)", [keys]);
      await writer.destroy();
    }
  });

  it("aggregates Enterprise coverage inventory by exact project key and falls back for unsupported values", async () => {
    const projectA = "coverage-summary-a-" + crypto.randomUUID();
    const projectB = "coverage-summary-b-" + crypto.randomUUID();
    const projectEmpty = "coverage-summary-empty-" + crypto.randomUUID();
    const projectMissing = "coverage-summary-missing-" + crypto.randomUUID();
    const projectMalformed = "coverage-summary-malformed-" + crypto.randomUUID();
    const unitA = {
      isCritical: false,
      evidence: {
        codePresence: 0, testPresence: 1, executionFreshness: 0, executionStability: 0, assertionDepth: 0, incidentLink: 0,
      },
    };
    const unitB = {
      isCritical: true,
      evidence: {
        codePresence: 1, testPresence: 1, executionFreshness: 1, executionStability: 1, assertionDepth: 1, incidentLink: 1,
      },
    };
    const rawA = JSON.stringify({ units: [unitA] });
    const rawB = JSON.stringify({ units: [unitB] });
    const rawEmpty = JSON.stringify({ units: [] });
    const keys = [projectA, projectB, projectEmpty, projectMalformed].map((projectId) => "testCoverageInventory:" + projectId);
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl!, entities: [Settings], synchronize: false });
    await writer.initialize();
    try {
      await writer.query(
        "INSERT INTO public.settings (key, value) VALUES ($1, $2), ($3, $4), ($5, $6), ($7, $8) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        [keys[0], rawA, keys[1], rawB, keys[2], rawEmpty, keys[3], "not-json"],
      );

      for (const [projectId, expected] of [
        [projectA, { weightedCoverageSum: 0.138, riskWeightSum: 0.46, confidenceWeightedSum: 0.1541, totalUnits: 1, coveredUnits: 0 }],
        [projectB, { weightedCoverageSum: 0.945, riskWeightSum: 0.945, confidenceWeightedSum: 0.845775, totalUnits: 1, coveredUnits: 1 }],
      ] as Array<[string, RustCoverageSummaryAggregate]>) {
        const response = await fetch(
          rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectId) + "/test-coverage/summary-aggregate",
          { method: "POST", headers: { Authorization: "Bearer " + rustToken } },
        );
        const body = await response.json() as { projectId?: string; aggregate?: RustCoverageSummaryAggregate | null };
        expect(response.status).toBe(200);
        expect(body.projectId).toBe(projectId);
        const actual = body.aggregate;
        if (!actual) throw new Error("Rust coverage aggregate was missing");
        expect(actual.weightedCoverageSum).toBeCloseTo(expected.weightedCoverageSum, 12);
        expect(actual.riskWeightSum).toBeCloseTo(expected.riskWeightSum, 12);
        expect(actual.confidenceWeightedSum).toBeCloseTo(expected.confidenceWeightedSum, 12);
        expect(actual.totalUnits).toBe(expected.totalUnits);
        expect(actual.coveredUnits).toBe(expected.coveredUnits);
        expect(await rustClient.getCoverageSummaryAggregate(projectId)).toEqual(actual);
      }

      const zeroAggregate = {
        weightedCoverageSum: 0, riskWeightSum: 0, confidenceWeightedSum: 0, totalUnits: 0, coveredUnits: 0,
      };
      expect(await rustClient.getCoverageSummaryAggregate(projectEmpty)).toEqual(zeroAggregate);
      expect(await rustClient.getCoverageSummaryAggregate(projectMissing)).toEqual(zeroAggregate);
      expect(await rustClient.getCoverageSummaryAggregate(projectMalformed)).toBeUndefined();
      const wrongToken = new RustRunsReaderClient(rustRunsUrl!, "invalid-synthetic-token");
      expect(await wrongToken.getCoverageSummaryAggregate(projectA)).toBeUndefined();
      const malformedProject = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectA + ":foreign") + "/test-coverage/summary-aggregate",
        { method: "POST", headers: { Authorization: `Bearer ${rustToken}` } },
      );
      expect(malformedProject.status).toBe(400);
    } finally {
      await writer.query("DELETE FROM public.settings WHERE key = ANY($1)", [keys]);
      await writer.destroy();
    }
  });

  it("aggregates Enterprise coverage modules by exact project key and preserves Bun inputs", async () => {
    const projectA = "coverage-modules-a-" + crypto.randomUUID();
    const projectB = "coverage-modules-b-" + crypto.randomUUID();
    const projectEmpty = "coverage-modules-empty-" + crypto.randomUUID();
    const projectMalformed = "coverage-modules-malformed-" + crypto.randomUUID();
    const runLow = {
      unitId: "runs-a", displayName: "Runs A", moduleKey: "runs", isCritical: false,
      evidence: { codePresence: 0, indexedTestPresence: 0, testPresence: 1, executionFreshness: 0, executionStability: 0, assertionDepth: 0, incidentLink: 0 },
    };
    const authHigh = {
      unitId: "auth-a", displayName: "Auth A", moduleKey: "auth", isCritical: true,
      evidence: { codePresence: 1, indexedTestPresence: 1, testPresence: 1, executionFreshness: 1, executionStability: 1, assertionDepth: 1, incidentLink: 1 },
    };
    const runAgain = { ...runLow, unitId: "runs-b", displayName: "Runs B" };
    const rawA = JSON.stringify({ units: [runLow, authHigh, runAgain] });
    const rawB = JSON.stringify({ units: [authHigh] });
    const rawEmpty = JSON.stringify({ units: [] });
    const keys = [projectA, projectB, projectEmpty, projectMalformed].map((projectId) => "testCoverageInventory:" + projectId);
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl!, entities: [Settings], synchronize: false });
    await writer.initialize();
    try {
      await writer.query(
        "INSERT INTO public.settings (key, value) VALUES ($1, $2), ($3, $4), ($5, $6), ($7, $8) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        [keys[0], rawA, keys[1], rawB, keys[2], rawEmpty, keys[3], "not-json"],
      );
      const response = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectA) + "/test-coverage/module-aggregates",
        { method: "POST", headers: { Authorization: "Bearer " + rustToken } },
      );
      const body = await response.json() as { projectId?: string; aggregates?: RustCoverageModuleAggregate[] | null };
      expect(response.status).toBe(200);
      expect(body.projectId).toBe(projectA);
      const actual = body.aggregates;
      if (!actual) throw new Error("Rust coverage module aggregates were missing");
      expect(actual).toHaveLength(2);
      expect(actual[0]?.moduleKey).toBe("runs");
      expect(actual[0]?.total).toBe(2);
      expect(actual[0]?.covered).toBe(0);
      expect(actual[0]?.coverageSum).toBeCloseTo(0.276, 14);
      expect(actual[0]?.weightSum).toBeCloseTo(0.92, 14);
      expect(actual[0]?.confidenceSum).toBeCloseTo(0.67, 14);
      expect(actual[1]?.moduleKey).toBe("auth");
      expect(actual[1]?.total).toBe(1);
      expect(actual[1]?.covered).toBe(1);
      expect(actual[1]?.coverageSum).toBeCloseTo(0.945, 14);
      expect(actual[1]?.weightSum).toBeCloseTo(0.945, 14);
      expect(actual[1]?.confidenceSum).toBeCloseTo(0.895, 14);
      expect(await rustClient.getCoverageModuleAggregates(projectA)).toEqual(actual);
      expect(await rustClient.getCoverageModuleAggregates(projectB)).toEqual([{
        moduleKey: "auth", coverageSum: 0.945, weightSum: 0.945, total: 1, covered: 1, confidenceSum: 0.895,
      }]);
      expect(await rustClient.getCoverageModuleAggregates(projectEmpty)).toEqual([]);
      expect(await rustClient.getCoverageModuleAggregates("coverage-modules-missing-" + crypto.randomUUID())).toEqual([]);
      expect(await rustClient.getCoverageModuleAggregates(projectMalformed)).toBeUndefined();

      const wrongToken = new RustRunsReaderClient(rustRunsUrl!, "invalid-synthetic-token");
      expect(await wrongToken.getCoverageModuleAggregates(projectA)).toBeUndefined();
      const malformedProject = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectA + ":foreign") + "/test-coverage/module-aggregates",
        { method: "POST", headers: { Authorization: "Bearer " + rustToken } },
      );
      expect(malformedProject.status).toBe(400);
    } finally {
      await writer.query("DELETE FROM public.settings WHERE key = ANY($1)", [keys]);
      await writer.destroy();
    }
  });

  it("computes Enterprise coverage gaps by exact project key and preserves stable Bun inputs", async () => {
    const projectA = "coverage-gaps-a-" + crypto.randomUUID();
    const projectB = "coverage-gaps-b-" + crypto.randomUUID();
    const projectEmpty = "coverage-gaps-empty-" + crypto.randomUUID();
    const projectMalformed = "coverage-gaps-malformed-" + crypto.randomUUID();
    const unit = (
      unitId: string,
      isCritical: boolean,
      evidence: Partial<{
        codePresence: number; indexedTestPresence: number; testPresence: number; executionFreshness: number;
        executionStability: number; assertionDepth: number; incidentLink: number;
      }>,
    ) => ({
      unitId,
      displayName: unitId,
      moduleKey: "coverage",
      isCritical,
      evidence: {
        codePresence: 0, indexedTestPresence: 0, testPresence: 0, executionFreshness: 0,
        executionStability: 0, assertionDepth: 0, incidentLink: 0,
        ...evidence,
      },
    });
    const units = [
      unit("low", false, { codePresence: 0.5, testPresence: 0.5, executionFreshness: 0.5, executionStability: 0.5 }),
      unit("medium-critical", true, { indexedTestPresence: 0.5, testPresence: 1 }),
      unit("critical", true, { incidentLink: 1 }),
      unit("high-first", false, { codePresence: 0.8, incidentLink: 0.3 }),
      unit("high-second", false, { codePresence: 0.8, incidentLink: 0.3 }),
      unit("recently-not-run", false, { testPresence: 1 }),
      unit("not-gap-at-half", false, {
        codePresence: 0.5, testPresence: 0.5, executionFreshness: 0.5, executionStability: 0.5, assertionDepth: 0.5,
      }),
    ];
    const keys = [projectA, projectB, projectEmpty, projectMalformed].map((projectId) => "testCoverageInventory:" + projectId);
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl!, entities: [Settings], synchronize: false });
    await writer.initialize();
    try {
      await writer.query(
        "INSERT INTO public.settings (key, value) VALUES ($1, $2), ($3, $4), ($5, $6), ($7, $8) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        [keys[0], JSON.stringify({ units }), keys[1], JSON.stringify({ units: [units[2]] }), keys[2], JSON.stringify({ units: [] }), keys[3], "not-json"],
      );
      const response = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectA) + "/test-coverage/gaps",
        { method: "POST", headers: { Authorization: "Bearer " + rustToken } },
      );
      const body = await response.json() as { projectId?: string; gaps?: RustCoverageGapItem[] | null };
      expect(response.status).toBe(200);
      expect(body.projectId).toBe(projectA);
      const actual = body.gaps;
      if (!actual) throw new Error("Rust coverage gaps were missing");
      expect(actual.map((gap) => gap.unitId)).toEqual([
        "low", "medium-critical", "critical", "high-first", "high-second", "recently-not-run",
      ]);
      expect(actual.map((gap) => gap.priority)).toEqual(["low", "medium", "critical", "high", "high", "medium"]);
      expect(actual[0]?.effectiveCoverage).toBeCloseTo(0.45, 14);
      expect(actual[0]?.reason).toBe("Below coverage threshold");
      expect(actual[1]?.reason).toBe("Test source found, but no imported execution evidence; Marked as critical");
      expect(actual[2]?.reason).toBe("No automated tests mapped; Marked as critical; Very low effective coverage");
      expect(actual[3]?.effectiveCoverage).toBeCloseTo(0.2, 14);
      expect(actual[3]?.riskWeight).toBeCloseTo(0.535, 14);
      expect(actual[3]?.unitId).toBe("high-first");
      expect(actual[4]?.unitId).toBe("high-second");
      expect(actual[5]?.reason).toBe("Tests exist but not recently executed");
      expect(await rustClient.getCoverageGaps(projectA)).toEqual(actual);
      expect(await rustClient.getCoverageGaps(projectB)).toHaveLength(1);
      expect(await rustClient.getCoverageGaps(projectEmpty)).toEqual([]);
      expect(await rustClient.getCoverageGaps("coverage-gaps-missing-" + crypto.randomUUID())).toEqual([]);
      expect(await rustClient.getCoverageGaps(projectMalformed)).toBeUndefined();

      const wrongToken = new RustRunsReaderClient(rustRunsUrl!, "invalid-synthetic-token");
      expect(await wrongToken.getCoverageGaps(projectA)).toBeUndefined();
      const malformedProject = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectA + ":foreign") + "/test-coverage/gaps",
        { method: "POST", headers: { Authorization: "Bearer " + rustToken } },
      );
      expect(malformedProject.status).toBe(400);
    } finally {
      await writer.query("DELETE FROM public.settings WHERE key = ANY($1)", [keys]);
      await writer.destroy();
    }
  });

  it("writes Enterprise coverage recommendations to the exact project key once", async () => {
    const projectA = "cov-rec-write-a-" + crypto.randomUUID();
    const projectB = "cov-rec-write-b-" + crypto.randomUUID();
    const oldA = JSON.stringify({ projectId: projectA, generatedAt: "2026-12-18T00:00:00.000Z", items: [{ id: "old-a" }] });
    const oldB = JSON.stringify({ projectId: projectB, generatedAt: "2026-12-18T00:00:00.000Z", items: [{ id: "old-b" }] });
    const nextA = JSON.stringify({ projectId: projectA, generatedAt: "2026-12-19T00:00:00.000Z", items: [{ id: "new-a" }] });
    const keys = ["testCoverageRecommendations:" + projectA, "testCoverageRecommendations:" + projectB];
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl!, entities: [Settings], synchronize: false });
    await writer.initialize();
    try {
      await writer.query(
        "INSERT INTO public.settings (key, value) VALUES ($1, $2), ($3, $4) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        [keys[0], oldA, keys[1], oldB],
      );
      const write = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectA) + "/test-coverage/recommendations",
        {
          method: "PUT",
          headers: { Authorization: "Bearer " + rustToken, "Content-Type": "application/json" },
          body: JSON.stringify({ projectId: projectA, value: nextA }),
        },
      );
      expect(write.status).toBe(204);
      expect(await rustClient.getTestCoverageRecommendations(projectA)).toBe(nextA);
      expect(await rustClient.getTestCoverageRecommendations(projectB)).toBe(oldB);

      const mismatchedProject = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectA) + "/test-coverage/recommendations",
        {
          method: "PUT",
          headers: { Authorization: "Bearer " + rustToken, "Content-Type": "application/json" },
          body: JSON.stringify({ projectId: projectB, value: oldB }),
        },
      );
      expect(mismatchedProject.status).toBe(400);
      expect(await rustClient.getTestCoverageRecommendations(projectA)).toBe(nextA);
      const malformedValue = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectA) + "/test-coverage/recommendations",
        {
          method: "PUT",
          headers: { Authorization: "Bearer " + rustToken, "Content-Type": "application/json" },
          body: JSON.stringify({ projectId: projectA, value: "not-json" }),
        },
      );
      expect(malformedValue.status).toBe(400);
      const wrongToken = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectA) + "/test-coverage/recommendations",
        {
          method: "PUT",
          headers: { Authorization: "Bearer invalid-synthetic-token", "Content-Type": "application/json" },
          body: JSON.stringify({ projectId: projectA, value: nextA }),
        },
      );
      expect(wrongToken.status).toBe(401);
      const malformedProject = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectA + ":foreign") + "/test-coverage/recommendations",
        {
          method: "PUT",
          headers: { Authorization: "Bearer " + rustToken, "Content-Type": "application/json" },
          body: JSON.stringify({ projectId: projectA + ":foreign", value: nextA }),
        },
      );
      expect(malformedProject.status).toBe(400);
    } finally {
      await writer.query("DELETE FROM public.settings WHERE key = ANY($1)", [keys]);
      await writer.destroy();
    }
  });

  it("writes Enterprise coverage inventory to the exact project key once", async () => {
    const projectA = "cov-inv-write-a-" + crypto.randomUUID();
    const projectB = "cov-inv-write-b-" + crypto.randomUUID();
    const oldA = JSON.stringify({ projectId: projectA, indexedTestFiles: 0, totalUnits: 0, units: [], generatedAt: "2026-12-18T00:00:00.000Z" });
    const oldB = JSON.stringify({ projectId: projectB, indexedTestFiles: 0, totalUnits: 0, units: [], generatedAt: "2026-12-18T00:00:00.000Z" });
    const nextA = JSON.stringify({ projectId: projectA, indexedTestFiles: 1, totalUnits: 0, units: [], generatedAt: "2026-12-19T00:00:00.000Z" });
    const keys = ["testCoverageInventory:" + projectA, "testCoverageInventory:" + projectB];
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl!, entities: [Settings], synchronize: false });
    await writer.initialize();
    try {
      await writer.query(
        "INSERT INTO public.settings (key, value) VALUES ($1, $2), ($3, $4) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        [keys[0], oldA, keys[1], oldB],
      );
      const write = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectA) + "/test-coverage/inventory",
        {
          method: "PUT",
          headers: { Authorization: "Bearer " + rustToken, "Content-Type": "application/json" },
          body: JSON.stringify({ projectId: projectA, value: nextA }),
        },
      );
      expect(write.status).toBe(204);
      expect(await rustClient.getTestCoverageInventory(projectA)).toBe(nextA);
      expect(await rustClient.getTestCoverageInventory(projectB)).toBe(oldB);

      const mismatchedProject = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectA) + "/test-coverage/inventory",
        {
          method: "PUT",
          headers: { Authorization: "Bearer " + rustToken, "Content-Type": "application/json" },
          body: JSON.stringify({ projectId: projectB, value: oldB }),
        },
      );
      expect(mismatchedProject.status).toBe(400);
      expect(await rustClient.getTestCoverageInventory(projectA)).toBe(nextA);
      const invalidShape = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectA) + "/test-coverage/inventory",
        {
          method: "PUT",
          headers: { Authorization: "Bearer " + rustToken, "Content-Type": "application/json" },
          body: JSON.stringify({ projectId: projectA, value: JSON.stringify({ ...JSON.parse(nextA), totalUnits: 1 }) }),
        },
      );
      expect(invalidShape.status).toBe(400);
      const wrongToken = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectA) + "/test-coverage/inventory",
        {
          method: "PUT",
          headers: { Authorization: "Bearer invalid-synthetic-token", "Content-Type": "application/json" },
          body: JSON.stringify({ projectId: projectA, value: nextA }),
        },
      );
      expect(wrongToken.status).toBe(401);
      const malformedProject = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectA + ":foreign") + "/test-coverage/inventory",
        {
          method: "PUT",
          headers: { Authorization: "Bearer " + rustToken, "Content-Type": "application/json" },
          body: JSON.stringify({ projectId: projectA + ":foreign", value: nextA }),
        },
      );
      expect(malformedProject.status).toBe(400);
    } finally {
      await writer.query("DELETE FROM public.settings WHERE key = ANY($1)", [keys]);
      await writer.destroy();
    }
  });

  it("rebuilds coverage inventory from scoped project results and isolates projects", async () => {
    const projectA = "project-a";
    const projectB = "project-b";
    const settingKeys = ["testCoverageInventory:" + projectA, "testCoverageInventory:" + projectB];
    const writer = new DataSource({
      type: "postgres", url: writerDatabaseUrl!, entities: [Settings], synchronize: false,
    });
    await writer.initialize();
    const previous: Array<{ key: string; value: string }> = await writer.query(
      "SELECT key, value FROM public.settings WHERE key = ANY($1::text[])", [settingKeys],
    );
    try {
      const input = (projectId: string) => ({
        projectId,
        includeImportedRunResults: true,
        indexedTestFiles: 1,
        indexedTestUnitIds: ["checkout"],
        generatedAt: "2026-12-19T00:00:00.000Z",
        units: [{ unitId: "checkout", unitType: "api_endpoint" as const, moduleKey: "runs", displayName: "Checkout", isCritical: true, testKeywords: ["checkout"] }],
      });

      const unauthorized = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectA) + "/test-coverage/inventory/rebuild",
        { method: "POST", headers: { Authorization: "Bearer invalid-synthetic-token", "Content-Type": "application/json" }, body: JSON.stringify(input(projectA)) },
      );
      expect(unauthorized.status).toBe(401);
      const mismatchedProject = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectA) + "/test-coverage/inventory/rebuild",
        { method: "POST", headers: { Authorization: "Bearer " + rustToken, "Content-Type": "application/json" }, body: JSON.stringify(input(projectB)) },
      );
      expect(mismatchedProject.status).toBe(400);

      const inventoryA = await rustClient.rebuildCoverageInventory(input(projectA));
      const inventoryB = await rustClient.rebuildCoverageInventory(input(projectB));
      expect(inventoryA.units[0]?.evidence).toEqual({
        codePresence: 1, indexedTestPresence: 1, testPresence: 1, executionFreshness: 0.8,
        executionStability: 0.4, assertionDepth: 0.5, incidentLink: 0,
      });
      expect(inventoryB.units[0]?.evidence).toEqual({
        codePresence: 1, indexedTestPresence: 1, testPresence: 1, executionFreshness: 0.8,
        executionStability: 0.9, assertionDepth: 0.5, incidentLink: 0,
      });
      const storedA = await writer.query("SELECT value FROM public.settings WHERE key = $1", [settingKeys[0]]);
      const storedB = await writer.query("SELECT value FROM public.settings WHERE key = $1", [settingKeys[1]]);
      expect(JSON.parse(storedA[0].value)).toEqual(inventoryA);
      expect(JSON.parse(storedB[0].value)).toEqual(inventoryB);
    } finally {
      await writer.query("DELETE FROM public.settings WHERE key = ANY($1::text[])", [settingKeys]);
      for (const row of previous) await writer.query("INSERT INTO public.settings (key, value) VALUES ($1, $2)", [row.key, row.value]);
      await writer.destroy();
    }
  });

  it("reads raw Enterprise coverage inventory values through an exact project-scoped key", async () => {
    const projectA = "coverage-a-" + crypto.randomUUID();
    const projectB = "coverage-b-" + crypto.randomUUID();
    const projectEmpty = "coverage-empty-" + crypto.randomUUID();
    const rawA = JSON.stringify({ items: [{ id: "recommendation-a", unitId: "a" }] });
    const rawB = JSON.stringify({ items: [{ id: "recommendation-b", unitId: "b" }] });
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl!, entities: [Settings], synchronize: false });
    await writer.initialize();
    try {
      await writer.query(
        "INSERT INTO public.settings (key, value) VALUES ($1, $2), ($3, $4) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        ["testCoverageInventory:" + projectA, rawA, "testCoverageInventory:" + projectB, rawB],
      );
    } finally {
      await writer.destroy();
    }

    for (const [projectId, expected] of [[projectA, rawA], [projectB, rawB], [projectEmpty, null]] as const) {
      const response = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectId) + "/test-coverage/inventory",
        { method: "POST", headers: { Authorization: "Bearer " + rustToken } },
      );
      const body = await response.json() as { projectId?: string; value?: string | null };
      expect(response.status).toBe(200);
      expect(body.projectId).toBe(projectId);
      expect(body.value).toBe(expected);
      expect(await rustClient.getTestCoverageInventory(projectId)).toBe(expected);
    }

    const wrongToken = new RustRunsReaderClient(rustRunsUrl!, "invalid-synthetic-token");
    expect(await wrongToken.getTestCoverageInventory(projectA)).toBeUndefined();
  });

  it("reads raw Enterprise coverage recommendations values through an exact project-scoped key", async () => {
    const projectA = "coverage-a-" + crypto.randomUUID();
    const projectB = "coverage-b-" + crypto.randomUUID();
    const projectEmpty = "coverage-empty-" + crypto.randomUUID();
    const rawA = JSON.stringify({ projectId: projectA, totalUnits: 1, units: [{ unitId: "a" }], generatedAt: null });
    const rawB = JSON.stringify({ projectId: projectB, totalUnits: 2, units: [{ unitId: "b" }], generatedAt: null });
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl!, entities: [Settings], synchronize: false });
    await writer.initialize();
    try {
      await writer.query(
        "INSERT INTO public.settings (key, value) VALUES ($1, $2), ($3, $4) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        ["testCoverageRecommendations:" + projectA, rawA, "testCoverageRecommendations:" + projectB, rawB],
      );
    } finally {
      await writer.destroy();
    }

    for (const [projectId, expected] of [[projectA, rawA], [projectB, rawB], [projectEmpty, null]] as const) {
      const response = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectId) + "/test-coverage/recommendations",
        { method: "POST", headers: { Authorization: "Bearer " + rustToken } },
      );
      const body = await response.json() as { projectId?: string; value?: string | null };
      expect(response.status).toBe(200);
      expect(body.projectId).toBe(projectId);
      expect(body.value).toBe(expected);
      expect(await rustClient.getTestCoverageRecommendations(projectId)).toBe(expected);
    }

    const wrongToken = new RustRunsReaderClient(rustRunsUrl!, "invalid-synthetic-token");
    expect(await wrongToken.getTestCoverageRecommendations(projectA)).toBeUndefined();
  });

  it("reads KB generation job snapshots by exact project key and rejects unauthorized or foreign reads", async () => {
    const projectA = "kb-job-a-" + crypto.randomUUID();
    const projectB = "kb-job-b-" + crypto.randomUUID();
    const projectEmpty = "kb-job-empty-" + crypto.randomUUID();
    const rawA = JSON.stringify({
      jobId: crypto.randomUUID(), projectId: projectA, status: "running",
      progress: { current: 1, total: 2, currentTopic: "synthetic A" },
    });
    const rawB = JSON.stringify({
      jobId: crypto.randomUUID(), projectId: projectB, status: "failed",
      progress: { current: 2, total: 2, currentTopic: "synthetic B" },
    });
    const keyA = "aiKbGenerationJob:" + projectA;
    const keyB = "aiKbGenerationJob:" + projectB;
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl!, entities: [Settings], synchronize: false });
    await writer.initialize();
    try {
      await writer.query(
        "INSERT INTO public.settings (key, value) VALUES ($1, $2), ($3, $4) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        [keyA, rawA, keyB, rawB],
      );

      for (const [projectId, expected] of [[projectA, rawA], [projectB, rawB], [projectEmpty, null]] as const) {
        const response = await fetch(
          rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectId) + "/kb/generation-job",
          { method: "POST", headers: { Authorization: "Bearer " + rustToken } },
        );
        const body = await response.json() as { projectId?: string; value?: string | null };
        expect(response.status).toBe(200);
        expect(body.projectId).toBe(projectId);
        expect(body.value).toBe(expected);
        expect(await rustClient.getKbGenerationJob(projectId)).toBe(expected);
      }

      const wrongToken = new RustRunsReaderClient(rustRunsUrl!, "invalid-synthetic-token");
      expect(await wrongToken.getKbGenerationJob(projectA)).toBeUndefined();
      const malformedProject = await fetch(
        rustRunsUrl + "/internal/v1/projects/" + encodeURIComponent(projectA + ":foreign") + "/kb/generation-job",
        { method: "POST", headers: { Authorization: "Bearer " + rustToken } },
      );
      expect(malformedProject.ok).toBe(false);
    } finally {
      await writer.query("DELETE FROM public.settings WHERE key IN ($1, $2)", [keyA, keyB]);
      await writer.destroy();
    }
  });

  it("creates rerun rows with separate job and item failure boundaries", async () => {
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl,
      entities: [TestRerunJob, TestRerunJobItem], synchronize: false });
    await writer.initialize();
    const marker = "rust-create-parity-test";
    const now = new Date();
    const fields: Partial<TestRerunJob> = { parentRunId: 7, projectId: "project-a", requestedByUserId: marker,
      status: "queued", framework: "playwright", executionMode: "ci-webhook", selectionMode: "single",
      triggerMode: "tests_only", selectors: [{ kind: "testName", value: "synthetic" }], createdAt: now, updatedAt: now };
    try {
      const bun = await writer.getRepository(TestRerunJob).save(writer.getRepository(TestRerunJob).create(fields));
      await writer.getRepository(TestRerunJobItem).save(writer.getRepository(TestRerunJobItem).create({
        rerunJobId: bun.id, selectorKind: "testName", selectorValue: "synthetic", status: "queued", createdAt: now, updatedAt: now,
      }));
      const rustId = await rustClient.createRerunJob(fields);
      const bunJob = await writer.getRepository(TestRerunJob).findOneByOrFail({ id: bun.id });
      const rustJob = await writer.getRepository(TestRerunJob).findOneByOrFail({ id: rustId });
      expect({ ...rustJob, id: bun.id }).toEqual(bunJob);
      const items = await writer.getRepository(TestRerunJobItem).find({ where: { rerunJobId: rustId } });
      expect(items.map(({ selectorKind, selectorValue, status }) => ({ selectorKind, selectorValue, status }))).toEqual([
        { selectorKind: "testName", selectorValue: "synthetic", status: "queued" },
      ]);
      await expect(rustClient.createRerunJob({ ...fields, selectors: [{ kind: "testName", value: "bad", testResultId: "not-a-uuid" }] })).rejects.toThrow();
      expect(await writer.getRepository(TestRerunJob).countBy({ requestedByUserId: marker })).toBe(3);
      const response = await fetch(`${rustRunsUrl}/internal/v1/projects/project-b/reruns`, {
        method: "POST", headers: { Authorization: `Bearer ${rustToken}`, "Content-Type": "application/json" },
        body: JSON.stringify({ ...fields, timeZone: "UTC" }),
      });
      expect(response.status).toBe(404);
      expect(await writer.getRepository(TestRerunJob).countBy({ requestedByUserId: marker })).toBe(3);
      const dispatchTime = new Date();
      const accepted = {
        status: "running" as const, startedAt: dispatchTime, updatedAt: dispatchTime,
        metadata: { synthetic: true, execution: { accepted: true, externalRunId: "fixture-ci-id", renderedCommand: "fixture command" } },
      };
      await expect(new RustRunsReaderClient(rustRunsUrl!, "wrong-fixture-token")
        .finalizeRerunDispatch("project-a", rustId, accepted)).rejects.toThrow("dispatch result write failed");
      await rustClient.finalizeRerunDispatch("project-b", rustId, accepted);
      expect(await writer.getRepository(TestRerunJob).findOneByOrFail({ id: rustId })).toEqual(rustJob);
      await rustClient.finalizeRerunDispatch("project-a", rustId, accepted);
      expect(await writer.getRepository(TestRerunJob).findOneByOrFail({ id: rustId })).toMatchObject({
        status: "running", startedAt: dispatchTime, updatedAt: dispatchTime, metadata: accepted.metadata,
      });
      await rustClient.cancelRerunJob("project-a", rustId, "fixture-owner");
      const canceled = await writer.getRepository(TestRerunJob).findOneByOrFail({ id: rustId });
      expect(canceled).toMatchObject({ status: "canceled", message: "Canceled by fixture-owner" });
      await rustClient.finalizeRerunDispatch("project-a", rustId, accepted);
      expect(await writer.getRepository(TestRerunJob).findOneByOrFail({ id: rustId })).toEqual(canceled);
      expect(await writer.getRepository(TestRerunJobItem).findOneByOrFail({ rerunJobId: rustId })).toMatchObject({ status: "canceled" });
    } finally {
      await writer.getRepository(TestRerunJob).delete({ requestedByUserId: marker });
      await writer.destroy();
    }
  });

  it("compares public rerun creation responses and stored rows with project and role checks", async () => {
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl,
      entities: [TestRerunJob, TestRerunJobItem], synchronize: false });
    await writer.initialize();
    const projects = { resolveProjectId: async (projectId?: string) => projectId ?? "default" };
    const runRepo = { createQueryBuilder: () => {
      let id = 0; let projectId = "";
      const query = {
        where: (_sql: string, params: { id: number }) => { id = params.id; return query; },
        andWhere: (_sql: string, params: { projectId: string }) => { projectId = params.projectId; return query; },
        getOne: async () => (await writer.query('SELECT id FROM test_run WHERE id = $1 AND "projectId" = $2', [id, projectId]))[0] ?? null,
      };
      return query;
    } };
    const service = new RerunsService(writer.getRepository(TestRerunJob), writer.getRepository(TestRerunJobItem),
      runRepo as any, { get: async () => JSON.stringify({ profiles: [{
        id: "synthetic-ci", name: "Synthetic CI", framework: "playwright", executionMode: "ci-webhook",
        commandTemplate: "fixture {{selectorExpression}}", ciTriggerUrl: "https://fixture-ci.invalid/", enabled: true,
      }] }) } as any, projects);
    const app = (gate: boolean, role: "owner" | "viewer" = "owner", dispatchGate = gate) => createTestApp({ services: {
      config: createTestConfig({ rustWritesEnabled: gate, rustRerunDispatchWritesEnabled: dispatchGate }), projects: projects as AppServices["projects"],
      projectAccess: { hasProjectAccess: async (_user, _project, roles) => Boolean(roles?.includes(role)) } as AppServices["projectAccess"],
      reruns: service, rustRuns: rustClient,
    } });
    const send = (gate: boolean, project: string, run: number, role: "owner" | "viewer" = "owner", dispatchGate = gate) => app(gate, role, dispatchGate).handle(new Request(
      `http://localhost/api/v1/projects/${project}/runs/${run}/rerun`, {
        method: "POST", headers: { ...authHeaders, "Content-Type": "application/json" },
        body: JSON.stringify({ selectors: [{ kind: "testName", value: "synthetic-create" }], metadata: { synthetic: true } }),
      },
    ));
    const ids: string[] = [];
    try {
      const bun = await send(false, "project-a", 7); const rust = await send(true, "project-a", 7);
      expect(bun.status).toBe(200); expect(rust.status).toBe(200);
      const bunBody = await bun.json(); const rustBody = await rust.json();
      ids.push(bunBody.data.jobId, rustBody.data.jobId);
      const rows = await Promise.all(ids.map(async (id) => ({
        job: await writer.getRepository(TestRerunJob).findOneByOrFail({ id }),
        items: await writer.getRepository(TestRerunJobItem).find({ where: { rerunJobId: id }, order: { selectorValue: "ASC" } }),
      })));
      for (const [index, body] of [bunBody, rustBody].entries()) {
        for (const field of ["createdAt", "updatedAt"] as const) {
          expect(body.data[field]).toBe(rows[index]!.job[field].toISOString());
          for (const item of rows[index]!.items) expect(item[field].toISOString()).toBe(body.data.createdAt);
        }
      }
      const normalize = (value: unknown): unknown => {
        if (value instanceof Date) return "<time>";
        if (Array.isArray(value)) return value.map(normalize);
        if (!value || typeof value !== "object") return value;
        return Object.fromEntries(Object.entries(value).map(([key, child]) => [key,
          ["id", "jobId", "rerunJobId", "correlationId"].includes(key) ? "<id>" :
          ["createdAt", "updatedAt", "completedAt", "timestamp"].includes(key) ? "<time>" : normalize(child)]));
      };
      expect(normalize(rustBody)).toEqual(normalize(bunBody));
      expect(normalize(rows[1])).toEqual(normalize(rows[0]));
      expect(rustBody.data).toMatchObject({ status: "failed", message: "Outbound host is not allowlisted" });
      expect(rows[1]?.job.completedAt?.toISOString()).toBe(rustBody.data.completedAt);
      expect(rows[1]?.job.metadata).toMatchObject({ synthetic: true, execution: { accepted: false, renderedCommand: expect.any(String) } });
      expect(rows[1]?.items[0]?.status).toBe("queued");
      const rollback = await send(true, "project-a", 7, "owner", false);
      expect(rollback.status).toBe(200);
      const rollbackBody = await rollback.json();
      ids.push(rollbackBody.data.jobId);
      expect(normalize(rollbackBody)).toEqual(normalize(bunBody));
      for (const gate of [false, true]) {
        expect((await send(gate, "project-a", 8)).status).toBe(404);
        expect((await send(gate, "project-a", 7, "viewer")).status).toBe(403);
      }
    } finally {
      if (ids.length) await writer.getRepository(TestRerunJob).delete(ids);
      await writer.destroy();
    }
  });

  it("compares public notification history including filters and project isolation", async () => {
    const reader = new DataSource({ type: "postgres", url: databaseUrl, entities: [NotificationDelivery], synchronize: false });
    await reader.initialize();
    try {
      const service = new NotificationsNativeService(reader.getRepository(NotificationDelivery), {} as any, {} as any);
      const app = (gate: boolean) => createTestApp({ services: createProjectScopedServices({
        projects: { resolveProjectId: async (projectId: string) => projectId } as unknown as AppServices["projects"],
        notifications: service, ...(gate ? { rustRuns: rustClient } : {}),
      }, "project-a") });
      for (const suffix of ["", "?limit=1", "?limit=0", "?limit=bad", "?status=failed", "?status=missing", "?runId=7", "?runId=0x7", "?runId=", "?runId=bad", "?limit=-1", "?limit=1.5"]) {
        const url = `http://localhost/api/v1/projects/project-a/notification-deliveries${suffix}`;
        const bun = await app(false).handle(new Request(url, { headers: authHeaders }));
        const rust = await app(true).handle(new Request(url, { headers: authHeaders }));
        expect(rust.status).toBe(bun.status);
        const bunBody = await bun.json(); const rustBody = await rust.json();
        if (bunBody.error?.correlationId) { bunBody.error.correlationId = "<id>"; rustBody.error.correlationId = "<id>"; }
        expect(normalizeVolatileFields(rustBody)).toEqual(normalizeVolatileFields(bunBody));
        if (suffix === "") {
          expect(rustBody.data.map((row: NotificationDelivery) => row.id)).toEqual([
            "b0000000-0000-4000-8000-000000000001", "b0000000-0000-4000-8000-000000000002",
          ]);
          expect(rustBody.data[1].deliveredAt).toBeTruthy();
          expect(rustBody.data[1].runId).toBeNull();
        }
      }
      const foreign = await rustClient.getNotificationHistory("project-b", { limit: 50 });
      expect(foreign?.map((row) => row.projectId)).toEqual(["project-b"]);
    } finally { await reader.destroy(); }
  });

  it("persists synthetic notification deliveries with Bun parity and atomic failures", async () => {
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl, entities: [NotificationDelivery], synchronize: false });
    await writer.initialize();
    const repo = writer.getRepository(NotificationDelivery);
    const record: Partial<NotificationDelivery> = { projectId: "project-a", event: "synthetic-write", destinationId: "synthetic", destinationType: "webhook", status: "sent", attempt: 1, dedupeKey: "synthetic-write", runId: 7, responseCode: 200, requestPayload: "{}", triggeredBy: "run-completion", deliveredAt: new Date("2026-12-17T10:00:00Z") };
    try {
      const bun = await repo.save(repo.create(record));
      await rustClient.createNotificationDelivery(record);
      const rows = await repo.find({ where: { dedupeKey: "synthetic-write" }, order: { createdAt: "ASC" } });
      expect(rows).toHaveLength(2);
      const rust = rows.find((row) => row.id !== bun.id)!;
      expect({ ...rust, id: bun.id, createdAt: bun.createdAt }).toEqual(bun);
      await expect(rustClient.createNotificationDelivery({ ...record, destinationId: "x".repeat(65) })).rejects.toThrow();
      expect(await repo.countBy({ dedupeKey: "synthetic-write" })).toBe(2);
      const mismatch = await fetch(`${rustRunsUrl}/internal/v1/projects/project-b/notification-deliveries`, {
        method: "POST", headers: { Authorization: `Bearer ${rustToken}`, "Content-Type": "application/json" },
        body: JSON.stringify({ ...record, timeZone: "UTC" }),
      });
      expect(mismatch.status).toBe(400);
      expect(await repo.countBy({ dedupeKey: "synthetic-write" })).toBe(2);
    } finally { await repo.delete({ dedupeKey: "synthetic-write" }); await writer.destroy(); }
  });

  it("matches manual notification delivery HTTP responses and persisted rows", async () => {
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl, entities: [NotificationDelivery], synchronize: false });
    await writer.initialize();
    const repo = writer.getRepository(NotificationDelivery);
    const originalFetch = globalThis.fetch;
    const fixedTime = new Date("2026-12-17T11:22:33.000Z");
    let externalCalls = 0;
    globalThis.fetch = (async (input: string | URL | Request) => {
      expect(String(input)).toBe("https://example.com/notification");
      externalCalls++;
      return new Response("ok", { status: 200 });
    }) as unknown as typeof fetch;
    const settings = { get: async () => JSON.stringify({ destinations: [
      { enabled: true, id: "synthetic-manual", type: "webhook", url: "https://example.com/notification" },
    ] }) };
    const app = (gate: boolean) => createTestApp({ services: createProjectScopedServices({
      projects: { resolveProjectId: async (projectId: string) => projectId } as unknown as AppServices["projects"],
      notifications: new NotificationsNativeService(repo, {} as any, settings as any, ["example.com"],
        gate ? (record) => rustClient.createNotificationDelivery(record) : undefined),
    }, "project-a") });
    const send = (gate: boolean) => app(gate).handle(new Request(
      "http://localhost/api/v1/projects/project-a/notification-rules/test-delivery", {
        method: "POST", headers: { ...authHeaders, "Content-Type": "application/json" }, body: "{}",
      },
    ));
    try {
      setSystemTime(fixedTime);
      const bun = await send(false); const rust = await send(true);
      expect(bun.status).toBe(200); expect(rust.status).toBe(200);
      expect(normalizeVolatileFields(await rust.json())).toEqual(normalizeVolatileFields(await bun.json()));
      expect(externalCalls).toBe(2);
      const rows = await repo.find({ where: { destinationId: "synthetic-manual" }, order: { createdAt: "ASC" } });
      expect(rows).toHaveLength(2);
      expect(rows[0]!.deliveredAt?.toISOString()).toBe(fixedTime.toISOString());
      expect(rows[1]!.deliveredAt?.toISOString()).toBe(fixedTime.toISOString());
      expect(Number.isFinite(rows[0]!.createdAt.getTime())).toBe(true);
      expect(Number.isFinite(rows[1]!.createdAt.getTime())).toBe(true);
      expect({ ...rows[1], id: rows[0]!.id, createdAt: rows[0]!.createdAt }).toEqual(rows[0]);
      expect(rows[0]).toMatchObject({ projectId: "project-a", event: "test.manual", destinationId: "synthetic-manual",
        destinationType: "webhook", status: "sent", attempt: 1, triggeredBy: "manual-test", runId: null,
        responseCode: null, requestPayload: null, responseBody: null, errorMessage: null });
    } finally {
      setSystemTime();
      globalThis.fetch = originalFetch;
      await repo.delete({ destinationId: "synthetic-manual" });
      await writer.destroy();
    }
  });

  it("compares public notification rules reads and writes on isolated PostgreSQL", async () => {
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl, entities: [Settings, NotificationDelivery], synchronize: false });
    await writer.initialize();
    const repo = writer.getRepository(Settings);
    const notifications = new NotificationsNativeService(writer.getRepository(NotificationDelivery), {} as any, new SimpleSettingsService(repo));
    const projects = { resolveProjectId: async (project: string) => project };
    const app = (gate: boolean) => createTestApp({ services: {
      config: createTestConfig({ rustWritesEnabled: gate }), projects: projects as AppServices["projects"],
      projectAccess: { hasProjectAccess: async () => true } as unknown as AppServices["projectAccess"],
      notifications, ...(gate ? { rustRuns: rustClient } : {}),
    } });
    const send = (gate: boolean, project: string, method: "GET" | "PUT", body?: unknown) => app(gate).handle(new Request(
      `http://localhost/api/v1/projects/${project}/notification-rules`, { method, headers: { ...authHeaders, "Content-Type": "application/json" },
        ...(method === "PUT" ? { body: JSON.stringify(body) } : {}) },
    ));
    const a = "rules-test-a"; const b = "rules-test-b"; const tooLong = "p".repeat(250);
    try {
      for (const [project, gate] of [[a, false], [b, true]] as const) {
        const initial = await send(gate, project, "GET"); expect(initial.status).toBe(200); expect((await initial.json()).data).toEqual({});
        for (const value of [{ enabled: true, list: [1, null, "value"] }, ["updated", false]]) {
          const response = await send(gate, project, "PUT", value); expect(response.status).toBe(200);
          expect((await response.json()).data).toEqual(value);
          const stored = await repo.findOneByOrFail({ key: `notification:rules:${project}` });
          expect(stored.value).toBe(JSON.stringify(value));
          expect((await (await send(gate, project, "GET")).json()).data).toEqual(value);
        }
      }
      const sameValue = { enabled: false, channels: ["synthetic"] };
      const beforeUpdate = await repo.findOneByOrFail({ key: `notification:rules:${b}` });
      const bunPut = await send(false, b, "PUT", sameValue); const rustPut = await send(true, b, "PUT", sameValue);
      expect(bunPut.status).toBe(200); expect(rustPut.status).toBe(200);
      expect(normalizeVolatileFields(await rustPut.json())).toEqual(normalizeVolatileFields(await bunPut.json()));
      const afterUpdate = await repo.findOneByOrFail({ key: `notification:rules:${b}` });
      expect(afterUpdate.updatedAt.toISOString()).toBe(beforeUpdate.updatedAt.toISOString());
      const concurrent = await Promise.all([send(true, "rules-test-concurrent", "PUT", { version: 1 }), send(true, "rules-test-concurrent", "PUT", { version: 2 })]);
      expect(concurrent.map((response) => response.status)).toEqual([200, 200]);
      const concurrentRows = await repo.findBy({ key: "notification:rules:rules-test-concurrent" });
      expect(concurrentRows).toHaveLength(1);
      expect([{ version: 1 }, { version: 2 }]).toContainEqual(JSON.parse(concurrentRows[0]!.value));
      const bun = await send(false, b, "GET"); const rust = await send(true, b, "GET");
      expect(normalizeVolatileFields(await rust.json())).toEqual(normalizeVolatileFields(await bun.json()));
      expect((await send(true, "rules-test-other", "GET")).status).toBe(200);
      expect((await (await send(true, "rules-test-other", "GET")).json()).data).toEqual({});
      expect((await send(true, tooLong, "PUT", { fail: true })).status).toBe(500);
      expect(await repo.findOneBy({ key: `notification:rules:${tooLong}` })).toBeNull();
    } finally {
      await repo.delete({ key: `notification:rules:${a}` }); await repo.delete({ key: `notification:rules:${b}` });
      await repo.delete({ key: "notification:rules:rules-test-concurrent" });
      await writer.destroy();
    }
  });

  it("creates public runs with Bun and Rust persistence parity and no fallback", async () => {
    const writer = createDataSource(createTestConfig({ databaseUrl: writerDatabaseUrl! }));
    await writer.initialize();
    const projects = { resolveProjectId: async (projectId?: string) => projectId ?? "default" };
    let rustCalls = 0; let bunSaves = 0;
    const repo = writer.getRepository(TestRun); const saved = repo.save.bind(repo);
    repo.save = (async (...args: any[]) => { bunSaves++; return saved(...args as [any]); }) as typeof repo.save;
    const make = (gate: boolean, role: "owner" | "viewer" = "owner", fail = false) => createTestApp({ services: {
      config: createTestConfig({ rustWritesEnabled: gate }), projects: projects as AppServices["projects"],
      projectAccess: { hasProjectAccess: async (_u, _p, roles) => Boolean(roles?.includes(role)) } as AppServices["projectAccess"],
      runs: new RunsService(repo, writer.getRepository(TestResult), projects as any, undefined,
        gate ? async (run) => { rustCalls++; if (fail) throw new Error("ambiguous write"); return rustClient.createRun(run); } : undefined) as AppServices["runs"],
    } });
    const send = (gate: boolean, body: unknown, role: "owner" | "viewer" = "owner", fail = false) => make(gate, role, fail).handle(new Request(
      "http://localhost/api/v1/projects/project-a/runs/", { method: "POST", headers: { ...authHeaders, "Content-Type": "application/json" }, body: JSON.stringify(body) },
    ));
    const ids: number[] = [];
    try {
      const body = { name: "synthetic create", uuid: "external-not-a-uuid", tags: ["alpha"], branch: "main", environment: "test" };
      const bun = await send(false, body); const rust = await send(true, body);
      expect(bun.status).toBe(200); expect(rust.status).toBe(200);
      const a = await bun.json(); const b = await rust.json(); ids.push(a.data.id, b.data.id);
      const rows = await Promise.all(ids.map((id) => repo.findOneByOrFail({ id })));
      for (const [index, response] of [a, b].entries()) expect(response.data.startTime).toBe(rows[index]!.startTime.toISOString());
      const normalize = (v: any): any => Array.isArray(v) ? v.map(normalize) : v && typeof v === "object" && !(v instanceof Date) ? Object.fromEntries(Object.entries(v).map(([k, x]) => [k, k === "id" ? "<id>" : ["startTime", "timestamp"].includes(k) ? "<time>" : normalize(x)])) : v instanceof Date ? "<time>" : v;
      expect(normalize(a)).toEqual(normalize(b)); expect(normalize(rows[0])).toEqual(normalize(rows[1]));
      const defaults = await send(true, { name: "synthetic defaults" }); expect(defaults.status).toBe(200);
      const defaultBody = await defaults.json(); ids.push(defaultBody.data.id);
      expect(defaultBody.data).toMatchObject({ branch: null, environment: null, endTime: null, tags: [], status: "running" });
      expect(defaultBody.data.uuid).toMatch(/^[0-9a-f-]{36}$/i);
      expect((await send(true, { name: "" })).status).toBe(400);
      expect((await send(true, body, "viewer")).status).toBe(403);
      const prior = bunSaves; expect((await send(true, body, "owner", true)).status).toBe(500); expect(bunSaves).toBe(prior);
      expect(rustCalls).toBe(3);
      const foreign = await fetch(`${rustRunsUrl}/internal/v1/projects/project-b/runs`, { method: "POST", headers: { Authorization: `Bearer ${rustToken}`, "Content-Type": "application/json" }, body: JSON.stringify({ projectId: "project-a", name: "foreign", uuid: "x", status: "running", tags: [], startTime: new Date().toISOString(), timeZone: "UTC" }) });
      expect(foreign.status).toBe(400);
      const invalid = await fetch(`${rustRunsUrl}/internal/v1/projects/project-a/runs`, { method: "POST", headers: { Authorization: `Bearer ${rustToken}`, "Content-Type": "application/json" }, body: JSON.stringify({ projectId: "project-a", name: "synthetic invalid timezone", uuid: "x", status: "running", tags: [], startTime: new Date().toISOString(), timeZone: "Invalid/Zone" }) });
      expect(invalid.status).toBe(500);
      expect(await repo.countBy({ name: "synthetic invalid timezone" })).toBe(0);
    } finally { if (ids.length) await repo.delete(ids); await writer.destroy(); }
  });

  it("shares run creation with Bun and Rust Allure directory imports", async () => {
    const writer = createDataSource(createTestConfig({ databaseUrl: writerDatabaseUrl! }));
    await writer.initialize();
    const directory = await mkdtemp(join(tmpdir(), "veriqorn-import-create-"));
    const repo = writer.getRepository(TestRun); const ids: number[] = []; let rustWrites = 0; let finishWrites = 0; let notices = 0;
    const projects = { resolveProjectId: async (id?: string) => id ?? "default" };
    const app = (gate: boolean, failImport = false) => createTestApp({ services: {
      config: createTestConfig({ rustWritesEnabled: gate, importRoot: directory }), projects: projects as AppServices["projects"],
      projectAccess: { hasProjectAccess: async () => true } as unknown as AppServices["projectAccess"],
      runs: new RunsService(repo, writer.getRepository(TestResult), projects as any, { dispatchRunCompleted: async () => { notices++; } } as any, gate ? async (run) => { rustWrites++; return rustClient.createRun(run); } : undefined,
        gate ? async (project, run) => { finishWrites++; await rustClient.finishRun(project, run); } : undefined) as AppServices["runs"],
      uploadOrchestration: { createDiagnostics: () => ({}), importFromDirectory: async (input: { testRunId: number }) => {
        const row = await repo.findOneByOrFail({ id: input.testRunId }); ids.push(row.id);
        expect(row.projectId).toBe("project-a"); expect(row.status).toBe("running"); expect(row.name).toBe("synthetic import");
        if (failImport) throw new Error("synthetic import failed");
      } } as unknown as AppServices["uploadOrchestration"],
    } });
    const send = (gate: boolean, failImport = false) => app(gate, failImport).handle(new Request("http://localhost/api/v1/projects/project-a/imports/allure-jobs", {
      method: "POST", headers: { ...authHeaders, "Content-Type": "application/json" },
      body: JSON.stringify({ source: { kind: "directory_path", directoryPath: "." }, run: { runName: "synthetic import" } }),
    }));
    try {
      const bun = await send(false); const rust = await send(true);
      const left = await bun.json(); const right = await rust.json();
      if (bun.status !== 200 || rust.status !== 200) console.error("Synthetic import failure", left, right);
      expect(bun.status).toBe(200); expect(rust.status).toBe(200);
      const normalize = (v: any): any => Array.isArray(v) ? v.map(normalize) : v && typeof v === "object" ? Object.fromEntries(Object.entries(v).map(([k, x]) => [k, ["id", "uuid"].includes(k) ? "<generated>" : ["startTime", "endTime", "timestamp"].includes(k) ? "<time>" : normalize(x)])) : v;
      expect(normalize(left)).toEqual(normalize(right)); expect(ids).toHaveLength(2); expect(rustWrites).toBe(1);
      for (const id of ids) expect((await repo.findOneByOrFail({ id })).status).toBe("completed");
      expect(notices).toBe(2); const failed = await send(true, true); expect(failed.status).toBe(500);
      expect(ids).toHaveLength(3); expect((await repo.findOneByOrFail({ id: ids[2] })).status).toBe("failed");
      expect(rustWrites).toBe(2); expect(finishWrites).toBe(2); expect(notices).toBe(2);
    } finally { if (ids.length) await repo.delete(ids); await writer.destroy(); await rm(directory, { recursive: true, force: true }); }
  });

  it("finishes scoped runs with Bun/Rust HTTP and row parity", async () => {
    const writer = createDataSource(createTestConfig({ databaseUrl: writerDatabaseUrl! })); await writer.initialize();
    const repo = writer.getRepository(TestRun); const projects = { resolveProjectId: async (id?: string) => id ?? "default" };
    const ids: number[] = []; let bunSaves = 0; let rustWrites = 0; let notifications = 0;
    const save = repo.save.bind(repo); repo.save = (async (...args: any[]) => { bunSaves++; return save(...args as [any]); }) as typeof repo.save;
    const notificationsStub = { dispatchRunCompleted: async (run: TestRun) => { notifications++; expect((await repo.findOneByOrFail({ id: run.id })).status).toBe("completed"); } };
    const service = (gate: boolean, fail = false) => new RunsService(repo, writer.getRepository(TestResult), projects as any, notificationsStub as any, undefined,
      gate ? async (project, run) => { rustWrites++; if (fail) throw new Error("ambiguous write"); await rustClient.finishRun(project, run); } : undefined);
    const app = (gate: boolean, viewer = false, fail = false) => createTestApp({ services: {
      config: createTestConfig({ rustWritesEnabled: gate }), projects: projects as AppServices["projects"],
      projectAccess: { hasProjectAccess: async (_u, _p, roles) => !viewer && Boolean(roles?.includes("owner")) } as AppServices["projectAccess"],
      runs: service(gate, fail) as AppServices["runs"],
    } });
    const send = (gate: boolean, id: number, project = "project-a", viewer = false, fail = false) => app(gate, viewer, fail).handle(new Request(
      `http://localhost/api/v1/projects/${project}/runs/${id}/complete`, { method: "POST", headers: authHeaders },
    ));
    try {
      for (const projectId of ["project-a", "project-a", null]) {
        const row = await repo.save(repo.create({ name: "synthetic finish", status: "running", uuid: "synthetic", projectId: projectId as any, startTime: new Date("2026-12-17T10:00:00Z"), tags: [] })); ids.push(row.id);
      }
      const a = await send(false, ids[0]!); const b = await send(true, ids[1]!);
      expect(a.status).toBe(200); expect(b.status).toBe(200);
      const left = await a.json(); const right = await b.json();
      const normalize = (v: any): any => Array.isArray(v) ? v.map(normalize) : v && typeof v === "object" && !(v instanceof Date) ? Object.fromEntries(Object.entries(v).map(([k, x]) => [k, k === "id" ? "<id>" : ["endTime", "timestamp"].includes(k) ? "<time>" : normalize(x)])) : v instanceof Date ? "<time>" : v;
      expect(left.path).toBe(`/api/v1/projects/project-a/runs/${ids[0]}/complete`);
      expect(right.path).toBe(`/api/v1/projects/project-a/runs/${ids[1]}/complete`);
      left.path = left.path.replace(String(ids[0]), "<id>"); right.path = right.path.replace(String(ids[1]), "<id>");
      expect(normalize(left)).toEqual(normalize(right));
      const leftRow = await repo.findOneByOrFail({ id: ids[0] }); const rightRow = await repo.findOneByOrFail({ id: ids[1] });
      expect(left.data.endTime).toBe(leftRow.endTime.toISOString()); expect(right.data.endTime).toBe(rightRow.endTime.toISOString());
      expect(normalize(leftRow)).toEqual(normalize(rightRow));
      expect((await send(true, ids[1]!)).status).toBe(200); expect(notifications).toBe(3);
      expect((await send(true, ids[1]!, "project-b")).status).toBe(404);
      expect((await send(true, ids[1]!, "project-a", true)).status).toBe(403);
      expect((await send(true, ids[2]!, "default")).status).toBe(200);
      const before = bunSaves; const notices = notifications; expect((await send(true, ids[1]!, "project-a", false, true)).status).toBe(500);
      expect(bunSaves).toBe(before); expect(notifications).toBe(notices);
      await service(true).failTestRun(ids[1]!, "project-a"); expect((await repo.findOneByOrFail({ id: ids[1] })).status).toBe("failed"); expect(notifications).toBe(notices);
      expect(rustWrites).toBe(5);
    } finally { if (ids.length) await repo.delete(ids); await writer.destroy(); }
  });

  it("matches registry HTTP rows, filters, project scope and equal-time ordering", async () => {
    const registry = new TestCaseIdRegistryService(dataSource.getRepository(TestCaseIdRegistry), dataSource);
    const app = (useRust: boolean) => createTestApp({ services: createProjectScopedServices({
      testCaseIds: useRust ? { list: async () => { throw new Error("unexpected Bun fallback"); } } as unknown as AppServices["testCaseIds"] : registry,
      ...(useRust ? { rustRuns: rustClient } : {}),
    }, "project-a") });
    for (const suffix of ["", "?status=claimed", "?status=reserved"]) {
      const url = `http://localhost/api/v1/projects/project-a/test-case-ids${suffix}`;
      const bun = await (await app(false).handle(new Request(url, { headers: authHeaders }))).json();
      const rust = await (await app(true).handle(new Request(url, { headers: authHeaders }))).json();
      expect(normalizeVolatileFields(rust)).toEqual(normalizeVolatileFields(bun));
      if (suffix !== "?status=reserved") expect(rust.data.map((row: { id: string }) => row.id)).toEqual([
        "90000000-0000-4000-8000-000000000001", "90000000-0000-4000-8000-000000000002",
      ]);
    }
    expect(await rustClient.getTestCaseIds("project-b", "claimed")).toEqual([]);
  });

  it("matches rerun HTTP response with real PostgreSQL and enforces project scope", async () => {
    const id = "a0000000-0000-4000-8000-000000000001";
    const runs = new RerunsService({ findOne: async ({ where }: any) => (await dataSource.query('SELECT * FROM test_rerun_job WHERE id::text = $1', [where.id]))[0] ?? null } as any, {} as any, {} as any, {} as any, { resolveProjectId: async (projectId?: string) => projectId ?? "default" } as any);
    const app = (useRust: boolean) => createTestApp({ services: createProjectScopedServices({
      projects: { resolveProjectId: async (projectId: string) => projectId } as unknown as AppServices["projects"],
      reruns: useRust ? { getJob: async () => { throw new Error("unexpected Bun fallback"); } } as unknown as AppServices["reruns"] : runs, ...(useRust ? { rustRuns: rustClient } : {}),
    }, "project-a") });
    const url = `http://localhost/api/v1/projects/project-a/reruns/${id}`;
    const bun = await app(false).handle(new Request(url, { headers: authHeaders }));
    const rust = await app(true).handle(new Request(url, { headers: authHeaders }));
    expect(bun.status).toBe(200); expect(rust.status).toBe(200);
    const bunBody = await bun.json(); const rustBody = await rust.json();
    expect(normalizeVolatileFields(rustBody)).toEqual(normalizeVolatileFields(bunBody));
    expect(rustBody.data).not.toHaveProperty("requestedByUserId");
    expect(rustBody.data).not.toHaveProperty("metadata");
    expect(await rustClient.getRerunJob("project-b", id)).toBeUndefined();
    expect(await rustClient.getRerunJob("project-a", "missing")).toBeUndefined();
    const unavailable = { getRerunJob: async () => undefined } as unknown as AppServices["rustRuns"];
    const rollback = createTestApp({ services: createProjectScopedServices({
      projects: { resolveProjectId: async (projectId: string) => projectId } as unknown as AppServices["projects"],
      reruns: runs, rustRuns: unavailable,
    }, "project-a") });
    const fallback = await rollback.handle(new Request(url, { headers: authHeaders }));
    expect(fallback.status).toBe(200);
    expect(normalizeVolatileFields(await fallback.json())).toEqual(normalizeVolatileFields(bunBody));
    const missingUrl = "http://localhost/api/v1/projects/project-a/reruns/00000000-0000-4000-8000-000000000099";
    const missingBun = await app(false).handle(new Request(missingUrl, { headers: authHeaders }));
    const missingRust = await rollback.handle(new Request(missingUrl, { headers: authHeaders }));
    expect(missingBun.status).toBe(404);
    expect(missingRust.status).toBe(404);
    const missingRustBody = await missingRust.json(); const missingBunBody = await missingBun.json();
    expect(missingRustBody.error.code).toBe("RERUN_NOT_FOUND");
    missingRustBody.error.correlationId = "<generated>"; missingBunBody.error.correlationId = "<generated>";
    expect(normalizeVolatileFields(missingRustBody)).toEqual(normalizeVolatileFields(missingBunBody));
  });

  it("updates rerun status through Bun and Rust with the same responses and persisted rows", async () => {
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl,
      entities: [TestRerunJob, TestRerunJobItem], synchronize: false });
    await writer.initialize();
    try {
      const projects = { resolveProjectId: async (projectId?: string) => projectId ?? "default" };
      const bunService = new RerunsService(writer.getRepository(TestRerunJob), writer.getRepository(TestRerunJobItem),
        {} as any, {} as any, projects);
      let rustCalls = 0;
      let bunCalls = 0;
      const rust = { updateRerunStatus: (...args: Parameters<typeof rustClient.updateRerunStatus>) => {
        rustCalls++;
        return rustClient.updateRerunStatus(...args);
      } } as unknown as AppServices["rustRuns"];
      const app = (gate: boolean, mode: "owner" | "viewer" = "owner", rustRuns = rust) => createTestApp({
        services: {
          config: createTestConfig({ rustWritesEnabled: gate }),
          projects: projects as AppServices["projects"],
          projectAccess: { hasProjectAccess: async (_user, project, roles) =>
            project !== "private" && Boolean(roles?.includes(mode)) } as AppServices["projectAccess"],
          reruns: { updateJobStatus: (...args: Parameters<typeof bunService.updateJobStatus>) => {
            bunCalls++;
            if (gate) throw new Error("unexpected Bun fallback");
            return bunService.updateJobStatus(...args);
          } } as AppServices["reruns"],
          rustRuns,
        },
      });
      const bunApp = app(false);
      const rustApp = app(true);
      const id = (n: number) => `a1000000-0000-4000-8000-${String(n).padStart(12, "0")}`;
      const send = (server: ReturnType<typeof app>, job: string, body: object,
        project = "project-a", headers: Record<string, string> = authHeaders) => server.handle(new Request(
        `http://localhost/api/v1/projects/${project}/reruns/${job}/status`,
        { method: "POST", headers: { ...headers, "Content-Type": "application/json" }, body: JSON.stringify(body) },
      ));
      const snapshot = async (job: string) => ({
        job: await writer.getRepository(TestRerunJob).findOneByOrFail({ id: job }),
        items: await writer.getRepository(TestRerunJobItem).find({ where: { rerunJobId: job }, order: { selectorValue: "ASC" } }),
      });
      const volatile = new Set(["id", "jobId", "rerunJobId", "timestamp", "correlationId", "startedAt", "completedAt", "updatedAt", "path"]);
      const comparable = (value: unknown): unknown => {
        if (Array.isArray(value)) return value.map(comparable);
        if (!value || typeof value !== "object" || value instanceof Date) return value;
        return Object.fromEntries(Object.entries(value).map(([key, child]) => [key,
          volatile.has(key) && child != null ? "<variable>" : comparable(child)]));
      };

      const begin = Date.now();
      let originalStart: string | undefined;
      for (const update of [
        { status: "running", meta: { attempt: 1 }, message: "running" },
        { status: "running", meta: ["first", { nested: true }] },
        { status: "completed", childRunId: 8, message: "" },
        { status: "completed", message: "terminal note", meta: { attempt: 2 } },
      ]) {
        const [bun, rust] = await Promise.all([send(bunApp, id(1), update), send(rustApp, id(2), update)]);
        const bunBody = await bun.json();
        const rustBody = await rust.json();
        expect([bun.status, bunBody.error?.code, bunBody.error?.message]).toEqual([200, undefined, undefined]);
        expect([rust.status, rustBody.error?.code, rustBody.error?.message]).toEqual([200, undefined, undefined]);
        expect(rust.headers.get("content-type")).toBe(bun.headers.get("content-type"));
        expect(comparable(rustBody)).toEqual(comparable(bunBody));
        if (originalStart === undefined) originalStart = rustBody.data.startedAt;
        expect(rustBody.data.startedAt).toBe(originalStart);
        const bunState = await snapshot(id(1));
        const rustState = await snapshot(id(2));
        expect(comparable(rustState)).toEqual(comparable(bunState));
        for (const [body, state] of [[bunBody, bunState], [rustBody, rustState]] as const) {
          for (const field of ["startedAt", "completedAt", "updatedAt"] as const) {
            const stored = state.job[field];
            if (!stored) { expect(body.data[field]).toBeUndefined(); continue; }
            expect(body.data[field]).toBe(stored.toISOString());
            expect(stored.getTime()).toBeGreaterThanOrEqual(begin - 1000);
            expect(stored.getTime()).toBeLessThanOrEqual(Date.now() + 1000);
          }
        }
      }
      const done = await snapshot(id(2));
      expect(done.job).toMatchObject({ childRunId: 8, message: "terminal note",
        metadata: { private: true, attempt: 2, "0": "first", "1": { nested: true } } });
      expect(done.items.map(({ status, message }) => [status, message])).toEqual(
        Array(3).fill(["completed", "initial item message"]));
      expect([bunCalls, rustCalls]).toEqual([4, 4]);

      const bad = { status: "running" };
      for (const [bunJob, rustJob, project, code] of [
        [id(1), id(2), "project-a", "RERUN_INVALID_TRANSITION"],
        [id(9), id(9), "project-a", "RERUN_NOT_FOUND"],
        [id(1), id(1), "project-b", "RERUN_NOT_FOUND"],
      ]) {
        const bun = await send(bunApp, bunJob, bad, project);
        const rust = await send(rustApp, rustJob, bad, project);
        const bunBody = await bun.json();
        const rustBody = await rust.json();
        expect(rust.status).toBe(code === "RERUN_NOT_FOUND" ? 404 : 400);
        expect(rust.status).toBe(bun.status);
        expect(rustBody.error.code).toBe(code);
        expect(comparable(rustBody)).toEqual(comparable(bunBody));
      }
      const previousCalls = [bunCalls, rustCalls];
      const protectedCases = [
        [await send(rustApp, id(2), bad, "private"), 403],
        [await send(app(true, "viewer"), id(2), bad), 403],
        [await send(rustApp, id(2), bad, "project-a", {}), 401],
        [await send(rustApp, id(2), { status: "invalid" }), 400],
      ] as const;
      for (const [response, status] of protectedCases) expect(response.status).toBe(status);
      expect([bunCalls, rustCalls]).toEqual(previousCalls);

      const failureBody = { status: "failed", message: "synthetic parent save failure" };
      const [bunFailure, rustFailure] = await Promise.all([send(bunApp, id(3), failureBody), send(rustApp, id(4), failureBody)]);
      expect([bunFailure.status, rustFailure.status]).toEqual([500, 500]);
      expect((await rustFailure.json()).error.code).toBe("INTERNAL_ERROR");
      const bunFailureState = await snapshot(id(3));
      const rustFailureState = await snapshot(id(4));
      expect(comparable(rustFailureState)).toEqual(comparable(bunFailureState));
      expect(rustFailureState.job).toMatchObject({ status: "queued", message: null, completedAt: null });
      expect(rustFailureState.items.map(({ status, message }) => [status, message])).toEqual([
        ["completed", "initial item message"], ["failed", failureBody.message], ["failed", failureBody.message],
      ]);
      for (const item of rustFailureState.items.filter(({ status }) => status === "failed")) {
        expect(item.updatedAt.getTime()).toBeGreaterThanOrEqual(begin - 1000);
      }
      expect(bunCalls).toBe(previousCalls[0] + 1);

      const disconnected = new RustRunsReaderClient(rustRunsUrl!, rustToken!, async () => {
        rustCalls++;
        throw new Error("synthetic connection loss after dispatch");
      });
      const callsBeforeDisconnect = [bunCalls, rustCalls];
      const disconnectedResponse = await send(app(true, "owner", disconnected), id(2), { status: "completed" });
      expect(disconnectedResponse.status).toBe(500);
      expect([bunCalls, rustCalls]).toEqual([callsBeforeDisconnect[0], callsBeforeDisconnect[1] + 1]);

      for (const [server, job] of [[bunApp, id(5)], [rustApp, id(6)]] as const) {
        const results = await Promise.all(Array.from({ length: 3 }, () => send(server, job, { status: "failed" })));
        expect(results.map(({ status }) => status)).toEqual([200, 200, 200]);
        const concurrent = await snapshot(job);
        expect(concurrent.job.status).toBe("failed");
        expect(concurrent.items.map(({ status }) => status)).toEqual(["completed", "failed", "failed"]);
      }

      for (const [server, job] of [[bunApp, id(7)], [rustApp, id(8)]] as const) {
        const [first, second] = await Promise.all([
          send(server, job, { status: "running" }), send(server, job, { status: "running" }),
        ]);
        expect([first.status, second.status]).toEqual([200, 200]);
        const firstStarted = (await first.json()).data.startedAt;
        const secondStarted = (await second.json()).data.startedAt;
        const running = await snapshot(job);
        expect(running.job.status).toBe("running");
        expect([firstStarted, secondStarted]).toContain(running.job.startedAt?.toISOString());
        expect(running.job.completedAt).toBeNull();
        expect(running.items.map(({ status }) => status)).toEqual(["completed", "queued", "running"]);
      }
    } finally { await writer.destroy(); }
  });

  it("cancels reruns with Bun and Rust parity, project checks and transactional rollback", async () => {
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl,
      entities: [TestRerunJob, TestRerunJobItem], synchronize: false });
    await writer.initialize();
    try {
      const id = (n: number) => `a1000000-0000-4000-8000-${String(n).padStart(12, "0")}`;
      const now = new Date();
      for (const [n, status] of [[9, "queued"], [10, "queued"], [11, "completed"], [12, "queued"], [13, "queued"]] as const) {
        await writer.query(`INSERT INTO test_rerun_job (
          id, "parentRunId", "childRunId", "projectId", "requestedByUserId", status, framework,
          "executionMode", "selectionMode", "executionProfileId", "triggerMode", selectors, metadata,
          message, "startedAt", "completedAt", "createdAt", "updatedAt")
          VALUES ($1::uuid, 7, NULL, 'project-a', 'seed-user', $2, 'playwright', 'agent', 'single',
            NULL, 'tests_only', '[]'::json, '{"private":true}'::json, NULL, NULL, NULL, $3, $3)`,
        [id(n), status, now]);
      }
      await writer.query(`INSERT INTO test_rerun_job_item
        SELECT uuid_generate_v4(), job.id, 'testName', sample.status, NULL, sample.status,
          'initial item message', job."createdAt", job."updatedAt"
        FROM test_rerun_job job CROSS JOIN (VALUES ('queued'), ('running'), ('completed')) sample(status)
        WHERE job.id IN ($1::uuid, $2::uuid, $3::uuid, $4::uuid)`, [id(9), id(10), id(12), id(13)]);

      const projects = { resolveProjectId: async (projectId?: string) => projectId ?? "default" };
      const bunService = new RerunsService(writer.getRepository(TestRerunJob), writer.getRepository(TestRerunJobItem),
        {} as any, {} as any, projects);
      let rustCalls = 0;
      let bunCalls = 0;
      const rustRunsService = { cancelRerunJob: (...args: Parameters<typeof rustClient.cancelRerunJob>) => {
        rustCalls++;
        return rustClient.cancelRerunJob(...args);
      } } as unknown as AppServices["rustRuns"];
      const makeApp = (gate: boolean, mode: "owner" | "viewer" = "owner", user = defaultAuthUser) => createTestApp({
        auth: { verify: async () => user },
        services: {
          config: createTestConfig({ rustWritesEnabled: gate }),
          projects: projects as AppServices["projects"],
          projectAccess: { hasProjectAccess: async (_user, project, roles) =>
            project !== "private" && Boolean(roles?.includes(mode)) } as AppServices["projectAccess"],
          reruns: { cancelJob: (...args: Parameters<typeof bunService.cancelJob>) => {
            bunCalls++;
            if (gate) throw new Error("unexpected Bun fallback");
            return bunService.cancelJob(...args);
          } } as AppServices["reruns"],
          rustRuns: rustRunsService,
        },
      });
      const bunApp = makeApp(false);
      const rustApp = makeApp(true);
      const send = (server: ReturnType<typeof makeApp>, job: string, project = "project-a",
        headers: Record<string, string> = authHeaders) => server.handle(new Request(
        `http://localhost/api/v1/projects/${project}/reruns/${job}/cancel`, { method: "POST", headers },
      ));
      const snapshot = async (job: string) => ({
        job: await writer.getRepository(TestRerunJob).findOneByOrFail({ id: job }),
        items: await writer.getRepository(TestRerunJobItem).find({ where: { rerunJobId: job }, order: { selectorValue: "ASC" } }),
      });
      const volatile = new Set(["id", "jobId", "rerunJobId", "timestamp", "correlationId", "startedAt", "completedAt", "updatedAt", "path"]);
      const comparable = (value: unknown): unknown => {
        if (Array.isArray(value)) return value.map(comparable);
        if (!value || typeof value !== "object" || value instanceof Date) return value;
        return Object.fromEntries(Object.entries(value).map(([key, child]) => [key,
          volatile.has(key) && child != null ? "<variable>" : comparable(child)]));
      };

      const [bun, rust] = await Promise.all([send(bunApp, id(9)), send(rustApp, id(10))]);
      expect([bun.status, rust.status]).toEqual([200, 200]);
      const bunBody = await bun.json();
      const rustBody = await rust.json();
      expect(comparable(rustBody)).toEqual(comparable(bunBody));
      expect(rustBody.data.message).toBe("Canceled by 1");
      const bunState = await snapshot(id(9));
      const rustState = await snapshot(id(10));
      expect(comparable(rustState)).toEqual(comparable(bunState));
      expect(rustState.job.status).toBe("canceled");
      expect(rustState.items.map(({ selectorValue, status, message }) => [selectorValue, status, message])).toEqual([
        ["completed", "completed", "initial item message"],
        ["queued", "canceled", "Canceled by 1"],
        ["running", "canceled", "Canceled by 1"],
      ]);

      const [bunAgain, rustAgain] = await Promise.all([send(bunApp, id(9)), send(rustApp, id(10))]);
      expect(comparable(await rustAgain.json())).toEqual(comparable(await bunAgain.json()));
      const [bunInvalid, rustInvalid] = await Promise.all([send(bunApp, id(11)), send(rustApp, id(11))]);
      expect([bunInvalid.status, rustInvalid.status]).toEqual([400, 400]);
      expect(comparable(await rustInvalid.json())).toEqual(comparable(await bunInvalid.json()));
      const [bunForeign, rustForeign] = await Promise.all([send(bunApp, id(9), "project-b"), send(rustApp, id(10), "project-b")]);
      expect([bunForeign.status, rustForeign.status]).toEqual([404, 404]);
      expect(comparable(await rustForeign.json())).toEqual(comparable(await bunForeign.json()));

      const previousRustCalls = rustCalls;
      expect((await send(makeApp(true, "viewer"), id(10))).status).toBe(403);
      expect((await send(rustApp, id(10), "project-a", {})).status).toBe(401);
      expect(rustCalls).toBe(previousRustCalls);

      const failureUser = { ...defaultAuthUser, sub: "synthetic item failure" };
      const bunFailureApp = makeApp(false, "owner", failureUser);
      const rustFailureApp = makeApp(true, "owner", failureUser);
      const [bunFailure, rustFailure] = await Promise.all([send(bunFailureApp, id(12)), send(rustFailureApp, id(13))]);
      expect([bunFailure.status, rustFailure.status]).toEqual([500, 500]);
      const bunError = await bunFailure.json();
      const rustError = await rustFailure.json();
      expect(bunError.error.code).toBe("INTERNAL_ERROR");
      expect(rustError.error).toMatchObject({
        code: "INTERNAL_ERROR",
        message: "Rust rerun cancellation failed after dispatch",
      });
      // Compare the public envelope while allowing Rust to redact the database error text.
      expect(comparable(rustError)).toEqual(comparable({
        ...bunError, error: { ...bunError.error, message: rustError.error.message },
      }));
      const bunFailureState = await snapshot(id(12));
      const failureState = await snapshot(id(13));
      expect(comparable(failureState)).toEqual(comparable(bunFailureState));
      expect(failureState.job.status).toBe("queued");
      expect(failureState.job.message).toBeNull();
      expect(failureState.items.map(({ selectorValue, status, message }) => [selectorValue, status, message])).toEqual([
        ["completed", "completed", "initial item message"],
        ["queued", "queued", "initial item message"],
        ["running", "running", "initial item message"],
      ]);
      expect([bunCalls, rustCalls]).toEqual([5, 5]);
    } finally { await writer.destroy(); }
  });

  it("reserves distinct IDs concurrently and skips occupied IDs through the Rust writer", async () => {
    const rows = await Promise.all(Array.from({ length: 8 }, (_, index) => rustClient.reserveTestCaseId("project-a", ` identity-${index} `, " name ", "synthetic-user")));
    expect(new Set(rows.map((row) => row.testCaseId)).size).toBe(8);
    expect(rows.map((row) => Number(row.testCaseId)).sort((a, b) => a - b)).toEqual([3, 4, 5, 6, 7, 8, 9, 10]);
    expect(rows.every((row) => row.reservedBy === "synthetic-user" && row.status === "reserved" && row.testName === "name" && row.testIdentity.startsWith("identity-"))).toBe(true);
    expect(rows.every((row) => row.projectId === "project-a" && row.claimedAt === null && row.conflictCount === 0)).toBe(true);
  });

  it("observes claims and retains conflicts with concurrent first claims", async () => {
    expect(await rustClient.observeTestCaseId("project-a", "77", " owner ", " name ")).toEqual({ status: "claimed", ownerIdentity: "owner" });
    expect(await rustClient.observeTestCaseId("project-a", "77", "owner")).toEqual({ status: "claimed", ownerIdentity: "owner" });
    expect(await rustClient.observeTestCaseId("project-a", "77", "other")).toEqual({ status: "conflict", ownerIdentity: "owner" });
    expect(await rustClient.observeTestCaseId("project-a", "77", "owner")).toEqual({ status: "claimed", ownerIdentity: "owner" });
    const rows = await rustClient.getTestCaseIds("project-a", "conflicted");
    expect(rows?.find((row) => row.testCaseId === "77")).toMatchObject({ testIdentity: "owner", testName: "name", conflictCount: 1, lastConflictingIdentity: "other", status: "conflicted" });
    const concurrent = await Promise.all([rustClient.observeTestCaseId("project-a", "78", "first"), rustClient.observeTestCaseId("project-a", "78", "second")]);
    expect(concurrent.map((result) => result.status).sort()).toEqual(["claimed", "conflict"]);
    expect(concurrent[0].ownerIdentity).toBe(concurrent[1].ownerIdentity);
  });

  it("matches Bun observations and persisted rows across claim and conflict transitions", async () => {
    const writer = new DataSource({ type: "postgres", url: process.env.VERIQORN_RUST_RESULTS_TEST_WRITER_URL, entities: [TestCaseIdRegistry], synchronize: false });
    await writer.initialize();
    try {
      const registry = new TestCaseIdRegistryService(writer.getRepository(TestCaseIdRegistry), writer);
      const normalize = (row: TestCaseIdRegistry) => {
        const copy = { ...row } as Record<string, unknown>;
        for (const key of ["id", "projectId", "claimedAt", "lastSeenAt", "lastConflictAt", "createdAt", "updatedAt"]) if (copy[key] !== null) copy[key] = "<generated>";
        return copy;
      };
      for (const [identity, name] of [[" owner ", " initial "], ["owner", " updated "], ["owner", "   "], ["other", "   "], ["owner", undefined]] as const) {
        const bun = await registry.observe("observe-bun", "123", identity, name);
        const rust = await rustClient.observeTestCaseId("observe-rust", "123", identity, name);
        expect(rust).toEqual(bun);
        const bunRow = await writer.getRepository(TestCaseIdRegistry).findOneByOrFail({ projectId: "observe-bun", testCaseId: "123" });
        const rustRow = await writer.getRepository(TestCaseIdRegistry).findOneByOrFail({ projectId: "observe-rust", testCaseId: "123" });
        expect(normalize(rustRow)).toEqual(normalize(bunRow));
      }
    } finally { await writer.destroy(); }
  });

  it("counts every competing identity for concurrent Bun and Rust observations", async () => {
    const writer = new DataSource({ type: "postgres", url: process.env.VERIQORN_RUST_RESULTS_TEST_WRITER_URL, entities: [TestCaseIdRegistry], synchronize: false });
    await writer.initialize();
    try {
      const bun = new TestCaseIdRegistryService(writer.getRepository(TestCaseIdRegistry), writer);
      for (const mode of ["bun", "rust"] as const) {
        const project = `concurrent-${mode}`;
        const observe = (identity: string) => mode === "bun" ? bun.observe(project, "99", identity) : rustClient.observeTestCaseId(project, "99", identity);
        const first = await Promise.all([observe("first"), observe("second")]);
        expect(first.map((item) => item.status).sort()).toEqual(["claimed", "conflict"]);
        const owner = first[0].ownerIdentity;
        expect(first.every((item) => item.ownerIdentity === owner)).toBe(true);
        const conflicts = await Promise.all(Array.from({ length: 12 }, (_, index) => observe(`competitor-${index}`)));
        expect(conflicts.every((item) => item.status === "conflict" && item.ownerIdentity === owner)).toBe(true);
        const row = await writer.getRepository(TestCaseIdRegistry).findOneByOrFail({ projectId: project, testCaseId: "99" });
        expect(row).toMatchObject({ testIdentity: owner, status: "conflicted", conflictCount: 13 });
      }
    } finally { await writer.destroy(); }
  });

  it("keeps the registry observation when the later Allure result save fails", async () => {
    const writer = new DataSource({ type: "postgres", url: process.env.VERIQORN_RUST_RESULTS_TEST_WRITER_URL, entities: [TestCaseIdRegistry], synchronize: false });
    const directory = await mkdtemp(join(tmpdir(), "veriqorn-observe-test-"));
    await writer.initialize();
    try {
      await writeFile(join(directory, "sample-result.json"), JSON.stringify({ uuid: "synthetic", name: "synthetic test", testCaseId: "988", status: "passed", start: 1733000000000, stop: 1733000001000 }));
      const registry = new TestCaseIdRegistryService(writer.getRepository(TestCaseIdRegistry), writer);
      for (const mode of ["bun", "rust"] as const) {
        const observer = mode === "bun" ? registry : { observe: rustClient.observeTestCaseId.bind(rustClient) } as unknown as TestCaseIdRegistryService;
        const importer = new AllureImportService(
          { create: (value: unknown) => value, save: async () => { throw new Error("synthetic result save failure"); } } as any,
          {} as any, {} as any, { findOne: async () => ({ id: 77, projectId: `save-failure-${mode}` }) } as any,
          { query: async () => [] } as any, undefined, observer,
        );
        await expect(importer.importFromDirectory(directory, 77)).rejects.toThrow("synthetic result save failure");
        const row = await writer.getRepository(TestCaseIdRegistry).findOneBy({ projectId: `save-failure-${mode}`, testCaseId: "988" });
        expect(row).toMatchObject({ status: "claimed", conflictCount: 0, testName: "synthetic test" });
      }
    } finally { await writer.destroy(); await rm(directory, { recursive: true, force: true }); }
  });

  it("returns equivalent public reservation envelopes through Bun and Rust", async () => {
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl, entities: [TestCaseIdRegistry], synchronize: false });
    await writer.initialize();
    try {
      const registry = new TestCaseIdRegistryService(writer.getRepository(TestCaseIdRegistry), writer);
      const makeApp = (useRust: boolean) => createTestApp({ services: createProjectScopedServices({
        config: createTestConfig({ rustWritesEnabled: useRust }),
        testCaseIds: registry,
        ...(useRust ? { rustRuns: rustClient } : {}),
      }, "project-a") });
      const request = () => new Request("http://localhost/api/v1/projects/project-a/test-case-ids/reservations", { method: "POST", headers: { ...authHeaders, "Content-Type": "application/json" }, body: JSON.stringify({ testIdentity: " parity identity ", testName: " parity name " }) });
      const bun = await makeApp(false).handle(request());
      const rust = await makeApp(true).handle(request());
      expect(bun.status).toBe(200); expect(rust.status).toBe(200);
      expect(rust.headers.get("content-type")).toBe(bun.headers.get("content-type"));
      const normalize = (value: any) => { const copy = structuredClone(value); for (const key of ["id", "testCaseId", "claimedAt", "lastSeenAt", "lastConflictAt", "createdAt", "updatedAt"]) if (copy.data[key] !== null) copy.data[key] = "<generated>"; copy.timestamp = "<time>"; return copy; };
      const bunBody = await bun.json(); const rustBody = await rust.json();
      for (const field of ["lastSeenAt", "createdAt", "updatedAt"]) {
        expect(new Date(rustBody.data[field]).toISOString()).toBe(rustBody.data[field]);
        expect(new Date(bunBody.data[field]).toISOString()).toBe(bunBody.data[field]);
      }
      expect(normalize(rustBody)).toEqual(normalize(bunBody));
      expect(rustBody.data).toMatchObject({ projectId: "project-a", testIdentity: "parity identity", testName: "parity name", reservedBy: defaultAuthUser.sub, status: "reserved", conflictCount: 0, claimedAt: null, lastConflictAt: null, lastConflictingName: null, lastConflictingIdentity: null });
    } finally { await writer.destroy(); }
  });

  afterAll(async () => {
    try {
      if (migrationDataSource?.isInitialized && indexJobMigrationsCommitted) {
        const migrationRunner = migrationDataSource.createQueryRunner();
        try {
          await migrationRunner.connect();
          await indexJobTerminalMigration.down(migrationRunner);
          await indexJobQueueMigration.down(migrationRunner);
          await indexJobShadowMigration.down(migrationRunner);
        } finally {
          await migrationRunner.release();
        }
      }
    } finally {
      if (migrationDataSource?.isInitialized) await migrationDataSource.destroy();
      if (dataSource?.isInitialized) await dataSource.destroy();
    }
  });

  it("publishes AI catalog pairs atomically with project isolation and rollback on the second write", async () => {
    const service = new SimpleSettingsService(migrationDataSource!.getRepository(Settings));
    const projectA = `pair-a-${crypto.randomUUID()}`;
    const projectB = `pair-b-${crypto.randomUUID()}`;
    try {
      await expect(service.setAiIndexCatalogPair("é".repeat(33), "summary", "full")).rejects.toThrow("Invalid project ID");
      await service.setAiIndexCatalogPair(projectA, "old-summary", "old-full");
      await service.setAiIndexCatalogPair(projectB, "other-summary", "other-full");
      expect(await service.get("aiAnalysisIndexCatalog", projectA)).toBe("old-summary");
      expect(await service.get("aiAnalysisIndexCatalogFull", projectA)).toBe("old-full");
      expect(await service.get("aiAnalysisIndexCatalog", projectB)).toBe("other-summary");
      expect(await service.get("aiAnalysisIndexCatalogFull", projectB)).toBe("other-full");

      const repository = migrationDataSource!.getRepository(Settings);
      const transaction = repository.manager.transaction.bind(repository.manager);
      const originalTransaction = repository.manager.transaction;
      let settingsWrites = 0;
      repository.manager.transaction = ((run: (manager: typeof repository.manager) => Promise<unknown>) => transaction(async (manager) => {
        const query = manager.query.bind(manager);
        manager.query = ((sql: string, parameters?: unknown[]) => {
          if (sql.startsWith("INSERT INTO settings") && ++settingsWrites === 2) {
            throw new Error("injected failure before second catalog write");
          }
          return query(sql, parameters);
        }) as typeof manager.query;
        return run(manager);
      })) as typeof repository.manager.transaction;
      try {
        await expect(service.setAiIndexCatalogPair(projectA, "new-summary", "new-full"))
          .rejects.toThrow("injected failure before second catalog write");
      } finally {
        repository.manager.transaction = originalTransaction;
      }
      expect(settingsWrites).toBe(2);
      expect(await service.get("aiAnalysisIndexCatalog", projectA)).toBe("old-summary");
      expect(await service.get("aiAnalysisIndexCatalogFull", projectA)).toBe("old-full");
      expect(await service.get("aiAnalysisIndexCatalog", projectB)).toBe("other-summary");
      expect(await service.get("aiAnalysisIndexCatalogFull", projectB)).toBe("other-full");
    } finally {
      await service.delete("aiAnalysisIndexCatalog", projectA);
      await service.delete("aiAnalysisIndexCatalogFull", projectA);
      await service.delete("aiAnalysisIndexCatalog", projectB);
      await service.delete("aiAnalysisIndexCatalogFull", projectB);
    }
  });

  it("serializes same-project pair writers and exposes only complete committed pairs", async () => {
    const writerA = new SimpleSettingsService(migrationDataSource!.getRepository(Settings));
    const writerB = new SimpleSettingsService(migrationDataSource!.getRepository(Settings));
    const projectId = `pair-concurrent-${crypto.randomUUID()}`;
    try {
      await writerA.setAiIndexCatalogPair(projectId, JSON.stringify({ generation: -1 }), JSON.stringify({ generation: -1 }));
      const pairs = Array.from({ length: 8 }, (_, index) => ({
        summary: JSON.stringify({ generation: index, value: `summary-${index}` }),
        full: JSON.stringify({ generation: index, value: `full-${index}` }),
      }));
      const observed: number[] = [];
      await Promise.all([
        ...pairs.map((pair, index) =>
          (index % 2 ? writerA : writerB).setAiIndexCatalogPair(projectId, pair.summary, pair.full)),
        (async () => {
          for (let sample = 0; sample < 24; sample += 1) {
            const rows = await migrationDataSource!.query(
              "SELECT summary.value AS summary, full_catalog.value AS full FROM public.settings summary JOIN public.settings full_catalog ON full_catalog.key = $2 WHERE summary.key = $1",
              [`aiAnalysisIndexCatalog:${projectId}`, `aiAnalysisIndexCatalogFull:${projectId}`],
            ) as Array<{ summary: string; full: string }>;
            expect(rows).toHaveLength(1);
            expect(JSON.parse(rows[0]!.summary).generation).toBe(JSON.parse(rows[0]!.full).generation);
            observed.push(JSON.parse(rows[0]!.summary).generation);
            await Bun.sleep(2);
          }
        })(),
      ]);
      const summaryRaw = await writerA.get("aiAnalysisIndexCatalog", projectId);
      const fullRaw = await writerB.get("aiAnalysisIndexCatalogFull", projectId);
      expect(summaryRaw).not.toBeNull();
      expect(fullRaw).not.toBeNull();
      expect(JSON.parse(summaryRaw!).generation).toBe(JSON.parse(fullRaw!).generation);
      expect(observed.length).toBe(24);
    } finally {
      await writerA.delete("aiAnalysisIndexCatalog", projectId);
      await writerA.delete("aiAnalysisIndexCatalogFull", projectId);
    }
  });

  it("serializes scoped legacy Core setting operations against pair publication without locking unrelated keys", async () => {
    const repository = migrationDataSource!.getRepository(Settings);
    const service = new SimpleSettingsService(repository, true);
    const defaultOffService = new SimpleSettingsService(repository);
    const projectId = `pair-legacy-lock-${crypto.randomUUID()}`;
    const lockName = `veriqorn/ai-index-catalog-pair:${projectId}`;
    let runner: ReturnType<DataSource["createQueryRunner"]> | undefined;
    const acquire = async () => {
      runner = migrationDataSource!.createQueryRunner();
      await runner.connect();
      await runner.startTransaction();
      await runner.query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))", [lockName]);
    };
    const release = async () => {
      if (!runner) return;
      if (runner.isTransactionActive) await runner.commitTransaction();
      await runner.release();
      runner = undefined;
    };
    const blockedUntilUnlock = async (operation: () => Promise<unknown>) => {
      await acquire();
      let completed = false;
      const pending = operation().then(() => { completed = true; });
      try {
        await Bun.sleep(20);
        expect(completed).toBe(false);
      } finally {
        await release();
      }
      await pending;
      expect(completed).toBe(true);
    };
    try {
      await acquire();
      let defaultOffCompleted = false;
      const defaultOffWrite = defaultOffService.set("aiAnalysisIndexCatalog", "default-off", projectId)
        .then(() => { defaultOffCompleted = true; });
      try {
        await Bun.sleep(20);
        expect(defaultOffCompleted).toBe(true);
      } finally {
        await release();
      }
      await defaultOffWrite;

      await blockedUntilUnlock(() => service.set("aiAnalysisIndexCatalog", "legacy-summary", projectId));
      await blockedUntilUnlock(() => service.setIfAbsent("aiAnalysisIndexCatalogFull", "legacy-full", projectId));
      await blockedUntilUnlock(() => service.delete("aiAnalysisIndexCatalogFull", projectId));

      await acquire();
      let scopedCompleted = false;
      const scoped = service.set("aiAnalysisIndexCatalog", "scoped", projectId).then(() => { scopedCompleted = true; });
      try {
        await service.set("aiAnalysisIndexCatalog", "global-legacy");
        await service.set("unrelatedSetting", "unrelated", projectId);
        await service.set("aiAnalysisIndexCatalog", "malformed-project", "bad:project");
        expect(scopedCompleted).toBe(false);
      } finally {
        await release();
      }
      await scoped;
      expect(await service.get("aiAnalysisIndexCatalog", projectId)).toBe("scoped");
      expect(await service.get("aiAnalysisIndexCatalog")).toBe("global-legacy");
      expect(await service.get("unrelatedSetting", projectId)).toBe("unrelated");
      expect(await service.get("aiAnalysisIndexCatalog", "bad:project")).toBe("malformed-project");
    } finally {
      if (runner && !runner.isReleased) {
        if (runner.isTransactionActive) await runner.rollbackTransaction();
        await runner.release();
        runner = undefined;
      }
      await service.delete("aiAnalysisIndexCatalog", projectId);
      await service.delete("aiAnalysisIndexCatalogFull", projectId);
      await service.delete("unrelatedSetting", projectId);
      await service.delete("aiAnalysisIndexCatalog", "bad:project");
      await service.delete("aiAnalysisIndexCatalog");
    }
  });

  it("compares complete public Bun and Rust HTTP responses and isolates projects", async () => {
    const createApp = (useRust: boolean, rustResultsEnabled = useRust) => createTestApp({
      config: createTestConfig({ rustRunResultsEnabled: rustResultsEnabled }),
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

    const bunResponse = await createApp(false).handle(
      new Request("http://localhost/api/v1/projects/project-a/runs/7/results", { headers: authHeaders }),
    );
    const { rustResponse, rollbackResponse } = await (async () => {
      let rustSnapshotCalls = 0;
      const originalGetResultsSnapshot = rustClient.getResultsSnapshot.bind(rustClient);
      rustClient.getResultsSnapshot = async (...args) => {
        rustSnapshotCalls += 1;
        return originalGetResultsSnapshot(...args);
      };
      try {
        const rustResponse = await createApp(true).handle(
          new Request("http://localhost/api/v1/projects/project-a/runs/7/results", { headers: authHeaders }),
        );
        expect(rustSnapshotCalls).toBe(1);
        const rollbackResponse = await createApp(true, false).handle(
          new Request("http://localhost/api/v1/projects/project-a/runs/7/results", { headers: authHeaders }),
        );
        expect(rustSnapshotCalls).toBe(1);
        return { rustResponse, rollbackResponse };
      } finally {
        rustClient.getResultsSnapshot = originalGetResultsSnapshot;
      }
    })();
    const bunPayload = await bunResponse.json();
    const rustPayload = await rustResponse.json();
    const rollbackPayload = await rollbackResponse.json();

    expect(bunResponse.status).toBe(200);
    expect(rustResponse.status).toBe(200);
    expect(rollbackResponse.status).toBe(200);
    expect(normalizeVolatileFields(rustPayload)).toEqual(normalizeVolatileFields(bunPayload));
    expect(normalizeVolatileFields(rollbackPayload)).toEqual(normalizeVolatileFields(bunPayload));

    const result = rustPayload.data.items[0];
    expect(result.labels).toEqual([{ name: "ALLURE_ID", value: "42" }]);
    const currentResultId = "10000000-0000-4000-8000-000000000007";
    const previousResultId = "10000000-0000-4000-8000-000000000006";
    expect(result.history.map((item: { id: string }) => item.id)).toEqual([currentResultId, previousResultId]);
    expect(result.history.every((item: Record<string, unknown>) => !("ordinal" in item))).toBe(true);
    expect(result.retries.map((item: { id: string }) => item.id)).toEqual([previousResultId]);
    expect(result.diagnostics).toMatchObject({
      failedStepName: "confirm",
      message: "synthetic timeout",
      stackTrace: "synthetic stack",
    });
    expect(result.totalAttachments).toBe(2);
    expect(result.steps[0].attachments[0].id).toBe("40000000-0000-4000-8000-000000000031");

    const traceAttachment = result.steps[0].childSteps[0].attachments[0];
    expect(traceAttachment.isTrace).toBe(true);
    const traceToken = decodeURIComponent(new URL(traceAttachment.traceAssetUrl).pathname.split("/").pop() ?? "");
    expect(parseTraceToken(createTestConfig(), traceToken)).toMatchObject({
      runId: 7,
      attachmentId: "40000000-0000-4000-8000-000000000032",
      projectId: "project-a",
      userId: defaultAuthUser.sub,
    });

    expect(await rustClient.getResultsSnapshot("project-b", 7)).toBeUndefined();
    expect(await rustClient.getResultsSnapshot("project-a", 8)).toBeUndefined();
  });

  it("archives only the selected project through Rust, enforces the actor, and rolls back to Bun", async () => {
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl,
      entities: [ProjectEntity, ProjectMembership, User], synchronize: false });
    await writer.initialize();
    const suffix = `${Date.now()}-${Math.random().toString(16).slice(2)}`;
    const bunProjectId = `archive-bun-${suffix}`;
    const rustProjectId = `archive-rust-${suffix}`;
    const untouchedProjectId = `archive-untouched-${suffix}`;
    const rollbackProjectId = `archive-rollback-${suffix}`;
    const projectIds = [bunProjectId, rustProjectId, untouchedProjectId, rollbackProjectId];
    const projects = new ProjectsService(writer.getRepository(ProjectEntity), writer);
    try {
      for (const id of projectIds) {
        await writer.query(
          `INSERT INTO public.project (id, key, name, description, "isDefault", "isArchived")
           VALUES ($1, $2, $3, $4, FALSE, FALSE)`,
          [id, `${id}-key`, "Synthetic archive project", "synthetic lifecycle data"],
        );
      }
      const makeApp = (useRust: boolean, enabled: boolean, actor = defaultAuthUser) => createTestApp({
        config: createTestConfig({ rustWritesEnabled: true, rustProjectArchiveWritesEnabled: enabled }),
        auth: { verify: async () => actor },
        services: createProjectScopedServices({
          projects: projects as AppServices["projects"],
          projectAccess: { hasProjectAccess: async () => true } as unknown as AppServices["projectAccess"],
          ...(useRust ? { rustRuns: rustClient } : {}),
        }),
      });
      const send = (app: ReturnType<typeof makeApp>, id: string) => app.handle(new Request(
        `http://localhost/api/v1/projects/${encodeURIComponent(id)}`,
        { method: "DELETE", headers: authHeaders },
      ));

      const bunResponse = await send(makeApp(false, false), bunProjectId);
      const rustResponse = await send(makeApp(true, true), rustProjectId);
      expect(bunResponse.status).toBe(200);
      expect(rustResponse.status).toBe(200);
      const bunData = (await bunResponse.json()).data;
      const rustData = (await rustResponse.json()).data;
      const stable = (value: Record<string, unknown>) => ({
        name: value.name, description: value.description, isDefault: value.isDefault, isArchived: value.isArchived,
      });
      expect(stable(rustData)).toEqual(stable(bunData));
      expect(rustData).toMatchObject({ id: rustProjectId, isArchived: true, isDefault: false });

      let archiveCalls = 0;
      const originalArchiveProject = rustClient.archiveProject.bind(rustClient);
      rustClient.archiveProject = async (...args) => {
        archiveCalls += 1;
        return originalArchiveProject(...args);
      };
      let rollbackResponse: Response;
      try {
        rollbackResponse = await send(makeApp(true, false), rollbackProjectId);
      } finally {
        rustClient.archiveProject = originalArchiveProject;
      }
      expect(rollbackResponse.status).toBe(200);
      expect(archiveCalls).toBe(0);
      expect((await rollbackResponse.json()).data).toMatchObject({ isArchived: true, isDefault: false });

      const unauthorized = await send(makeApp(true, true, {
        ...defaultAuthUser, sub: "2147483000", role: "user",
      }), untouchedProjectId);
      expect(unauthorized.status).toBe(403);
      const rows = await writer.query(
        `SELECT id, "isArchived" FROM public.project WHERE id = ANY($1::text[]) ORDER BY id`,
        [projectIds],
      ) as Array<{ id: string; isArchived: boolean }>;
      expect(Object.fromEntries(rows.map((row) => [row.id, row.isArchived]))).toEqual({
        [bunProjectId]: true,
        [rollbackProjectId]: true,
        [rustProjectId]: true,
        [untouchedProjectId]: false,
      });
    } finally {
      await writer.query("DELETE FROM public.project WHERE id = ANY($1::text[])", [projectIds]);
      await writer.destroy();
    }
  });

  it("compares the authenticated public branding logo response through Bun and Rust", async () => {
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl!, entities: [Settings], synchronize: false });
    await writer.initialize();
    const repository = writer.getRepository(Settings);
    const previous = await repository.findOne({ where: { key: "logo" } });
    const syntheticLogo = "data:image/svg+xml;base64,c3ludGhldGljLWxvZ28=";
    const bunSettings = new SimpleSettingsService(repository);
    let bunFallbackCalls = 0;
    const settings = {
      get: async (key: string, projectId?: string) => {
        bunFallbackCalls++;
        return bunSettings.get(key, projectId);
      },
    } as unknown as AppServices["settings"];
    const makeApp = (useRust: boolean) => createTestApp({
      config: createTestConfig({ rustSettingsBrandingLogoReadEnabled: useRust }),
      services: createProjectScopedServices({
        settings,
        ...(useRust ? { rustRuns: rustClient } : {}),
      }, "project-a"),
    });
    const request = () => new Request("http://localhost/api/v1/settings/branding/logo", { headers: authHeaders });

    try {
      await repository.delete({ key: "logo" });
      await repository.save(repository.create({ key: "logo", value: syntheticLogo }));
      const unauthorizedRustResponse = await fetch(`${rustRunsUrl}/internal/v1/settings/branding-logo`);
      expect(unauthorizedRustResponse.status).toBe(401);
      expect(await rustClient.getBrandingLogoSetting()).toBe(syntheticLogo);
      const bunResponse = await makeApp(false).handle(request());
      const rustResponse = await makeApp(true).handle(request());
      expect(bunResponse.status).toBe(200);
      expect(rustResponse.status).toBe(200);
      const bunPayload = await bunResponse.json();
      const rustPayload = await rustResponse.json();
      expect(normalizeVolatileFields(rustPayload)).toEqual(normalizeVolatileFields(bunPayload));
      expect(rustPayload.data.value).toBe(syntheticLogo);
      expect(bunFallbackCalls).toBe(1);

      await repository.delete({ key: "logo" });
      expect(await rustClient.getBrandingLogoSetting()).toBeNull();
      const missingBunResponse = await makeApp(false).handle(request());
      const missingRustResponse = await makeApp(true).handle(request());
      expect(normalizeVolatileFields(await missingRustResponse.json())).toEqual(
        normalizeVolatileFields(await missingBunResponse.json()),
      );
      expect(bunFallbackCalls).toBe(2);

      await repository.save(repository.create({ key: "logo", value: "x".repeat(8 * 1024 * 1024 + 1) }));
      const oversizedRustResponse = await fetch(`${rustRunsUrl}/internal/v1/settings/branding-logo`, {
        headers: { Authorization: `Bearer ${rustToken}` },
      });
      expect(oversizedRustResponse.status).toBe(200);
      expect(await oversizedRustResponse.json()).toEqual({ value: null, tooLarge: true });
      expect(await rustClient.getBrandingLogoSetting()).toBeUndefined();
    } finally {
      await repository.delete({ key: "logo" });
      if (previous) await repository.save(previous);
      await writer.destroy();
    }
  });

  it("inserts scoped settings atomically with one concurrent winner and project isolation", async () => {
    const writer = new DataSource({ type: "postgres", url: writerDatabaseUrl!, entities: [Settings], synchronize: false });
    await writer.initialize();
    const settings = new SimpleSettingsService(writer.getRepository(Settings));
    const projectA = `set-if-absent-a-${crypto.randomUUID()}`;
    const projectB = `set-if-absent-b-${crypto.randomUUID()}`;
    const key = "aiAnalysisIndexCatalogFull";
    const keyA = `${key}:${projectA}`;
    const keyB = `${key}:${projectB}`;
    try {
      const races = await Promise.all([
        settings.setIfAbsent(key, "winner-one", projectA),
        settings.setIfAbsent(key, "winner-two", projectA),
      ]);
      expect(races.filter(Boolean)).toHaveLength(1);
      expect(races.filter((value) => !value)).toHaveLength(1);
      const winningValue = await settings.get(key, projectA);
      expect(winningValue).not.toBeNull();
      if (winningValue === null) throw new Error("Concurrent setting insert did not persist a value");
      expect(["winner-one", "winner-two"]).toContain(winningValue);
      expect(await settings.setIfAbsent(key, "replacement", projectA)).toBe(false);
      expect(await settings.get(key, projectA)).toBe(winningValue);
      expect(await settings.get(key, projectB)).toBeNull();
      expect(await settings.setIfAbsent(key, "project-b", projectB)).toBe(true);
      expect(await settings.get(key, projectA)).toBe(winningValue);
      expect(await settings.get(key, projectB)).toBe("project-b");
    } finally {
      await writer.query("DELETE FROM public.settings WHERE key = ANY($1::text[])", [[keyA, keyB]]);
      await writer.destroy();
    }
  });

  it("persists monotonic index-job snapshots idempotently and isolates projects", async () => {
    const jobId = `synthetic-index-job-${crypto.randomUUID()}`;
    const startedAt = "2026-12-19T10:00:00.000Z";
    const beforeA = {
      id: jobId, projectId: "project-a", status: "queued", startedAt,
      catalogChunks: 0, progress: { current: 0, phase: "queued", total: 0 },
    };
    const eventA1 = { fields: { status: "running" }, progressPatch: { current: 0, phase: "preparing", total: 0 } };
    const afterA1 = {
      id: jobId, projectId: "project-a", status: "running", startedAt,
      catalogChunks: 0, progress: { current: 0, phase: "preparing", total: 0 },
    };
    const initialA = { projectId: "project-a", jobId, sequence: 0, before: beforeA, event: {}, expectedAfter: beforeA };
    const transitionA1 = { projectId: "project-a", jobId, sequence: 1, before: beforeA, event: eventA1, expectedAfter: afterA1 };

    expect(await rustClient.persistAiIndexJobTransition(initialA)).toBe(true);
    expect(await rustClient.persistAiIndexJobTransition(initialA)).toBe(true);
    expect(await rustClient.persistAiIndexJobTransition(transitionA1)).toBe(true);
    expect(await rustClient.persistAiIndexJobTransition(transitionA1)).toBe(true);
    const rows = await dataSource.query(
      "SELECT project_id, job_id, sequence, initial_state, after_state FROM public.enterprise_ai_index_job_shadow_state WHERE job_id = $1 ORDER BY project_id",
      [jobId],
    ) as Array<{ project_id: string; job_id: string; sequence: string; initial_state: unknown; after_state: unknown }>;
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({ project_id: "project-a", job_id: jobId, sequence: "1", initial_state: beforeA, after_state: afterA1 });

    const eventA2 = { progressPatch: { current: 1, phase: "scanning", total: 1 } };
    const afterA2 = { ...afterA1, progress: { current: 1, phase: "scanning", total: 1 } };
    const transitionA2 = { projectId: "project-a", jobId, sequence: 2, before: afterA1, event: eventA2, expectedAfter: afterA2 };
    expect(await rustClient.persistAiIndexJobTransition(transitionA2)).toBe(true);
    expect(await rustClient.persistAiIndexJobTransition(transitionA1)).toBe(false);
    expect(await rustClient.persistAiIndexJobTransition(initialA)).toBe(true);

    const conflictingA2 = {
      ...transitionA2,
      event: { fields: { status: "failed", finishedAt: "2026-12-19T10:00:01.000Z" }, progressPatch: { current: 0, phase: "failed", total: 0 } },
      expectedAfter: { ...afterA1, status: "failed", finishedAt: "2026-12-19T10:00:01.000Z", progress: { current: 0, phase: "failed", total: 0 } },
    };
    expect(await rustClient.persistAiIndexJobTransition(conflictingA2)).toBe(false);

    const mismatchJobId = `${jobId}-mismatch`;
    const mismatchBefore = { ...beforeA, id: mismatchJobId };
    const mismatchExpectedAfter = { ...afterA1, id: mismatchJobId, status: "failed" };
    expect(await rustClient.persistAiIndexJobTransition({
      projectId: "project-a", jobId: mismatchJobId, sequence: 1,
      before: mismatchBefore, event: eventA1, expectedAfter: mismatchExpectedAfter,
    })).toBe(false);

    const scopeMismatchJobId = `${jobId}-scope-mismatch`;
    const scopeMismatchBefore = { ...beforeA, id: scopeMismatchJobId, projectId: "project-b" };
    const scopeMismatchAfter = { ...afterA1, id: scopeMismatchJobId, projectId: "project-b" };
    const scopeMismatchResponse = await fetch(
      `${rustRunsUrl}/internal/v1/projects/project-a/ai/index-job-state`,
      {
        method: "POST",
        headers: { Authorization: `Bearer ${rustToken}`, "Content-Type": "application/json" },
        body: JSON.stringify({
          projectId: "project-b", jobId: scopeMismatchJobId, sequence: 1,
          before: scopeMismatchBefore, event: eventA1, expectedAfter: scopeMismatchAfter,
        }),
      },
    );
    expect(scopeMismatchResponse.status).toBe(400);

    const unauthorizedJobId = `${jobId}-unauthorized`;
    const unauthorizedBefore = { ...beforeA, id: unauthorizedJobId };
    const unauthorizedAfter = { ...afterA1, id: unauthorizedJobId };
    const unauthorizedResponse = await fetch(
      `${rustRunsUrl}/internal/v1/projects/project-a/ai/index-job-state`,
      {
        method: "POST",
        headers: { Authorization: "Bearer invalid-synthetic-token", "Content-Type": "application/json" },
        body: JSON.stringify({
          projectId: "project-a", jobId: unauthorizedJobId, sequence: 1,
          before: unauthorizedBefore, event: eventA1, expectedAfter: unauthorizedAfter,
        }),
      },
    );
    expect(unauthorizedResponse.status).toBe(401);

    const concurrentJobId = `${jobId}-concurrent`;
    const concurrentBefore = { ...beforeA, id: concurrentJobId };
    const concurrentAfter1 = { ...afterA1, id: concurrentJobId };
    const concurrentAfter2 = { ...concurrentAfter1, progress: { current: 1, phase: "scanning", total: 1 } };
    const concurrentResults = await Promise.all([
      rustClient.persistAiIndexJobTransition({
        projectId: "project-a", jobId: concurrentJobId, sequence: 1,
        before: concurrentBefore, event: eventA1, expectedAfter: concurrentAfter1,
      }),
      rustClient.persistAiIndexJobTransition({
        projectId: "project-a", jobId: concurrentJobId, sequence: 2,
        before: concurrentAfter1, event: eventA2, expectedAfter: concurrentAfter2,
      }),
    ]);
    expect(concurrentResults.some(Boolean)).toBe(true);

    const rejectedRows = await dataSource.query(
      "SELECT job_id FROM public.enterprise_ai_index_job_shadow_state WHERE job_id = ANY($1::text[]) ORDER BY job_id",
      [[mismatchJobId, scopeMismatchJobId, unauthorizedJobId]],
    ) as Array<{ job_id: string }>;
    expect(rejectedRows).toEqual([]);

    const beforeB = { ...beforeA, projectId: "project-b" };
    const afterB = { ...afterA1, projectId: "project-b" };
    const transitionB = {
      projectId: "project-b", jobId, sequence: 1, before: beforeB,
      event: eventA1, expectedAfter: afterB,
    };
    const initialB = {
      projectId: "project-b", jobId, sequence: 0, before: beforeB,
      event: {}, expectedAfter: beforeB,
    };
    expect(await rustClient.persistAiIndexJobTransition(initialB)).toBe(true);
    expect(await rustClient.persistAiIndexJobTransition(transitionB)).toBe(true);
    const projectRows = await dataSource.query(
      "SELECT project_id, job_id, sequence, initial_state, after_state FROM public.enterprise_ai_index_job_shadow_state WHERE job_id = $1 ORDER BY project_id",
      [jobId],
    ) as Array<{ project_id: string; job_id: string; sequence: string; initial_state: unknown; after_state: unknown }>;
    expect(projectRows).toHaveLength(2);
    expect(projectRows.map((row) => [row.project_id, row.sequence])).toEqual([["project-a", "2"], ["project-b", "1"]]);
    expect(projectRows[0]).toMatchObject({ initial_state: beforeA, after_state: afterA2 });
    expect(projectRows[1]).toMatchObject({ initial_state: beforeB, after_state: afterB });

    const lateInitialJobId = `${jobId}-late-initial`;
    const lateInitialBefore = { ...beforeA, id: lateInitialJobId };
    const lateTransitionBefore = { ...afterA1, id: lateInitialJobId };
    const lateTransitionAfter = { ...afterA2, id: lateInitialJobId };
    const lateInitial = {
      projectId: "project-a", jobId: lateInitialJobId, sequence: 0,
      before: lateInitialBefore, event: {}, expectedAfter: lateInitialBefore,
    };
    const lateTransition = {
      projectId: "project-a", jobId: lateInitialJobId, sequence: 2,
      before: lateTransitionBefore, event: eventA2, expectedAfter: lateTransitionAfter,
    };
    expect(await rustClient.persistAiIndexJobTransition(lateTransition)).toBe(true);
    expect(await rustClient.persistAiIndexJobTransition(lateInitial)).toBe(true);
    expect(await rustClient.persistAiIndexJobTransition(lateInitial)).toBe(true);
    expect(await rustClient.persistAiIndexJobTransition({
      ...lateInitial,
      before: { ...lateInitialBefore, startedAt: "2026-12-19T10:00:01.000Z" },
      expectedAfter: { ...lateInitialBefore, startedAt: "2026-12-19T10:00:01.000Z" },
    })).toBe(false);
    const lateInitialRows = await dataSource.query(
      "SELECT sequence, initial_state, before_state, after_state FROM public.enterprise_ai_index_job_shadow_state WHERE project_id = 'project-a' AND job_id = $1",
      [lateInitialJobId],
    ) as Array<{ sequence: string; initial_state: unknown; before_state: unknown; after_state: unknown }>;
    expect(lateInitialRows).toHaveLength(1);
    expect(lateInitialRows[0]).toMatchObject({
      sequence: "2", initial_state: lateInitialBefore,
      before_state: lateTransitionBefore, after_state: lateTransitionAfter,
    });

    const concurrentInitialJobId = `${jobId}-concurrent-initial`;
    const concurrentInitialBefore = { ...beforeA, id: concurrentInitialJobId };
    const concurrentTransitionBefore = { ...afterA1, id: concurrentInitialJobId };
    const concurrentTransitionAfter = { ...afterA2, id: concurrentInitialJobId };
    const concurrentInitialResults = await Promise.all([
      rustClient.persistAiIndexJobTransition({
        projectId: "project-a", jobId: concurrentInitialJobId, sequence: 0,
        before: concurrentInitialBefore, event: {}, expectedAfter: concurrentInitialBefore,
      }),
      rustClient.persistAiIndexJobTransition({
        projectId: "project-a", jobId: concurrentInitialJobId, sequence: 2,
        before: concurrentTransitionBefore, event: eventA2, expectedAfter: concurrentTransitionAfter,
      }),
    ]);
    expect(concurrentInitialResults).toEqual([true, true]);
    const concurrentInitialRows = await dataSource.query(
      "SELECT sequence, initial_state, after_state FROM public.enterprise_ai_index_job_shadow_state WHERE project_id = 'project-a' AND job_id = $1",
      [concurrentInitialJobId],
    ) as Array<{ sequence: string; initial_state: unknown; after_state: unknown }>;
    expect(concurrentInitialRows).toHaveLength(1);
    expect(concurrentInitialRows[0]).toMatchObject({
      sequence: "2", initial_state: concurrentInitialBefore, after_state: concurrentTransitionAfter,
    });

    const concurrentRows = await dataSource.query(
      "SELECT sequence, after_state FROM public.enterprise_ai_index_job_shadow_state WHERE project_id = 'project-a' AND job_id = $1",
      [concurrentJobId],
    ) as Array<{ sequence: string; after_state: unknown }>;
    expect(concurrentRows).toHaveLength(1);
    expect(concurrentRows[0]).toMatchObject({ sequence: "2", after_state: concurrentAfter2 });
  });

  it("durably enqueues synthetic AI jobs idempotently with scoped receipts", async () => {
    const jobId = `synthetic-enqueue-${crypto.randomUUID()}`;
    const startedAt = "2026-12-19T10:00:00.000Z";
    const stateA = {
      id: jobId, projectId: "project-a", status: "queued", startedAt,
      catalogChunks: 0, progress: { current: 0, phase: "queued", total: 0 },
    };
    const inputA = { projectId: "project-a", jobId, state: stateA };
    expect(await rustClient.enqueueAiIndexJob(inputA)).toBe(true);
    expect(await rustClient.enqueueAiIndexJob(inputA)).toBe(true);
    expect(await rustClient.enqueueAiIndexJob({ ...inputA, repositoryIds: [] })).toBe(false);

    const stateB = { ...stateA, projectId: "project-b" };
    expect(await rustClient.enqueueAiIndexJob({
      projectId: "project-b", jobId, repositoryIds: [], state: stateB,
    })).toBe(true);

    const concurrentJobId = `${jobId}-concurrent`;
    const concurrentState = { ...stateA, id: concurrentJobId };
    const concurrentInput = { projectId: "project-a", jobId: concurrentJobId, repositoryIds: [], state: concurrentState };
    expect(await Promise.all([
      rustClient.enqueueAiIndexJob(concurrentInput),
      rustClient.enqueueAiIndexJob(concurrentInput),
    ])).toEqual([true, true]);

    const rows = await migrationDataSource!.query(
      "SELECT project_id, job_id, repository_ids, job_state, started_at, status, created_order FROM public.enterprise_ai_index_job_queue WHERE job_id = ANY($1::text[]) ORDER BY project_id, job_id",
      [[jobId, concurrentJobId]],
    ) as Array<{ project_id: string; job_id: string; repository_ids: unknown; job_state: unknown; started_at: Date; status: string; created_order: string }>;
    expect(rows).toHaveLength(3);
    expect(rows[0]).toMatchObject({
      project_id: "project-a", job_id: jobId, repository_ids: null,
      job_state: stateA, status: "queued",
    });
    expect(rows[1]).toMatchObject({
      project_id: "project-a", job_id: concurrentJobId, repository_ids: [],
      job_state: concurrentState, status: "queued",
    });
    expect(rows[2]).toMatchObject({
      project_id: "project-b", job_id: jobId, repository_ids: [],
      job_state: stateB, status: "queued",
    });
    expect(new Set(rows.map((row) => row.created_order)).size).toBe(3);
    expect(rows.every((row) => row.started_at.toISOString() === startedAt)).toBe(true);

    const privileges = await migrationDataSource!.query(
      "SELECT has_table_privilege('veriqorn_rust_writer', 'public.enterprise_ai_index_job_queue', 'SELECT') AS can_select, has_table_privilege('veriqorn_rust_writer', 'public.enterprise_ai_index_job_queue', 'INSERT') AS can_insert, has_table_privilege('veriqorn_rust_writer', 'public.enterprise_ai_index_job_queue', 'UPDATE') AS can_update, has_table_privilege('veriqorn_rust_writer', 'public.enterprise_ai_index_job_queue', 'DELETE') AS can_delete, has_sequence_privilege('veriqorn_rust_writer', 'public.enterprise_ai_index_job_queue_created_order_seq', 'USAGE') AS can_use_order",
    ) as Array<{ can_select: boolean; can_insert: boolean; can_update: boolean; can_delete: boolean; can_use_order: boolean }>;
    expect(privileges[0]).toEqual({ can_select: true, can_insert: true, can_update: false, can_delete: false, can_use_order: true });
    const leasePrivileges = await migrationDataSource!.query("SELECT has_column_privilege('veriqorn_rust_writer', 'public.enterprise_ai_index_job_queue', 'fencing_token', 'UPDATE') AS lease_update, has_column_privilege('veriqorn_rust_writer', 'public.enterprise_ai_index_job_queue', 'job_state', 'UPDATE') AS state_update, has_column_privilege('veriqorn_rust_writer', 'public.enterprise_ai_index_job_queue', 'execution_mode', 'UPDATE') AS mode_update");
    expect(leasePrivileges[0]).toEqual({ lease_update: true, state_update: false, mode_update: false });

    const unauthorized = await fetch(`${rustRunsUrl}/internal/v1/projects/project-a/ai/index-jobs`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(inputA),
    });
    expect(unauthorized.status).toBe(401);
    const scopeMismatch = await fetch(`${rustRunsUrl}/internal/v1/projects/project-a/ai/index-jobs`, {
      method: "POST",
      headers: { Authorization: `Bearer ${rustToken}`, "Content-Type": "application/json" },
      body: JSON.stringify({ ...inputA, projectId: "project-b", state: stateB }),
    });
    expect(scopeMismatch.status).toBe(400);
    const readReceipt = await fetch(`${rustRunsUrl}/internal/v1/projects/project-a/ai/index-jobs/${encodeURIComponent(jobId)}`, {
      headers: { Authorization: `Bearer ${rustToken}` },
    });
    expect(readReceipt.status).toBe(200);
    expect(await readReceipt.json()).toMatchObject({ projectId: "project-a", jobId, repositoryIds: null, state: stateA });
    const lease = (project: string, action: string, body: object, token = rustToken!) => fetch(`${rustRunsUrl}/internal/v1/projects/${project}/ai/index-jobs/${encodeURIComponent(jobId)}/${action}`, {
      method: "POST", headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/json" }, body: JSON.stringify(body),
    });
    const a = { workerId: "worker-a", claimId: "claim-a", leaseSeconds: 120 };
    const b = { workerId: "worker-b", claimId: "claim-b", leaseSeconds: 120 };
    expect((await lease("project-a", "claim", a)).status).toBe(409);
    const receiptMode = await migrationDataSource!.query("SELECT execution_mode, status, attempt_count FROM public.enterprise_ai_index_job_queue WHERE project_id = $1 AND job_id = $2", ["project-a", jobId]);
    expect(receiptMode[0]).toMatchObject({ execution_mode: "receipt_only", status: "queued", attempt_count: "0" });
    await migrationDataSource!.query("UPDATE public.enterprise_ai_index_job_queue SET execution_mode = 'managed' WHERE project_id = $1 AND job_id = $2", ["project-a", jobId]);
    const claims = await Promise.all([lease("project-a", "claim", a), lease("project-a", "claim", b)]);
    expect(claims.map((response) => response.status).sort()).toEqual([200, 409]);
    const winner = claims[0]!.status === 200 ? a : b;
    const loser = winner === a ? b : a;
    const first = await claims.find((response) => response.status === 200)!.json() as { fence: string; attemptCount: string };
    expect(first).toMatchObject({ fence: "1", attemptCount: "1" });
    expect(await (await lease("project-a", "claim", winner)).json()).toMatchObject(first);
    expect((await lease("project-a", "renew", { ...loser, fence: first.fence })).status).toBe(409);
    expect((await lease("project-a", "renew", { ...winner, fence: "99" })).status).toBe(409);
    const renewed = await lease("project-a", "renew", { ...winner, leaseSeconds: 1, fence: first.fence });
    expect(renewed.status).toBe(200);
    const renewedBody = await renewed.json() as { expiresAt: string };
    const firstExpiry = first as { fence: string; attemptCount: string; expiresAt: string };
    expect(Date.parse(renewedBody.expiresAt)).toBeGreaterThanOrEqual(Date.parse(firstExpiry.expiresAt));
    expect((await lease("project-c", "claim", winner)).status).toBe(409);
    expect((await lease("project-a", "claim", { ...winner, workerId: "bad worker" })).status).toBe(400);
    expect((await lease("project-a", "claim", { ...winner, leaseSeconds: 301 })).status).toBe(400);
    expect((await lease("project-a", "claim", winner, "wrong")).status).toBe(401);
    await migrationDataSource!.query("UPDATE public.enterprise_ai_index_job_queue SET lease_expires_at = clock_timestamp() - interval '1 second' WHERE project_id = $1 AND job_id = $2", ["project-a", jobId]);
    const reclaimed = await lease("project-a", "claim", loser);
    expect(reclaimed.status).toBe(200);
    const second = await reclaimed.json() as { fence: string; attemptCount: string };
    expect(second).toMatchObject({ fence: "2", attemptCount: "2" });
    expect((await lease("project-a", "release", { ...winner, fence: first.fence })).status).toBe(409);
    expect((await lease("project-a", "release", { ...loser, fence: second.fence })).status).toBe(200);
    expect((await lease("project-a", "release", { ...loser, fence: second.fence })).status).toBe(409);
    expect(await rustClient.enqueueAiIndexJob(inputA)).toBe(true);
    const unchanged = await migrationDataSource!.query("SELECT job_state FROM public.enterprise_ai_index_job_queue WHERE project_id = $1 AND job_id = $2", ["project-a", jobId]);
    expect(unchanged[0].job_state).toEqual(stateA);
    const otherProjectReceipt = await fetch(`${rustRunsUrl}/internal/v1/projects/project-b/ai/index-jobs/${encodeURIComponent(jobId)}`, {
      headers: { Authorization: `Bearer ${rustToken}` },
    });
    expect(otherProjectReceipt.status).toBe(200);
    expect(await otherProjectReceipt.json()).toMatchObject({ projectId: "project-b", jobId, repositoryIds: [], state: stateB });
    const missingProjectReceipt = await fetch(`${rustRunsUrl}/internal/v1/projects/project-c/ai/index-jobs/${encodeURIComponent(jobId)}`, {
      headers: { Authorization: `Bearer ${rustToken}` },
    });
    expect(missingProjectReceipt.status).toBe(404);
  });

  it("probes the materialized project-lock CTE against Core commits, terminal visibility, and single-key order", async () => {
    const writerUrl = process.env.RUST_WRITER_DATABASE_URL;
    if (!writerUrl) throw new Error("The race probe requires the isolated Rust writer connection");
    const writerConnection = new URL(writerUrl);
    const caFile = process.env.RUST_POSTGRES_CA_FILE;
    const tls = caFile ? {
      ca: await readFile(caFile, "utf8"),
      rejectUnauthorized: true,
      servername: writerConnection.hostname,
    } : undefined;
    const rustWriter = new DataSource({
      type: "postgres",
      host: writerConnection.searchParams.get("hostaddr") ?? writerConnection.hostname,
      port: writerConnection.port ? Number(writerConnection.port) : 5432,
      username: decodeURIComponent(writerConnection.username),
      password: decodeURIComponent(writerConnection.password),
      database: writerConnection.pathname.slice(1),
      ...(tls ? { ssl: tls } : {}),
      synchronize: false,
      logging: false,
    });
    await rustWriter.initialize();
    const sql = migrationDataSource!;
    const projectId = "project-a";
    const lockName = `veriqorn/ai-index-catalog-pair:${projectId}`;
    const originalSettings = await sql.query(
      "SELECT key, value FROM public.settings WHERE key = ANY($1::text[])",
      [[`aiAnalysisIndexCatalog:${projectId}`, `aiAnalysisIndexCatalogFull:${projectId}`]],
    ) as Array<{ key: string; value: string }>;
    const originalMarker = (await sql.query(
      "SELECT created_order FROM public.enterprise_ai_index_job_catalog_watermark WHERE project_id = $1", [projectId],
    ) as Array<{ created_order: string }>)[0]?.created_order ?? null;
    const jobs: string[] = [];
    const repository = sql.getRepository(Settings);
    const pairPublisher = new SimpleSettingsService(repository, true);
    const startedAt = "2026-12-20T06:00:00.000Z";
    const terminalSql = "WITH catalog_project_lock AS MATERIALIZED (SELECT pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtextextended($14, 0))) SELECT public.finish_enterprise_ai_index_job($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) AS result FROM catalog_project_lock";
    const singleKeyPutSql = "WITH catalog_project_lock AS MATERIALIZED (SELECT pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtextextended($3, 0))) INSERT INTO public.settings (key, value) SELECT $1, $2 FROM catalog_project_lock ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value";

    const stageJob = async (id: string) => {
      jobs.push(id);
      const state = {
        id, projectId, startedAt, status: "queued", catalogChunks: 0,
        progress: { current: 0, phase: "queued", total: 0 },
      };
      expect(await rustClient.enqueueAiIndexJob({ projectId, jobId: id, repositoryIds: ["repo-a"], state })).toBe(true);
      await sql.query("UPDATE public.enterprise_ai_index_job_queue SET execution_mode = 'managed' WHERE project_id = $1 AND job_id = $2", [projectId, id]);
      const claimId = `lock-claim-${id}`;
      const workerId = `lock-worker-${id}`;
      const claimResponse = await fetch(`${rustRunsUrl}/internal/v1/projects/${projectId}/ai/index-jobs/${id}/claim`, {
        method: "POST", headers: { Authorization: `Bearer ${rustToken}`, "Content-Type": "application/json" },
        body: JSON.stringify({ workerId, claimId, leaseSeconds: 120 }),
      });
      expect(claimResponse.status).toBe(200);
      const { fence } = await claimResponse.json() as { fence: string };
      return { workerId, claimId, fence };
    };
    const makeTerminalArgs = (id: string, lease: { workerId: string; claimId: string; fence: string }, generation: string) => {
      const catalog = {
        summary: JSON.stringify({ generatedAt: generation, repositoryIds: ["repo-a"], chunkCount: 1 }),
        full: JSON.stringify({ generatedAt: generation, repositoryIds: ["repo-a"], chunks: [{
          repositoryId: "repo-a", filePath: "src/race.ts", chunkIndex: 0, content: generation, tokens: [generation],
        }] }),
      };
      const state = {
        id, projectId, status: "completed", catalogChunks: 1, startedAt,
        finishedAt: "2026-12-20T06:01:00.000Z",
        progress: { current: 1, total: 1, phase: "completed" },
      };
      return [projectId, id, lease.workerId, lease.claimId, Number(lease.fence), "completed", Buffer.alloc(32, 77),
        `aiAnalysisIndexCatalog:${projectId}`, catalog.summary,
        `aiAnalysisIndexCatalogFull:${projectId}`, catalog.full, JSON.stringify(["repo-a"]), JSON.stringify(state), lockName] as const;
    };
    const runTerminalCte = (args: ReturnType<typeof makeTerminalArgs>) => rustWriter.query(terminalSql, [...args]);
    const readPair = async () => await sql.query(
      "SELECT summary.value AS summary, full_catalog.value AS full FROM public.settings summary JOIN public.settings full_catalog ON full_catalog.key = $2 WHERE summary.key = $1",
      [`aiAnalysisIndexCatalog:${projectId}`, `aiAnalysisIndexCatalogFull:${projectId}`],
    ) as Array<{ summary: string; full: string }>;
    const marker = async () => (await sql.query(
      "SELECT created_order FROM public.enterprise_ai_index_job_catalog_watermark WHERE project_id = $1", [projectId],
    ) as Array<{ created_order: string }>)[0]?.created_order ?? null;
    const originalTransaction = repository.manager.transaction;
    let releaseCorePair: () => void = () => {};
    let corePair: Promise<void> | undefined;

    try {
      const expiredJob = `lock-expired-${crypto.randomUUID()}`;
      const expiredLease = await stageJob(expiredJob);
      let releasePair!: () => void;
      let firstPairWrite!: () => void;
      const pairHold = new Promise<void>((resolve) => { releasePair = resolve; });
      const pairWritten = new Promise<void>((resolve) => { firstPairWrite = resolve; });
      const transaction = repository.manager.transaction.bind(repository.manager);
      releaseCorePair = () => releasePair();
      let heldFirstWrite = false;
      repository.manager.transaction = ((run: (manager: typeof repository.manager) => Promise<unknown>) => transaction(async (manager) => {
        const query = manager.query.bind(manager);
        manager.query = (async (statement: string, parameters?: unknown[]) => {
          const result = await query(statement, parameters);
          if (!heldFirstWrite && statement.startsWith("INSERT INTO settings")) {
            heldFirstWrite = true;
            firstPairWrite();
            await pairHold;
          }
          return result;
        }) as typeof manager.query;
        return run(manager);
      })) as typeof repository.manager.transaction;
      corePair = pairPublisher.setAiIndexCatalogPair(
        projectId,
        JSON.stringify({ generatedAt: startedAt, repositoryIds: ["repo-a"], chunkCount: 1 }),
        JSON.stringify({ generatedAt: startedAt, repositoryIds: ["repo-a"], chunks: [{
          repositoryId: "repo-a", filePath: "src/core.ts", chunkIndex: 0, content: "core", tokens: ["core"],
        }] }),
      ).catch((error) => { firstPairWrite(); throw error; });
      await pairWritten;
      let terminalSettled = false;
      let terminalError: unknown;
      const waitingTerminal = runTerminalCte(makeTerminalArgs(expiredJob, expiredLease, "2026-12-20T06:00:01.000Z"))
        .then(() => { terminalSettled = true; }, (error) => { terminalSettled = true; terminalError = error; });
      await Bun.sleep(50);
      expect(terminalSettled).toBe(false);
      await sql.query(
        "UPDATE public.enterprise_ai_index_job_queue SET lease_expires_at = clock_timestamp() - interval '1 second' WHERE project_id = $1 AND job_id = $2",
        [projectId, expiredJob],
      );
      releasePair();
      await corePair;
      repository.manager.transaction = originalTransaction;
      await waitingTerminal;
      const failure = terminalError as { code?: string; driverError?: { code?: string } } | undefined;
      expect(failure?.driverError?.code ?? failure?.code).toBe("P5101");
      const expiredReceipt = await sql.query(
        "SELECT 1 FROM public.enterprise_ai_index_job_terminal_receipt WHERE project_id = $1 AND job_id = $2", [projectId, expiredJob],
      ) as unknown[];
      expect(expiredReceipt).toHaveLength(0);

      const committedJob = `lock-committed-${crypto.randomUUID()}`;
      const committedLease = await stageJob(committedJob);
      const preTerminal = JSON.stringify({ generatedAt: "2026-12-20T06:00:02.000Z", repositoryIds: ["repo-a"], chunkCount: 1 });
      await rustWriter.query(singleKeyPutSql, [`aiAnalysisIndexCatalog:${projectId}`, preTerminal, lockName]);
      const terminalRows = await runTerminalCte(makeTerminalArgs(committedJob, committedLease, "2026-12-20T06:00:03.000Z")) as Array<{ result: { published: boolean; createdOrder: string } }>;
      expect(terminalRows[0]?.result.published).toBe(true);
      const committedPair = await readPair();
      expect(committedPair).toHaveLength(1);
      expect(JSON.parse(committedPair[0]!.summary).generatedAt).toBe("2026-12-20T06:00:03.000Z");
      expect(JSON.parse(committedPair[0]!.full).generatedAt).toBe("2026-12-20T06:00:03.000Z");
      const publishedMarker = await marker();
      expect(publishedMarker).toBe(terminalRows[0]?.result.createdOrder);

      const afterTerminal = JSON.stringify({ generatedAt: "2026-12-20T06:00:04.000Z", repositoryIds: ["repo-a"], chunkCount: 1 });
      await rustWriter.query(singleKeyPutSql, [`aiAnalysisIndexCatalog:${projectId}`, afterTerminal, lockName]);
      const afterSingleKey = await readPair();
      expect(JSON.parse(afterSingleKey[0]!.summary).generatedAt).toBe("2026-12-20T06:00:04.000Z");
      expect(JSON.parse(afterSingleKey[0]!.full).generatedAt).toBe("2026-12-20T06:00:03.000Z");
      expect(await marker()).toBe(publishedMarker);
    } finally {
      releaseCorePair();
      repository.manager.transaction = originalTransaction;
      await corePair?.catch(() => undefined);
      for (const id of jobs) {
        await sql.query("DELETE FROM public.enterprise_ai_index_job_queue WHERE project_id = $1 AND job_id = $2", [projectId, id]);
      }
      await sql.query("DELETE FROM public.settings WHERE key = ANY($1::text[])", [[`aiAnalysisIndexCatalog:${projectId}`, `aiAnalysisIndexCatalogFull:${projectId}`]]);
      for (const row of originalSettings) await sql.query("INSERT INTO public.settings (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value", [row.key, row.value]);
      if (originalMarker === null) {
        await sql.query("DELETE FROM public.enterprise_ai_index_job_catalog_watermark WHERE project_id = $1", [projectId]);
      } else {
        await sql.query("INSERT INTO public.enterprise_ai_index_job_catalog_watermark (project_id, created_order) VALUES ($1, $2) ON CONFLICT (project_id) DO UPDATE SET created_order = EXCLUDED.created_order", [projectId, originalMarker]);
      }
      await rustWriter.destroy();
    }
  });

  it("finalizes managed index jobs atomically and fences terminal catalog publications", async () => {
    const sql = migrationDataSource!;
    const generatedAt = "2026-12-19T12:00:00.000Z";
    const authorization = { Authorization: `Bearer ${rustToken}` };
    const endpoint = (projectId: string, jobId: string, action: string) =>
      `${rustRunsUrl}/internal/v1/projects/${projectId}/ai/index-jobs/${jobId}/${action}`;
    const post = (projectId: string, jobId: string, action: string, payload: object, headers = authorization) =>
      fetch(endpoint(projectId, jobId, action), {
        method: "POST", headers: { ...headers, "Content-Type": "application/json" }, body: JSON.stringify(payload),
      });
    const get = (projectId: string, jobId: string, headers = authorization) =>
      fetch(endpoint(projectId, jobId, "terminal"), { headers });
    const stage = async (projectId: string, jobId: string, repositoryIds: string[] | null = ["repo-a"], managed = true) => {
      const state = {
        id: jobId, projectId, startedAt: generatedAt, status: "queued", catalogChunks: 0,
        progress: { current: 0, phase: "queued", total: 0 },
      };
      expect(await rustClient.enqueueAiIndexJob({ projectId, jobId, repositoryIds: repositoryIds ?? undefined, state })).toBe(true);
      if (managed) await sql.query("UPDATE public.enterprise_ai_index_job_queue SET execution_mode = 'managed' WHERE project_id = $1 AND job_id = $2", [projectId, jobId]);
      return state;
    };
    const claim = async (projectId: string, jobId: string, id = jobId) => {
      const credentials = { workerId: `worker-${id}`, claimId: `claim-${id}` };
      const response = await post(projectId, jobId, "claim", { ...credentials, leaseSeconds: 120 });
      expect(response.status).toBe(200);
      const { fence } = await response.json() as { fence: string };
      return { ...credentials, fence };
    };
    const catalog = (content: string, repositoryIds = ["repo-a"]) => ({
      summary: JSON.stringify({ generatedAt, repositoryIds, chunkCount: Number(repositoryIds.length > 0) }, null, 2),
      full: JSON.stringify({ generatedAt, repositoryIds, chunks: repositoryIds.length === 0 ? [] : [{
        repositoryId: repositoryIds[0], filePath: "src/sample.ts", chunkIndex: 0, content, tokens: [content],
      }] }),
    });
    const snapshot = (projectId: string, id: string, status: "completed" | "failed", catalogChunks: number) => ({
      id, projectId, status, catalogChunks, startedAt: generatedAt, finishedAt: "2026-12-19T12:04:30.000Z",
      progress: { current: catalogChunks, total: catalogChunks, phase: status, currentRepository: "fixture", currentFile: "src/файл-🚀.ts" },
      ...(status === "failed" ? { message: "Synthetic index worker failed" } : {}),
    });
    const settings = async (projectId: string) => (await sql.query(
      "SELECT value FROM public.settings WHERE key = ANY($1::text[]) ORDER BY key",
      [[`aiAnalysisIndexCatalog:${projectId}`, `aiAnalysisIndexCatalogFull:${projectId}`]],
    ) as Array<{ value: string }>).map((row) => row.value);
    const marker = async (projectId: string) => (await sql.query(
      "SELECT created_order FROM public.enterprise_ai_index_job_catalog_watermark WHERE project_id = $1", [projectId],
    ) as Array<{ created_order: string }>)[0]?.created_order;
    const queue = async (projectId: string, jobId: string) => (await sql.query(
      "SELECT status, lease_owner, lease_claim_id, lease_expires_at, job_state, created_order FROM public.enterprise_ai_index_job_queue WHERE project_id = $1 AND job_id = $2",
      [projectId, jobId],
    ))[0];

    const older = `terminal-older-${crypto.randomUUID()}`;
    const newer = `terminal-newer-${crypto.randomUUID()}`;
    const olderState = await stage("project-a", older);
    const newerState = await stage("project-a", newer);
    await stage("project-b", newer, null, false);
    const oldLease = await claim("project-a", older);
    const newLease = await claim("project-a", newer);
    const good = catalog("новая публикация 🚀");
    const completed = { ...newLease, status: "completed" as const, catalog: good, state: snapshot("project-a", newer, "completed", 1) };
    expect((await post("project-a", newer, "terminal", completed, { Authorization: "Bearer wrong" })).status).toBe(401);
    expect((await get("project-a", newer, { Authorization: "Bearer wrong" })).status).toBe(401);
    expect((await post("project-b", newer, "terminal", completed)).status).toBe(400);
    expect((await post("project-b", newer, "terminal", { ...completed, state: { ...completed.state, projectId: "project-b" } })).status).toBe(409);
    expect((await post("project-a", newer, "terminal", { ...completed, fence: "999" })).status).toBe(409);
    expect((await post("project-a", newer, "terminal", { ...completed, catalog: catalog("out of scope", ["repo-b"]) })).status).toBe(400);
    for (const state of [
      undefined,
      { ...completed.state, id: older },
      { ...completed.state, status: "failed" },
      { ...completed.state, catalogChunks: 0 },
      { ...completed.state, startedAt: "2026-12-19T00:00:00.000Z" },
      { ...completed.state, finishedAt: undefined },
      { ...completed.state, finishedAt: "2026-02-29T12:04:30.000Z" },
      { ...completed.state, extra: "unknown field" },
      { ...completed.state, progress: { ...completed.state.progress, phase: "running" } },
      { ...completed.state, progress: { ...completed.state.progress, extra: true } },
    ]) {
      const invalid = await post("project-a", newer, "terminal", { ...completed, state });
      expect(invalid.status).toBe(state === undefined ? 422 : 400);
    }
    const oversizedState = { ...completed.state, progress: { ...completed.state.progress, currentFile: "\u0001".repeat(16 * 1024) } };
    expect((await post("project-a", newer, "terminal", { ...completed, state: oversizedState })).status).toBe(413);
    for (const changedSummary of [
      { generatedAt: "2026-12-19T13:00:00.000Z", repositoryIds: ["repo-a"], chunkCount: 1 },
      { generatedAt, repositoryIds: ["repo-a", "repo-b"], chunkCount: 1 },
      { generatedAt, repositoryIds: ["repo-a"], chunkCount: 2 },
    ]) {
      const inconsistent = { ...good, summary: JSON.stringify(changedSummary) };
      expect((await post("project-a", newer, "terminal", { ...completed, catalog: inconsistent })).status).toBe(400);
    }

    const [newResult, simultaneousRetry] = await Promise.all([
      post("project-a", newer, "terminal", completed), post("project-a", newer, "terminal", completed),
    ]);
    expect([newResult.status, simultaneousRetry.status]).toEqual([200, 200]);
    const receipt = await newResult.json() as IndexJobTerminalReceipt;
    expect(receipt).toEqual({ projectId: "project-a", jobId: newer, status: "completed", fence: newLease.fence,
      published: true, createdOrder: expect.any(String), state: completed.state, requestDigest: expect.stringMatching(/^[0-9a-f]{64}$/) });
    expect(await simultaneousRetry.json()).toEqual(receipt);
    expect(await (await get("project-a", newer)).json()).toEqual(receipt);
    const coreCompletion = { ...completed, projectId: "project-a", jobId: newer };
    expect(await rustClient.finalizeIndexJob(coreCompletion)).toEqual(receipt);
    expect(await rustClient.getIndexJobTerminal("project-a", newer)).toEqual(receipt);
    expect((await get("project-b", newer)).status).toBe(404);
    expect((await post("project-a", newer, "terminal", { ...completed, catalog: { ...good, summary: `${good.summary}\n` } })).status).toBe(409);
    expect(await rustClient.finalizeIndexJob({ ...coreCompletion, catalog: { ...good, full: `${good.full}\n` } })).toBeUndefined();
    expect((await post("project-a", newer, "terminal", { ...completed, state: { ...completed.state, finishedAt: "2026-12-19T12:04:31.000Z" } })).status).toBe(409);
    expect(await (await get("project-a", newer)).json()).toEqual(receipt);
    expect(await queue("project-a", newer)).toMatchObject({
      status: "completed", lease_owner: null, lease_claim_id: null, lease_expires_at: null, job_state: newerState,
    });
    expect(await settings("project-a")).toEqual([good.summary, good.full]);
    expect(await marker("project-a")).toBe(receipt.createdOrder);

    const oldRequest = { ...oldLease, status: "completed", catalog: catalog("older publication"), state: snapshot("project-a", older, "completed", 1) };
    const olderResult = await post("project-a", older, "terminal", oldRequest);
    expect(olderResult.status).toBe(200);
    const olderReceipt = await olderResult.json();
    expect(olderReceipt).toMatchObject({ status: "completed", published: false, state: oldRequest.state });
    expect(await (await post("project-a", older, "terminal", oldRequest)).json()).toEqual(olderReceipt);
    expect(await queue("project-a", older)).toMatchObject({ status: "completed", job_state: olderState });
    expect(await marker("project-a")).toBe(receipt.createdOrder);
    expect(await settings("project-a")).toEqual([good.summary, good.full]);

    const failed = `terminal-failed-${crypto.randomUUID()}`;
    const failedState = await stage("project-a", failed);
    const failLease = await claim("project-a", failed);
    const failedSnapshot = snapshot("project-a", failed, "failed", 0);
    const failure = await post("project-a", failed, "terminal", { ...failLease, status: "failed", state: failedSnapshot });
    expect(failure.status).toBe(200);
    expect(await failure.json()).toMatchObject({ status: "failed", published: false, state: failedSnapshot });
    expect(await (await get("project-a", failed)).json()).toMatchObject({ state: failedSnapshot });
    expect(await queue("project-a", failed)).toMatchObject({
      status: "failed", lease_owner: null, lease_claim_id: null, lease_expires_at: null, job_state: failedState,
    });
    expect(await marker("project-a")).toBe(receipt.createdOrder);
    expect(await settings("project-a")).toEqual([good.summary, good.full]);

    const rollback = `terminal-rollback-${crypto.randomUUID()}`;
    await stage("project-a", rollback);
    const rollbackLease = await claim("project-a", rollback);
    const rollbackState = snapshot("project-a", rollback, "completed", 1);
    const beforeFault = await queue("project-a", rollback);
    const badCatalog = catalog("RUST101_TEST_REJECT_FULL");
    badCatalog.summary += "\n";
    expect(badCatalog.summary).not.toBe(good.summary);
    const rejected = await post("project-a", rollback, "terminal", {
      ...rollbackLease, status: "completed", catalog: badCatalog, state: rollbackState,
    });
    expect(rejected.status).toBe(500);
    expect((await get("project-a", rollback)).status).toBe(404);
    expect(await queue("project-a", rollback)).toEqual(beforeFault);
    expect(await marker("project-a")).toBe(receipt.createdOrder);
    expect(await settings("project-a")).toEqual([good.summary, good.full]);

    await sql.query("UPDATE public.enterprise_ai_index_job_queue SET lease_expires_at = clock_timestamp() - interval '1 second' WHERE project_id = $1 AND job_id = $2", ["project-a", rollback]);
    const retry = { ...rollbackLease, status: "completed" as const, catalog: catalog("retry after fault"), state: rollbackState };
    expect((await post("project-a", rollback, "terminal", retry)).status).toBe(409);
    const newOwner = await claim("project-a", rollback, "successor");
    expect((await post("project-a", rollback, "terminal", retry)).status).toBe(409);
    const recoveryMethods: string[] = [];
    let actualPostStatus: number | undefined;
    const lostTerminalResponse = new RustRunsReaderClient(rustRunsUrl!, rustToken!, async (url, init) => {
      recoveryMethods.push(String(init?.method));
      const response = await fetch(url, init);
      if (init?.method === "POST") {
        actualPostStatus = response.status;
        await response.arrayBuffer();
        throw new Error("Synthetic terminal POST response loss after commit");
      }
      return response;
    });
    const recovered = await lostTerminalResponse.finalizeIndexJob({ ...retry, ...newOwner, projectId: "project-a", jobId: rollback });
    expect(recoveryMethods).toEqual(["POST", "GET"]);
    expect(actualPostStatus).toBe(200);
    expect(recovered).toMatchObject({ published: true, fence: "2", state: rollbackState });
    expect(await settings("project-a")).toEqual([retry.catalog.summary, retry.catalog.full]);

    const first = `terminal-first-${crypto.randomUUID()}`;
    const second = `terminal-second-${crypto.randomUUID()}`;
    await stage("project-b", first, null);
    await stage("project-b", second, []);
    const firstLease = await claim("project-b", first);
    const secondLease = await claim("project-b", second);
    const empty = catalog("empty", []);
    // Hold the newer publication open on an independent connection. The older Rust request must wait
    // on its project watermark and compare against the committed value after the wait.
    const publication = sql.createQueryRunner();
    let firstFinish: Promise<Response> | undefined;
    let secondReceipt: { createdOrder: string };
    try {
      await publication.connect();
      await publication.startTransaction();
      const [{ pid }] = await publication.query("SELECT pg_backend_pid() AS pid") as Array<{ pid: number }>;
      [{ receipt: secondReceipt }] = await publication.query(
        "SELECT public.finish_enterprise_ai_index_job($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) AS receipt",
        ["project-b", second, secondLease.workerId, secondLease.claimId, secondLease.fence, "completed", Buffer.alloc(32, 1),
          "aiAnalysisIndexCatalog:project-b", empty.summary, "aiAnalysisIndexCatalogFull:project-b", empty.full, "[]",
          JSON.stringify(snapshot("project-b", second, "completed", 0))],
      );
      firstFinish = post("project-b", first, "terminal", {
        ...firstLease, status: "completed", catalog: catalog("all repositories", ["repo-other"]), state: snapshot("project-b", first, "completed", 1),
      });
      let waiting = false;
      for (let attempt = 0; attempt < 80 && !waiting; attempt++) {
        [{ waiting }] = await sql.query(
          "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1::int = ANY(pg_blocking_pids(pid))) AS waiting", [pid],
        ) as Array<{ waiting: boolean }>;
        if (!waiting) await Bun.sleep(20);
      }
      expect(waiting).toBe(true);
      await publication.commitTransaction();
    } finally {
      if (publication.isTransactionActive) await publication.rollbackTransaction();
      await publication.release();
    }
    const firstResult = await firstFinish!;
    expect(firstResult.status).toBe(200);
    expect(await firstResult.json()).toMatchObject({ published: false });
    expect(secondReceipt).toMatchObject({ published: true });
    expect(await (await get("project-b", second)).json()).toEqual({ ...secondReceipt, requestDigest: "01".repeat(32) });
    expect(await marker("project-b")).toBe(secondReceipt.createdOrder);
    expect(await settings("project-b")).toEqual([empty.summary, empty.full]);
    expect(await rustClient.getAiIndexCatalogPair("project-b")).toEqual({
      projectId: "project-b", summary: empty.summary, full: empty.full, createdOrder: secondReceipt.createdOrder,
    });
    expect(await settings("project-a")).toEqual([retry.catalog.summary, retry.catalog.full]);

    // JSON framing doubles each raw newline, so a pair at its settings limits needs nearly 32 MiB over HTTP.
    const boundary = `terminal-size-${crypto.randomUUID()}`;
    await stage("project-b", boundary, []);
    const boundaryLease = await claim("project-b", boundary);
    const catalogLimit = 8 * 1024 * 1024;
    const fillWithJsonWhitespace = (raw: string) => raw + "\n".repeat(catalogLimit - Buffer.byteLength(raw));
    const fullSize = { summary: fillWithJsonWhitespace(empty.summary), full: fillWithJsonWhitespace(empty.full) };
    const sizeRequest = { ...boundaryLease, status: "completed", state: snapshot("project-b", boundary, "completed", 0) };
    const tooLarge = await post("project-b", boundary, "terminal", {
      ...sizeRequest, catalog: { summary: `${fullSize.summary}\n`, full: empty.full },
    });
    expect(tooLarge.status).toBe(413);
    expect(await tooLarge.json()).toMatchObject({ error: { code: "INDEX_CATALOG_TOO_LARGE" } });
    const boundaryPayload = { ...sizeRequest, catalog: fullSize };
    const wireBytes = Buffer.byteLength(JSON.stringify(boundaryPayload));
    expect(wireBytes).toBeGreaterThan(16 * 1024 * 1024 + 64 * 1024);
    expect(wireBytes).toBeLessThanOrEqual(32 * 1024 * 1024 + 128 * 1024);
    const boundaryResponse = await post("project-b", boundary, "terminal", boundaryPayload);
    expect(boundaryResponse.status).toBe(200);
    expect(await boundaryResponse.json()).toMatchObject({ published: true, state: sizeRequest.state });
    const rawLengths = await sql.query(
      "SELECT octet_length(value) AS bytes, encode(sha256(convert_to(value, 'UTF8')), 'hex') AS digest FROM public.settings WHERE key = ANY($1::text[]) ORDER BY key",
      [["aiAnalysisIndexCatalog:project-b", "aiAnalysisIndexCatalogFull:project-b"]],
    );
    expect(rawLengths).toEqual([fullSize.summary, fullSize.full].map((value) => ({ bytes: catalogLimit, digest: Bun.CryptoHasher.hash("sha256", value, "hex") })));
  });
});
