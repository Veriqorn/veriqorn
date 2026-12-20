import { describe, expect, it } from "bun:test";

import { NotificationsNativeService } from "../src/services";
import { createMockRun } from "./test-helpers";

describe("backend notification dispatch regressions", () => {
  it("dispatches enabled run-completion rules and records delivery history", async () => {
    const originalFetch = globalThis.fetch;
    const savedDeliveries: Array<Record<string, unknown>> = [];
    const requests: Array<{ body: unknown; url: string }> = [];
    let requestedSetting: { key: string; projectId?: string } | undefined;

    globalThis.fetch = (async (input, init) => {
      requests.push({
        url: String(input),
        body: init?.body ? JSON.parse(String(init.body)) : null,
      });
      return new Response("ok", { status: 200 });
    }) as typeof fetch;

    try {
      const service = new NotificationsNativeService(
        {
          create: (record: Record<string, unknown>) => record,
          findOne: async () => null,
          save: async (record: Record<string, unknown>) => {
            savedDeliveries.push(record);
            return record;
          },
        } as any,
        {
          find: async () => [],
        } as any,
        {
          get: async (key: string, projectId?: string) => {
            requestedSetting = { key, projectId };
            return JSON.stringify({
              enabled: true,
              events: ["run-failed"],
              deliveryMode: "summary",
              deliveryDelaySeconds: 0,
              destinations: [
                {
                  enabled: true,
                  id: "webhook-primary",
                  type: "webhook",
                  url: "https://example.com/notifications",
                },
              ],
            });
          },
        } as any,
        ["example.com"],
      );

      const result = await service.dispatchRunCompleted(
        createMockRun({
          id: 42,
          name: "Checkout",
          stats: {
            broken: 0,
            failed: 1,
            passRate: 50,
            passed: 1,
            skipped: 0,
            total: 2,
          },
        }) as any,
        "resolved-project",
      );

      expect(requestedSetting).toEqual({ key: "notification:rules", projectId: "resolved-project" });
      expect(result).toMatchObject({
        failed: 0,
        sent: 1,
        skipped: 0,
      });
      expect(requests).toHaveLength(1);
      expect(requests[0]).toMatchObject({
        url: "https://example.com/notifications",
        body: {
          event: "run-failed",
          chart: {
            kind: "donut",
            mimeType: "image/svg+xml",
          },
          projectId: "resolved-project",
          run: {
            id: 42,
            name: "Checkout",
          },
        },
      });
      expect((requests[0].body as Record<string, unknown>).chart).toMatchObject({
        dataUrl: expect.stringContaining("data:image/svg+xml;base64,"),
      });
      expect(savedDeliveries[0]).toMatchObject({
        dedupeKey: "notification:resolved-project:run-failed:42:webhook-primary:summary",
        destinationId: "webhook-primary",
        destinationType: "webhook",
        event: "run-failed",
        projectId: "resolved-project",
        runId: 42,
        status: "sent",
        triggeredBy: "run-completion",
      });
    } finally {
      globalThis.fetch = originalFetch;
    }
  });
});


describe("Rust notification persistence", () => {
  it("does not retry a possibly committed write and keeps manual logging best effort", async () => {
    const originalFetch = globalThis.fetch;
    globalThis.fetch = (async () => new Response("ok", { status: 200 })) as unknown as typeof fetch;
    let writes = 0; let bunWrites = 0;
    const service = new NotificationsNativeService({
      findOne: async () => null, create: (value: unknown) => value, save: async () => { bunWrites++; },
    } as any, { find: async () => [] } as any, { get: async () => JSON.stringify({
      enabled: true, events: ["run-failed"], destinations: [{ enabled: true, id: "synthetic", type: "webhook", url: "https://example.com" }],
    }) } as any, ["example.com"], async () => { writes++; throw new Error("timeout after possible commit"); });
    try {
      await expect(service.dispatchRunCompleted(createMockRun({ id: 42, stats: { total: 1, failed: 1, passed: 0, skipped: 0, broken: 0, passRate: 0 } }) as any, "project-a")).rejects.toThrow();
      expect(writes).toBe(1); expect(bunWrites).toBe(0);
      const result = await service.dispatchTestDelivery("project-a");
      expect(result.sent).toBe(1); expect(writes).toBe(2); expect(bunWrites).toBe(0);
    } finally { globalThis.fetch = originalFetch; }
  });
});


