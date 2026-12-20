import { describe, expect, it } from "bun:test";
import { fileURLToPath } from "url";
import path from "path";

import type { AppServices } from "../src/services";
import { parseTraceToken } from "../src/services";
import {
  createMockRun,
  createProjectScopedServices,
  createTestApp,
  createTestConfig,
  defaultAuthUser,
} from "./test-helpers";

const authHeaders = (headers: Record<string, string> = {}) => ({
  Authorization: "Bearer test-token",
  Origin: "http://localhost:3000",
  ...headers,
});

const workspaceRoot = fileURLToPath(new URL("../../", import.meta.url));
const allureFixtureDir = fileURLToPath(new URL("../../test-data/allure-fixtures/status-donut/", import.meta.url));
const allureFixturePath = path.relative(workspaceRoot, allureFixtureDir).split(path.sep).join("/");
type ResultAttachmentEnrichment = NonNullable<
  Parameters<AppServices["testResultsQuery"]["getResultsForRunFromSnapshot"]>[2]
>;

describe("backend core route regressions", () => {
  it("uses Bun with writes disabled and never retries in Bun after Rust dispatch fails", async () => {
    let bunCalls = 0; let rustCalls = 0;
    const services = createProjectScopedServices({
      testCaseIds: { reserve: async () => { bunCalls++; return { testCaseId: "1" }; } } as unknown as AppServices["testCaseIds"],
      rustRuns: { reserveTestCaseId: async () => { rustCalls++; throw new Error("ambiguous failure"); } } as unknown as AppServices["rustRuns"],
    }, "project-a");
    const makeRequest = () => new Request("http://localhost/api/v1/projects/project-a/test-case-ids/reservations", { method: "POST", headers: authHeaders({ "Content-Type": "application/json" }), body: JSON.stringify({ testIdentity: "identity" }) });
    const disabled = createTestApp({ services: { ...services, config: createTestConfig({ rustWritesEnabled: false }) } });
    expect((await disabled.handle(makeRequest())).status).toBe(200);
    const enabled = createTestApp({ services: { ...services, config: createTestConfig({ rustWritesEnabled: true }) } });
    const malformed = await enabled.handle(new Request("http://localhost/api/v1/projects/project-a/test-case-ids/reservations", { method: "POST", headers: authHeaders({ "Content-Type": "application/json" }), body: JSON.stringify({ testIdentity: "" }) }));
    expect(malformed.status).toBe(400);
    let requiredRoles: string[] | undefined;
    const denied = createTestApp({ services: { ...services, config: createTestConfig({ rustWritesEnabled: true }), projectAccess: { hasProjectAccess: async (_userId: string, _projectId: string, roles: string[]) => { requiredRoles = roles; return false; } } as unknown as AppServices["projectAccess"] } });
    expect((await denied.handle(makeRequest())).status).toBe(403);
    expect(requiredRoles).toEqual(["owner", "maintainer"]);
    expect(rustCalls).toBe(0);
    expect((await enabled.handle(makeRequest())).status).toBe(500);
    expect(bunCalls).toBe(1);
    expect(rustCalls).toBe(1);
  });
  it("validates registry access and status before Rust and falls back to Bun", async () => {
    let rustCalls = 0; let bunCalls = 0;
    const services = createProjectScopedServices({
      rustRuns: { getTestCaseIds: async () => { rustCalls++; return undefined; } } as unknown as AppServices["rustRuns"],
      testCaseIds: { list: async () => { bunCalls++; return [{ id: "fallback" }]; } } as unknown as AppServices["testCaseIds"],
    }, "project-a");
    const app = createTestApp({ services });
    const invalid = await app.handle(new Request("http://localhost/api/v1/projects/project-a/test-case-ids?status=bad", { headers: authHeaders() }));
    expect(invalid.status).toBe(400);
    expect(rustCalls).toBe(0);
    const valid = await app.handle(new Request("http://localhost/api/v1/projects/project-a/test-case-ids?status=claimed", { headers: authHeaders() }));
    expect(valid.status).toBe(200);
    expect(rustCalls).toBe(1);
    expect(bunCalls).toBe(1);
    const denied = createTestApp({ services: { ...services, projectAccess: { hasProjectAccess: async () => false } as unknown as AppServices["projectAccess"] } });
    const response = await denied.handle(new Request("http://localhost/api/v1/projects/project-a/test-case-ids", { headers: authHeaders() }));
    expect(response.status).toBe(403);
    expect(rustCalls).toBe(1);
  });
  it("persists and retrieves generic settings through the normalized API", async () => {
    const values = new Map<string, string>();
    const app = createTestApp({
      services: {
        settings: {
          get: async (key: string) => values.get(key) ?? null,
          set: async (key: string, value: string) => { values.set(key, value); },
        } as unknown as AppServices["settings"],
      },
    });

    const saveResponse = await app.handle(
      new Request("http://localhost/api/v1/settings/coverageEvidenceConfig", {
        method: "PUT",
        headers: authHeaders({ "Content-Type": "application/json" }),
        body: JSON.stringify({ value: { includeIndexedTestSources: true } }),
      }),
    );
    const readResponse = await app.handle(
      new Request("http://localhost/api/v1/settings/coverageEvidenceConfig", { headers: authHeaders() }),
    );
    const payload = await readResponse.json();

    expect(saveResponse.status).toBe(200);
    expect(readResponse.status).toBe(200);
    expect(payload).toMatchObject({
      success: true,
      data: { key: "coverageEvidenceConfig", value: { includeIndexedTestSources: true } },
    });
  });

  it("keeps branding logo authorization in Bun and falls back when the Rust read is unavailable", async () => {
    let bunCalls = 0;
    let rustCalls = 0;
    const settings = {
      get: async (key: string) => {
        expect(key).toBe("logo");
        bunCalls++;
        return "bun-logo";
      },
    } as unknown as AppServices["settings"];
    const services = createProjectScopedServices({
      settings,
      rustRuns: {
        getBrandingLogoSetting: async () => {
          rustCalls++;
          return "rust-logo";
        },
      } as unknown as AppServices["rustRuns"],
    }, "project-a");
    const enabled = createTestApp({
      services: {
        ...services,
        config: createTestConfig({ rustSettingsBrandingLogoReadEnabled: true }),
      },
    });

    const unauthorized = await enabled.handle(new Request("http://localhost/api/v1/settings/branding/logo"));
    expect(unauthorized.status).toBe(401);
    expect(rustCalls).toBe(0);
    expect(bunCalls).toBe(0);

    const rustResponse = await enabled.handle(
      new Request("http://localhost/api/v1/settings/branding/logo", { headers: authHeaders() }),
    );
    expect(rustResponse.status).toBe(200);
    expect(await rustResponse.json()).toMatchObject({ success: true, data: { value: "rust-logo" } });
    expect(rustCalls).toBe(1);
    expect(bunCalls).toBe(0);

    const fallback = createTestApp({
      services: {
        ...services,
        rustRuns: { getBrandingLogoSetting: async () => undefined } as unknown as AppServices["rustRuns"],
        config: createTestConfig({ rustSettingsBrandingLogoReadEnabled: true }),
      },
    });
    const fallbackResponse = await fallback.handle(
      new Request("http://localhost/api/v1/settings/branding/logo", { headers: authHeaders() }),
    );
    expect(fallbackResponse.status).toBe(200);
    expect(await fallbackResponse.json()).toMatchObject({ success: true, data: { value: "bun-logo" } });
    expect(bunCalls).toBe(1);

    const cleared = createTestApp({
      services: {
        ...services,
        rustRuns: { getBrandingLogoSetting: async () => null } as unknown as AppServices["rustRuns"],
        config: createTestConfig({ rustSettingsBrandingLogoReadEnabled: true }),
      },
    });
    const clearedResponse = await cleared.handle(
      new Request("http://localhost/api/v1/settings/branding/logo", { headers: authHeaders() }),
    );
    expect(clearedResponse.status).toBe(200);
    expect(await clearedResponse.json()).toMatchObject({ success: true, data: { value: null } });
    expect(bunCalls).toBe(1);
  });

  it("does not expose platform update status to non-admin users", async () => {
    const app = createTestApp({
      auth: { verify: async () => ({ ...defaultAuthUser, role: "user" }) },
      services: {
        platformUpdate: { getStatus: async () => ({}) } as unknown as AppServices["platformUpdate"],
      },
    });

    const response = await app.handle(new Request("http://localhost/api/v1/platform-update/status", { headers: authHeaders() }));
    expect(response.status).toBe(403);
  });

  it("returns update status only through the isolated update service", async () => {
    const app = createTestApp({
      services: {
        platformUpdate: {
          getStatus: async () => ({
            configured: true,
            currentVersion: "v1.0.0",
            latestVersion: "v1.1.0",
            updateAvailable: true,
            releaseNotesUrl: null,
            job: null,
          }),
        } as unknown as AppServices["platformUpdate"],
      },
    });

    const response = await app.handle(new Request("http://localhost/api/v1/platform-update/status", { headers: authHeaders() }));
    const payload = await response.json();
    expect(response.status).toBe(200);
    expect(payload.data).toMatchObject({ currentVersion: "v1.0.0", updateAvailable: true });
  });

  it("keeps the root legacy auth login route as a target-stack adapter", async () => {
    const app = createTestApp();

    const response = await app.handle(
      new Request("http://localhost/auth/login", {
        method: "POST",
        headers: {
          ...authHeaders({
            "Content-Type": "application/json",
          }),
        },
        body: JSON.stringify({
          email: "admin@example.com",
          password: "admin123",
        }),
      }),
    );
    const payload = await response.json();

    expect(response.status).toBe(200);
    expect(response.headers.get("deprecation")).toBe("true");
    expect(response.headers.get("x-veriqorn-canonical-route")).toBe("/api/v1/auth/session");
    expect(response.headers.get("set-cookie")).toContain("auth_token=");
    expect(payload).toMatchObject({
      success: true,
      data: {
        user: {
          email: "admin@example.com",
        },
      },
    });
  });

  it("serves the compatibility profile route with deprecation headers", async () => {
    const app = createTestApp({
      auth: {
        verify: async () => ({
          ...defaultAuthUser,
          role: "user",
          sub: "42",
        }),
      },
    });

    const response = await app.handle(
      new Request("http://localhost/api/v1/profile", {
        headers: authHeaders(),
      }),
    );
    const payload = await response.json();

    expect(response.status).toBe(200);
    expect(response.headers.get("deprecation")).toBe("true");
    expect(response.headers.get("x-veriqorn-canonical-route")).toBe("/me");
    expect(response.headers.get("link")).toContain("</me>; rel=\"successor-version\"");
    expect(payload).toMatchObject({
      success: true,
      data: {
        email: "admin@example.com",
        id: "42",
        name: "Admin",
        role: "user",
      },
    });
  });

  it("lists API keys for the authenticated user", async () => {
    const app = createTestApp({
      services: {
        profile: {
          listApiKeys: async (user: Parameters<AppServices["profile"]["listApiKeys"]>[0]) => [
            {
              id: "key-1",
              name: `default-${user.sub}`,
            },
          ],
        } as unknown as AppServices["profile"],
      },
    });

    const response = await app.handle(
      new Request("http://localhost/api/v1/me/api-keys", {
        headers: authHeaders(),
      }),
    );
    const payload = await response.json();

    expect(response.status).toBe(200);
    expect(payload).toMatchObject({
      success: true,
      data: [{ id: "key-1", name: "default-1" }],
    });
  });

  it("forwards project list queries to the projects service", async () => {
    let capturedIncludeArchived: boolean | undefined;

    const app = createTestApp({
      services: {
        projects: {
          listProjects: async (includeArchived?: boolean) => {
            capturedIncludeArchived = includeArchived;
            return [{ id: "default", isArchived: false, name: "Default" }];
          },
        } as AppServices["projects"],
      },
    });

    const response = await app.handle(
      new Request("http://localhost/api/v1/projects?includeArchived=true", {
        headers: authHeaders(),
      }),
    );
    const payload = await response.json();

    expect(response.status).toBe(200);
    expect(capturedIncludeArchived).toBe(true);
    expect(payload).toMatchObject({
      success: true,
      data: [{ id: "default", isArchived: false, name: "Default" }],
    });
  });

  it("normalizes dashboard metric filters and project access before invoking the service", async () => {
    let capturedArgs:
      | {
          filters: Record<string, unknown>;
          forceRefresh: boolean | undefined;
          projectId: string;
          userId: string;
        }
      | undefined;

    const app = createTestApp({
      auth: {
        verify: async () => ({
          ...defaultAuthUser,
          sub: "7",
        }),
      },
      services: createProjectScopedServices({
        dashboard: {
          getDashboardMetrics: async (userId, projectId, filters, forceRefresh) => {
            capturedArgs = { filters, forceRefresh, projectId, userId };
            return { summary: { totalRuns: 4 } };
          },
        } as AppServices["dashboard"],
      }, "resolved-project"),
    });

    const response = await app.handle(
      new Request(
        "http://localhost/api/v1/projects/default/dashboard-metrics?branch=main&environment=ci&status=failed&tags=smoke,fast&refresh=force",
        {
          headers: authHeaders(),
        },
      ),
    );
    const payload = await response.json();

    expect(response.status).toBe(200);
    expect(capturedArgs).toEqual({
      filters: {
        branch: "main",
        dateFrom: undefined,
        dateTo: undefined,
        environment: "ci",
        status: "failed",
        tags: ["smoke", "fast"],
      },
      forceRefresh: true,
      projectId: "resolved-project",
      userId: "7",
    });
    expect(payload).toMatchObject({
      success: true,
      data: {
        summary: {
          totalRuns: 4,
        },
      },
    });
  });

  it("returns the normalized runs list and forwards list filters", async () => {
    let capturedOptions: Record<string, unknown> | undefined;

    const app = createTestApp({
      services: createProjectScopedServices({
        runs: {
          getTestRuns: async (options) => {
            capturedOptions = options as Record<string, unknown>;
            return {
              items: [createMockRun({ id: 205, name: "Failure Run", status: "failed" })],
              limit: 10,
              page: 2,
              total: 1,
            };
          },
        } as AppServices["runs"],
      }, "resolved-project"),
    });

    const response = await app.handle(
      new Request(
        "http://localhost/api/v1/projects/default/runs?page=2&limit=10&status=failed&search=checkout&sortBy=startTime&sortOrder=asc",
        {
          headers: authHeaders(),
        },
      ),
    );
    const payload = await response.json();

    expect(response.status).toBe(200);
    expect(capturedOptions).toEqual({
      dateFrom: undefined,
      dateTo: undefined,
      limit: 10,
      page: 2,
      projectId: "resolved-project",
      search: "checkout",
      sortBy: "startTime",
      sortOrder: "asc",
      status: "failed",
    });
    expect(payload).toMatchObject({
      success: true,
      data: {
        items: [{ id: 205, name: "Failure Run", status: "failed" }],
        limit: 10,
        page: 2,
        total: 1,
      },
    });
  });

  it("uses the optional Rust reader only after project access is resolved", async () => {
    let rustArgs: [number | string, string] | undefined;
    let bunCalled = false;
    const app = createTestApp({
      services: createProjectScopedServices({
        rustRuns: {
          getTestRun: async (id: number | string, projectId: string) => {
            rustArgs = [id, projectId];
            return createMockRun({ id: 101, projectId: "resolved-project" }) as never;
          },
        } as unknown as AppServices["rustRuns"],
        runs: {
          getTestRun: async () => {
            bunCalled = true;
            return createMockRun();
          },
        } as unknown as AppServices["runs"],
      }, "resolved-project"),
    });

    const response = await app.handle(
      new Request("http://localhost/api/v1/projects/default/runs/101", { headers: authHeaders() }),
    );
    const payload = await response.json();

    expect(response.status).toBe(200);
    expect(rustArgs).toEqual(["101", "resolved-project"]);
    expect(bunCalled).toBe(false);
    expect(payload.data.id).toBe(101);
  });

  it("uses the Rust reader for filtered project run lists with the Bun fallback retained", async () => {
    let captured: { projectId: string; search?: string; page?: number } | undefined;
    let bunCalled = false;
    const app = createTestApp({
      services: createProjectScopedServices({
        rustRuns: {
          getTestRuns: async (projectId: string, options: { search?: string; page?: number }) => {
            captured = { projectId, search: options.search, page: options.page };
            return { items: [createMockRun({ projectId: "resolved-project" })] as never[], total: 1, page: 1, limit: 10 };
          },
        } as unknown as AppServices["rustRuns"],
        runs: {
          getTestRuns: async () => {
            bunCalled = true;
            return { items: [], total: 0, page: 1, limit: 10 };
          },
        } as unknown as AppServices["runs"],
      }, "resolved-project"),
    });

    const response = await app.handle(
      new Request("http://localhost/api/v1/projects/default/runs?page=1&search=smoke", { headers: authHeaders() }),
    );
    const payload = await response.json();

    expect(response.status).toBe(200);
    expect(captured).toEqual({ projectId: "resolved-project", search: "smoke", page: 1 });
    expect(bunCalled).toBe(false);
    expect(payload.data.items).toHaveLength(1);
  });

  it("serves Rust result snapshots through the public route and falls back to Bun", async () => {
    const snapshot = {
      runId: 205,
      projectId: "resolved-project",
      results: [],
      steps: [],
      attachments: [],
      history: [],
    };
    const rustBody = {
      items: [{ id: "rust-result", labels: [{ name: "suite", value: "checkout" }] }],
      total: 1,
      meta: { runId: "205", generatedAt: "2026-12-17T00:00:00.000Z", totalResults: 1 },
    };
    const bunBody = {
      items: [{ id: "rust-result", labels: [{ name: "suite", value: "checkout" }] }],
      total: 1,
      meta: { runId: "205", generatedAt: "2026-12-17T00:00:01.000Z", totalResults: 1 },
    };
    const calls: string[] = [];
    let traceEnrichment: ReturnType<ResultAttachmentEnrichment> | undefined;
    const makeApp = (rustSnapshot: typeof snapshot | undefined) => createTestApp({
      config: { rustRunResultsEnabled: true },
      services: createProjectScopedServices({
        runs: {
          getTestRun: async (runId: number | string, projectId?: string) => {
            calls.push(`run:${String(runId)}:${projectId}`);
            return createMockRun({ id: Number(runId), projectId });
          },
        } as unknown as AppServices["runs"],
        rustRuns: {
          getResultsSnapshot: async (projectId: string, runId: number | string) => {
            calls.push(`rust:${String(runId)}:${projectId}`);
            return rustSnapshot;
          },
        } as unknown as AppServices["rustRuns"],
        testResultsQuery: {
          getResultsForRunFromSnapshot: async (
            runId: number,
            received: typeof snapshot,
            enrichAttachment: ResultAttachmentEnrichment,
          ) => {
            expect(received).toBe(snapshot);
            calls.push(`assemble-rust:${runId}`);
            traceEnrichment = enrichAttachment({
              id: "trace-attachment",
              name: "trace",
              type: "application/zip",
              source: "trace.zip",
              stepId: "step-1",
            }, runId);
            return rustBody;
          },
          getResultsForRun: async (runId: number, projectId: string) => {
            calls.push(`bun:${runId}:${projectId}`);
            return bunBody;
          },
        } as unknown as AppServices["testResultsQuery"],
      }, "resolved-project"),
    });

    const rustResponse = await makeApp(snapshot).handle(
      new Request("http://localhost/api/v1/projects/default/runs/205/results", { headers: authHeaders() }),
    );
    const rustPayload = await rustResponse.json();
    const fallbackResponse = await makeApp(undefined).handle(
      new Request("http://localhost/api/v1/projects/default/runs/205/results", { headers: authHeaders() }),
    );
    const fallbackPayload = await fallbackResponse.json();

    expect(rustResponse.status).toBe(200);
    expect(rustPayload).toMatchObject({ success: true, data: rustBody });
    expect(traceEnrichment?.isTrace).toBe(true);
    const traceToken = decodeURIComponent(
      new URL(traceEnrichment?.traceAssetUrl ?? "http://localhost/").pathname.split("/").pop() ?? "",
    );
    expect(parseTraceToken(createTestConfig(), traceToken)).toMatchObject({
      runId: 205,
      attachmentId: "trace-attachment",
      projectId: "resolved-project",
      userId: defaultAuthUser.sub,
    });
    expect(fallbackResponse.status).toBe(200);
    expect(fallbackPayload).toMatchObject({ success: true, data: bunBody });
    const normalizeGeneratedAt = (payload: { data: { meta: Record<string, unknown> } }) => ({
      ...payload,
      timestamp: "<response-timestamp>",
      data: {
        ...payload.data,
        meta: { ...payload.data.meta, generatedAt: "<generated-at>" },
      },
    });
    expect(normalizeGeneratedAt(rustPayload)).toEqual(normalizeGeneratedAt(fallbackPayload));
    expect(calls).toEqual([
      "run:205:resolved-project",
      "rust:205:resolved-project",
      "assemble-rust:205",
      "run:205:resolved-project",
      "rust:205:resolved-project",
      "bun:205:resolved-project",
    ]);
  });

  it("does not call the Rust reader when project access is denied", async () => {
    let rustCalled = false;
    const app = createTestApp({
      services: createProjectScopedServices({
        projectAccess: { hasProjectAccess: async () => false } as unknown as AppServices["projectAccess"],
        rustRuns: {
          getTestRun: async () => {
            rustCalled = true;
            return createMockRun() as never;
          },
          getResultsSnapshot: async () => {
            rustCalled = true;
            return undefined;
          },
        } as unknown as AppServices["rustRuns"],
      }, "resolved-project"),
    });

    const response = await app.handle(
      new Request("http://localhost/api/v1/projects/default/runs/101", { headers: authHeaders() }),
    );

    expect(response.status).toBe(403);
    const resultsResponse = await app.handle(
      new Request("http://localhost/api/v1/projects/default/runs/101/results", { headers: authHeaders() }),
    );

    expect(resultsResponse.status).toBe(403);
    expect(rustCalled).toBe(false);
  });

  it("keeps the root legacy test-results run route as a project-scoped adapter", async () => {
    let capturedRunLookup: { projectId: string | undefined; runId: number | string } | undefined;
    let capturedResultsRunId: number | undefined;

    const app = createTestApp({
      services: createProjectScopedServices({
        runs: {
          getTestRun: async (
            runId: Parameters<AppServices["runs"]["getTestRun"]>[0],
            projectId: Parameters<AppServices["runs"]["getTestRun"]>[1],
          ) => {
            capturedRunLookup = { projectId, runId };
            return createMockRun({ id: Number(runId), projectId });
          },
        } as unknown as AppServices["runs"],
        testResultsQuery: {
          getResultsForRun: async (runId: number) => {
            capturedResultsRunId = runId;
            return { results: [] };
          },
        } as unknown as AppServices["testResultsQuery"],
      }, "resolved-project"),
    });

    const response = await app.handle(
      new Request("http://localhost/test-results/run/205?projectId=default", {
        headers: authHeaders(),
      }),
    );
    const payload = await response.json();

    expect(response.status).toBe(200);
    expect(response.headers.get("deprecation")).toBe("true");
    expect(response.headers.get("x-veriqorn-canonical-route")).toBe("/api/v1/projects/:projectId/runs/:runId/results");
    expect(capturedRunLookup).toEqual({ projectId: "resolved-project", runId: "205" });
    expect(capturedResultsRunId).toBe(205);
    expect(payload).toMatchObject({
      success: true,
      data: {
        results: [],
      },
    });
  });

  it("does not expose Enterprise connector or repository diagnostics in Community mode", async () => {
    const app = createTestApp();
    const connectorResponse = await app.handle(
      new Request("http://localhost/api/v1/ai/connectors/types", {
        headers: authHeaders(),
      }),
    );
    const connectorPayload = await connectorResponse.json();

    const repositoryResponse = await app.handle(
      new Request("http://localhost/api/v1/ai/repositories/test-connections", {
        method: "POST",
        headers: {
          ...authHeaders({
            "Content-Type": "application/json",
          }),
        },
        body: JSON.stringify({ localPath: allureFixturePath }),
      }),
    );
    const repositoryPayload = await repositoryResponse.json();

    expect(connectorResponse.status).toBe(404);
    expect(connectorPayload).toMatchObject({ success: false, error: { code: "NOT_FOUND" } });
    expect(repositoryResponse.status).toBe(404);
    expect(repositoryPayload).toMatchObject({
      success: false,
      error: { code: "NOT_FOUND" },
    });
  });

  it("imports allure results from a directory path through the normalized route", async () => {
    let capturedDiagnosticsKey: string | undefined;
    let capturedImportPayload: Record<string, unknown> | undefined;
    let createdRunInput: { body: Record<string, unknown>; projectId: string | undefined } | undefined;
    let completedRun: { projectId: string | undefined; runId: number | string } | undefined;

    const finishedRun = createMockRun({
      id: 501,
      name: "Directory Import",
      projectId: "resolved-project",
      tags: ["smoke", "ci"],
    });

    const app = createTestApp({
      config: createTestConfig({
        workspaceRoot,
      }),
      services: createProjectScopedServices({
        runs: {
          completeTestRun: async (
            runId: Parameters<AppServices["runs"]["completeTestRun"]>[0],
            projectId: Parameters<AppServices["runs"]["completeTestRun"]>[1],
          ) => {
            completedRun = { projectId, runId };
            return finishedRun;
          },
          createTestRun: async (
            body: Parameters<AppServices["runs"]["createTestRun"]>[0],
            projectId: Parameters<AppServices["runs"]["createTestRun"]>[1],
          ) => {
            createdRunInput = { body: body as Record<string, unknown>, projectId };
            return createMockRun({
              id: 501,
              name: "Directory Import",
              projectId,
              status: "running",
              endTime: null,
            });
          },
        } as unknown as AppServices["runs"],
        uploadOrchestration: {
          createDiagnostics: (key: string) => {
            capturedDiagnosticsKey = key;
            return { key };
          },
          importFromDirectory: async (
            payload: Parameters<AppServices["uploadOrchestration"]["importFromDirectory"]>[0],
          ) => {
            capturedImportPayload = payload as unknown as Record<string, unknown>;
          },
        } as unknown as AppServices["uploadOrchestration"],
      }, "resolved-project"),
    });

    const response = await app.handle(
      new Request("http://localhost/api/v1/projects/default/imports/allure-jobs", {
        method: "POST",
        headers: {
          ...authHeaders({
            "Content-Type": "application/json",
          }),
        },
        body: JSON.stringify({
          run: {
            branch: "main",
            environment: "ci",
            runName: "Directory Import",
            tags: ["smoke", "ci"],
          },
          source: {
            directoryPath: allureFixturePath,
            kind: "directory_path",
          },
        }),
      }),
    );
    const payload = await response.json();

    expect(response.status).toBe(200);
    expect(createdRunInput).toEqual({
      body: {
        branch: "main",
        environment: "ci",
        name: "Directory Import [main]",
        tags: ["smoke", "ci"],
      },
      projectId: "resolved-project",
    });
    expect(capturedDiagnosticsKey).toBe("backend/imports/allure-jobs/directory-path");
    expect(capturedImportPayload).toMatchObject({
      directoryPath: path.resolve(workspaceRoot, allureFixturePath),
      source: "path",
      testRunId: 501,
    });
    expect(completedRun).toEqual({
      projectId: "resolved-project",
      runId: 501,
    });
    expect(payload).toMatchObject({
      success: true,
      data: {
        job: {
          merged: false,
          sourceKind: "directory_path",
          status: "completed",
        },
        message: "Test results imported successfully",
        testRun: {
          id: 501,
          name: "Directory Import",
          projectId: "resolved-project",
        },
      },
    });
  });

  it("marks newly created import runs as failed when the import pipeline fails", async () => {
    let failedRun: { projectId: string | undefined; runId: number | string } | undefined;
    let completedRunCalled = false;

    const app = createTestApp({
      config: createTestConfig({
        workspaceRoot,
      }),
      services: createProjectScopedServices({
        runs: {
          completeTestRun: async () => {
            completedRunCalled = true;
            return createMockRun({ id: 504 });
          },
          createTestRun: async () =>
            createMockRun({
              id: 504,
              name: "Broken Import",
              projectId: "resolved-project",
              status: "running",
              endTime: null,
            }),
          failTestRun: async (
            runId: Parameters<AppServices["runs"]["failTestRun"]>[0],
            projectId: Parameters<AppServices["runs"]["failTestRun"]>[1],
          ) => {
            failedRun = { projectId, runId };
            return createMockRun({
              id: Number(runId),
              name: "Broken Import",
              projectId,
              status: "failed",
            });
          },
        } as unknown as AppServices["runs"],
        uploadOrchestration: {
          createDiagnostics: (key: string) => ({ key }),
          importFromDirectory: async () => {
            throw new Error("invalid allure payload");
          },
        } as unknown as AppServices["uploadOrchestration"],
      }, "resolved-project"),
    });

    const response = await app.handle(
      new Request("http://localhost/api/v1/projects/default/imports/allure-jobs", {
        method: "POST",
        headers: {
          ...authHeaders({
            "Content-Type": "application/json",
          }),
        },
        body: JSON.stringify({
          run: {
            runName: "Broken Import",
          },
          source: {
            directoryPath: allureFixturePath,
            kind: "directory_path",
          },
        }),
      }),
    );
    const payload = await response.json();

    expect(response.status).toBe(500);
    expect(completedRunCalled).toBe(false);
    expect(failedRun).toEqual({
      projectId: "resolved-project",
      runId: 504,
    });
    expect(payload).toMatchObject({
      success: false,
      error: {
        code: "INTERNAL_ERROR",
        message: "invalid allure payload",
      },
    });
  });

  it("keeps the legacy path import adapter live with deprecation headers", async () => {
    let capturedDiagnosticsKey: string | undefined;

    const app = createTestApp({
      config: createTestConfig({
        workspaceRoot,
      }),
      services: createProjectScopedServices({
        runs: {
          completeTestRun: async () =>
            createMockRun({
              id: 502,
              name: "Legacy Path Import",
              projectId: "resolved-project",
            }),
          createTestRun: async () =>
            createMockRun({
              id: 502,
              name: "Legacy Path Import",
              projectId: "resolved-project",
              status: "running",
              endTime: null,
            }),
        } as unknown as AppServices["runs"],
        uploadOrchestration: {
          createDiagnostics: (key: string) => {
            capturedDiagnosticsKey = key;
            return { key };
          },
          importFromDirectory: async () => undefined,
        } as unknown as AppServices["uploadOrchestration"],
      }, "resolved-project"),
    });

    const response = await app.handle(
      new Request("http://localhost/api/v1/projects/default/imports/allure/path", {
        method: "POST",
        headers: {
          ...authHeaders({
            "Content-Type": "application/json",
          }),
        },
        body: JSON.stringify({
          directoryPath: allureFixturePath,
          runName: "Legacy Path Import",
        }),
      }),
    );
    const payload = await response.json();

    expect(response.status).toBe(200);
    expect(response.headers.get("deprecation")).toBe("true");
    expect(response.headers.get("x-veriqorn-canonical-route")).toBe("/:projectId/imports/allure-jobs");
    expect(capturedDiagnosticsKey).toBe("backend/imports/path");
    expect(payload).toMatchObject({
      success: true,
      data: {
        job: {
          merged: false,
          sourceKind: "directory_path",
          status: "completed",
        },
        message: "Test results imported successfully",
      },
    });
  });

  it("keeps the root legacy upload-from-path route as a target-stack import adapter", async () => {
    let capturedDiagnosticsKey: string | undefined;
    let capturedImportPayload: Record<string, unknown> | undefined;

    const app = createTestApp({
      config: createTestConfig({
        workspaceRoot,
      }),
      services: createProjectScopedServices({
        runs: {
          completeTestRun: async () =>
            createMockRun({
              id: 503,
              name: "Root Legacy Import",
              projectId: "resolved-project",
            }),
          createTestRun: async () =>
            createMockRun({
              id: 503,
              name: "Root Legacy Import",
              projectId: "resolved-project",
              status: "running",
              endTime: null,
            }),
        } as unknown as AppServices["runs"],
        uploadOrchestration: {
          createDiagnostics: (key: string) => {
            capturedDiagnosticsKey = key;
            return { key };
          },
          importFromDirectory: async (
            payload: Parameters<AppServices["uploadOrchestration"]["importFromDirectory"]>[0],
          ) => {
            capturedImportPayload = payload as unknown as Record<string, unknown>;
          },
        } as unknown as AppServices["uploadOrchestration"],
      }, "resolved-project"),
    });

    const response = await app.handle(
      new Request("http://localhost/upload/allure-results-from-path", {
        method: "POST",
        headers: {
          ...authHeaders({
            "Content-Type": "application/json",
          }),
        },
        body: JSON.stringify({
          directoryPath: allureFixturePath,
          projectId: "default",
          runName: "Root Legacy Import",
        }),
      }),
    );
    const payload = await response.json();

    expect(response.status).toBe(200);
    expect(response.headers.get("deprecation")).toBe("true");
    expect(response.headers.get("x-veriqorn-canonical-route")).toBe("/api/v1/projects/:projectId/imports/allure-jobs");
    expect(capturedDiagnosticsKey).toBe("backend/legacy-root/upload-from-path");
    expect(capturedImportPayload).toMatchObject({
      directoryPath: path.resolve(workspaceRoot, allureFixturePath),
      source: "from-path",
      testRunId: 503,
    });
    expect(payload).toMatchObject({
      success: true,
      data: {
        job: {
          sourceKind: "directory_path",
          status: "completed",
        },
      },
    });
  });
});

