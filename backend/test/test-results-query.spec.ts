import { describe, expect, it } from "bun:test";
import type { DataSource } from "typeorm";

import { TestResultsQueryService } from "../src/domain/test-results-query";

describe("run results response contract", () => {
  it("assembles nested steps, both attachment layouts, and project history", async () => {
    const earlier = "2026-12-16T10:00:00.000Z";
    const later = "2026-12-16T10:01:00.000Z";
    const queries: Array<{ sql: string; params: unknown[] }> = [];
    const service = new TestResultsQueryService({
      query: async (sql: string, params: unknown[] = []) => {
        queries.push({ sql, params });
        if (sql.includes("to_regclass")) {
          return [{ test_attachment: "test_attachment", test_step_attachment: "test_step_attachment" }];
        }
        if (sql.includes("SELECT tr.*")) {
          return [{ id: "current", uuid: "allure-source", name: "checkout", status: "failed", testRunId: 7,
            labels: [{ name: "ALLURE_ID", value: 42 }], startTime: later }];
        }
        if (sql.includes("FROM test_step ts")) {
          return [
            { id: "parent", testResultId: "current", startTime: earlier, status: "passed" },
            { id: "child", testResultId: "current", parentStepId: "parent", startTime: later,
              name: "submit order", status: "failed", statusDetails: { message: "timeout", trace: "stack" } },
          ];
        }
        if (sql.includes("UNION ALL")) {
          expect(sql).toContain("public.test_attachment");
          expect(sql).toContain("public.test_step_attachment");
          return [
            { id: "modern", name: "trace", type: "application/zip", source: "trace.zip", stepId: "child" },
            { id: "123", name: "log", type: "text/plain", source: "log.txt", stepId: "parent" },
          ];
        }
        if (sql.includes('run."projectId" = $2')) {
          return [
            { id: "current", uuid: "allure-source", name: "checkout", status: "failed", startTime: later },
            { id: "retry", uuid: "allure-source", name: "checkout", status: "passed", startTime: earlier },
            { id: "unrelated", uuid: "other-source", name: "checkout", status: "passed", startTime: earlier },
          ];
        }
        throw new Error("Unexpected query");
      },
    } as unknown as DataSource);

    const response = await service.getResultsForRun(7, "project-a", (attachment, runId) => {
      expect(runId).toBe(7);
      return attachment.source === "trace.zip" ? { isTrace: true, traceAssetUrl: "/synthetic/trace" } : null;
    });

    expect(queries.find(({ sql }) => sql.includes('run."projectId" = $2'))?.params).toEqual([["checkout"], "project-a"]);
    expect(queries.find(({ sql }) => sql.includes('run."projectId" = $2'))?.sql).toContain('ORDER BY tr."startTime" DESC, tr.id DESC');
    expect(queries.find(({ sql }) => sql.includes("SELECT tr.*"))?.sql).toContain('ORDER BY tr."startTime" DESC, tr.id DESC');
    expect(queries.find(({ sql }) => sql.includes("FROM test_step ts"))?.sql).toContain('ORDER BY ts."startTime" ASC, ts.id ASC');
    expect(response.total).toBe(1);
    expect(response.meta).toMatchObject({ runId: "7", totalResults: 1, failedCount: 1, passedCount: 0, totalAttachments: 2 });
    expect(response.items[0]).toMatchObject({
      allureId: "42",
      historyId: "allure-source",
      labels: [{ name: "ALLURE_ID", value: "42" }],
      totalAttachments: 2,
      diagnostics: { status: "failed", failedStepName: "submit order", message: "timeout", stackTrace: "stack", hasAttachments: true },
      history: [{ id: "current" }, { id: "retry" }, { id: "unrelated" }],
      retries: [{ id: "retry" }],
      steps: [{
        id: "parent", attachments: [{ id: "123", name: "log" }],
        childSteps: [{ id: "child", attachments: [{ id: "modern", isTrace: true, traceAssetUrl: "/synthetic/trace" }] }],
      }],
    });
  });

  it("returns empty counts without querying absent attachment tables or empty history", async () => {
    const service = new TestResultsQueryService({
      query: async (sql: string) => {
        if (sql.includes("to_regclass")) return [{ test_attachment: null, test_step_attachment: null }];
        if (sql.includes("SELECT tr.*") || sql.includes("FROM test_step ts")) return [];
        throw new Error("Unexpected query");
      },
    } as unknown as DataSource);

    const response = await service.getResultsForRun(7, "default");
    expect(response.items).toEqual([]);
    expect(response.total).toBe(0);
    expect(response.meta).toMatchObject({
      runId: "7", totalResults: 0, passedCount: 0, failedCount: 0, brokenCount: 0, skippedCount: 0, totalAttachments: 0,
    });
  });

  it("assembles a Rust snapshot into the same complete HTTP result payload as the Bun query", async () => {
    const earlier = new Date("2026-12-16T09:00:00.000Z");
    const later = new Date("2026-12-16T10:00:00.000Z");
    const resultRows = [{
      id: "current",
      uuid: "allure-source",
      name: "checkout",
      status: "failed",
      testRunId: 7,
      duration: 1000,
      startTime: later,
      endTime: new Date("2026-12-16T10:00:01.000Z"),
      labels: [{ name: "ALLURE_ID", value: 42 }],
      parameters: [],
    }];
    const stepRows = [
      {
        id: "parent",
        testResultId: "current",
        parentStepId: null,
        name: "checkout",
        status: "passed",
        startTime: earlier,
        endTime: later,
        statusDetails: null,
        parameters: [],
      },
      {
        id: "child",
        testResultId: "current",
        parentStepId: "parent",
        name: "submit order",
        status: "failed",
        startTime: later,
        endTime: new Date("2026-12-16T10:00:01.000Z"),
        statusDetails: { message: "timeout", trace: "stack" },
        parameters: [],
      },
    ];
    const attachmentRows = [
      { id: "legacy", name: "log", type: "text/plain", source: "log.txt", stepId: "parent" },
      { id: "modern", name: "trace", type: "application/zip", source: "trace.zip", stepId: "child" },
      { id: "direct", name: "direct", type: "text/plain", source: "direct.txt", stepId: null },
    ];
    const historyRows = [
      { id: "current", uuid: "allure-source", status: "failed", startTime: later, endTime: later, duration: 1000, testRunId: "7", name: "checkout", ordinal: 1 },
      { id: "retry", uuid: "allure-source", status: "passed", startTime: earlier, endTime: later, duration: 1000, testRunId: "6", name: "checkout", ordinal: 2 },
      { id: "unrelated", uuid: "different-source", status: "passed", startTime: earlier, endTime: later, duration: 1000, testRunId: "5", name: "checkout", ordinal: 3 },
    ];
    const service = new TestResultsQueryService({
      query: async (sql: string) => {
        if (sql.includes("to_regclass")) {
          return [{ test_attachment: "test_attachment", test_step_attachment: "test_step_attachment" }];
        }
        if (sql.includes("SELECT tr.*")) return resultRows;
        if (sql.includes("FROM test_step ts")) return stepRows;
        if (sql.includes("UNION ALL")) return attachmentRows;
        if (sql.includes('run."projectId" = $2')) return historyRows;
        throw new Error("Unexpected query");
      },
    } as unknown as DataSource);
    const enrichAttachment = (attachment: { source: string }) => attachment.source === "trace.zip"
      ? {
        isTrace: true,
        traceViewerUrl: "/synthetic/trace-viewer",
        traceAssetUrl: "/synthetic/trace-asset",
        traceTokenExpiresAt: "2026-12-16T11:00:00.000Z",
      }
      : null;

    const bunResponse = await service.getResultsForRun(7, "project-a", enrichAttachment);
    const rustResponse = await service.getResultsForRunFromSnapshot(7, {
      runId: 7,
      projectId: "project-a",
      results: resultRows.map((row) => ({
        ...row,
        startTime: row.startTime.toISOString(),
        endTime: row.endTime.toISOString(),
      })),
      steps: stepRows.map((row) => ({
        ...row,
        startTime: row.startTime.toISOString(),
        endTime: row.endTime.toISOString(),
      })),
      attachments: attachmentRows,
      history: historyRows.map((row) => ({
        ...row,
        startTime: row.startTime.toISOString(),
        endTime: row.endTime.toISOString(),
      })),
    }, enrichAttachment);

    const normalizeResponse = (response: typeof bunResponse) => {
      const payload = JSON.parse(JSON.stringify(response));
      payload.meta.generatedAt = "<generated-at>";
      return payload;
    };
    expect(normalizeResponse(rustResponse)).toEqual(normalizeResponse(bunResponse));
    expect(rustResponse.items[0]).toMatchObject({
      allureId: "42",
      retries: [{ id: "retry" }],
      diagnostics: { failedStepName: "submit order", message: "timeout", stackTrace: "stack" },
      totalAttachments: 2,
      steps: [{ childSteps: [{ attachments: [{ id: "modern", isTrace: true, traceViewerUrl: "/synthetic/trace-viewer" }] }] }],
    });
  });
});