describe("notification event selector parity", () => {
  it("uses Rust selection and falls back if it fails without sending externally", async () => {
    const saved: Array<Record<string, unknown>> = [];
    const repo = { findOne: async () => null, create: (value: Record<string, unknown>) => value,
      save: async (value: Record<string, unknown>) => { saved.push(value); return value; } };
    const settings = { get: async () => JSON.stringify({ enabled: true, events: ["run-broken", "run-failed"],
      destinations: [{ enabled: true, id: "no-url", type: "webhook" }] }) };
    const make = (selector?: ConstructorParameters<typeof NotificationsNativeService>[5]) => new NotificationsNativeService(repo as any, {} as any, settings as any, [], undefined, selector);
    const run = createMockRun({ id: 42, stats: { total: 2, failed: 1, broken: 1, passed: 0, skipped: 0, passRate: 0 } }) as any;
    await make().dispatchRunCompleted(run, "project-a");
    await make(async (project, events, failed, broken) => {
      expect({ project, events, failed, broken }).toEqual({ project: "project-a", events: ["run-broken", "run-failed"], failed: 1, broken: 1 });
      return "run-broken";
    }).dispatchRunCompleted(run, "project-a");
    await make(async () => { throw new Error("unavailable"); }).dispatchRunCompleted(run, "project-a");
    expect(saved.map((row) => row.event)).toEqual(["run-broken", "run-broken", "run-broken"]);
  });
});


describe("summary notification message", () => {
  it("preserves Bun messages on invalid Rust output and excludes per-test delivery", async () => {
    const originalFetch = globalThis.fetch; const sent: Array<Record<string, unknown>> = []; let calls = 0;
    globalThis.fetch = (async (_input: unknown, init?: RequestInit) => { sent.push(JSON.parse(String(init?.body))); return new Response("ok"); }) as unknown as typeof fetch;
    const repo = { findOne: async () => null, create: (v: unknown) => v, save: async (v: unknown) => v };
    const settings = (mode: string) => ({ get: async () => JSON.stringify({ enabled: true, events: ["run-failed"], deliveryMode: mode,
      destinations: [{ enabled: true, id: "synthetic", type: "webhook", url: "https://example.com" }] }) });
    const composer: NonNullable<ConstructorParameters<typeof NotificationsNativeService>[6]> = async () => { calls++; return { title: "invalid", message: "invalid" }; };
    const make = (mode: string, fn?: typeof composer) => new NotificationsNativeService(repo as any, { find: async () => [] } as any, settings(mode) as any, ["example.com"], undefined, undefined, fn);
    const run = createMockRun({ id: 42, name: "Тест 測試", stats: { total: 2, failed: 1, broken: 0, passed: 1, skipped: 0, passRate: 50 } }) as any;
    try {
      await make("summary").dispatchRunCompleted(run, "p");
      await make("summary", async () => ({ title: String(sent[0]!.title), message: String(sent[0]!.message) })).dispatchRunCompleted(run, "p");
      expect(sent[0]!.title).toBe("Test run failed: Тест 測試");
      expect(sent[1]!.title).toBe(sent[0]!.title); expect(sent[1]!.message).toBe(sent[0]!.message);
      await make("summary", composer).dispatchRunCompleted(run, "p");
      expect(sent[2]!.title).toBe(sent[0]!.title); expect(sent[2]!.message).toBe(sent[0]!.message); expect(calls).toBe(1);
      await make("per-test", composer).dispatchRunCompleted(run, "p"); expect(calls).toBe(1);
    } finally { globalThis.fetch = originalFetch; }
  });
});