describe("legacy upload aliases", () => {
  // An anonymous sweep of every route found these three decoding the body
  // before authenticating, which surfaced a 500 to a caller with no
  // credentials. The guard has to run first.
  const legacyUploadPaths = [
    "/upload/allure-results",
    "/upload/allure-results-multiple",
    "/upload/ci/allure-results",
  ];

  for (const path of legacyUploadPaths) {
    it(`refuses ${path} without credentials before reading the body`, async () => {
      const app = createTestApp();
      const response = await app.handle(
        new Request(`http://localhost${path}`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: "{}",
        }),
      );

      expect(response.status).toBe(401);
      const payload = (await response.json()) as { error?: { code?: string } };
      expect(payload.error?.code).toBe("AUTH_REQUIRED");
    });
  }

  it("answers a malformed upload from an authenticated caller with a validation error", async () => {
    const app = createTestApp();
    const response = await app.handle(
      new Request("http://localhost/upload/allure-results", {
        method: "POST",
        headers: authHeaders({ "Content-Type": "multipart/form-data; boundary=synthetic" }),
        body: "not a multipart body",
      }),
    );

    expect(response.status).toBe(400);
    const payload = (await response.json()) as { error?: { code?: string } };
    expect(payload.error?.code).toBe("IMPORT_VALIDATION");
  });
});
