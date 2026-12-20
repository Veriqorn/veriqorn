import { afterEach, describe, expect, it } from "bun:test";
import { mkdir, mkdtemp, rm, writeFile } from "fs/promises";
import { join } from "path";
import { fileURLToPath } from "url";
import type { DataSource, Repository } from "typeorm";

import { AllureImportService } from "../src/domain/allure-import";
import type { TestAttachment } from "../src/entities/test-attachment.entity";
import type { TestResult } from "../src/entities/test-result.entity";
import type { TestRun } from "../src/entities/test-run.entity";
import type { TestStep } from "../src/entities/test-step.entity";

const workspaceRoot = fileURLToPath(new URL("../../", import.meta.url));
const testOutputRoot = join(workspaceRoot, "test", "test-results");
const uuidPattern = /^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i;

let tempDirs: string[] = [];

const createTempAllureDir = async () => {
  await mkdir(testOutputRoot, { recursive: true });
  const tempDir = await mkdtemp(join(testOutputRoot, "allure-import-"));
  tempDirs.push(tempDir);
  return tempDir;
};

describe("AllureImportService", () => {
  afterEach(async () => {
    await Promise.all(tempDirs.map((dir) => rm(dir, { force: true, recursive: true })));
    tempDirs = [];
  });

  it("normalizes non-UUID Allure result identifiers before saving to the database", async () => {
    const tempDir = await createTempAllureDir();
    await writeFile(
      join(tempDir, "sample-result.json"),
      JSON.stringify({
        uuid: "single-0001",
        name: "single fixture test",
        status: "passed",
        start: 1733000000000,
        stop: 1733000001000,
      }),
      "utf8",
    );

    const savedResults: Array<Record<string, unknown>> = [];
    const service = new AllureImportService(
      {
        create: (value: Record<string, unknown>) => value,
        save: async (value: Record<string, unknown>) => {
          savedResults.push(value);
          return value;
        },
      } as unknown as Repository<TestResult>,
      {
        create: (value: Record<string, unknown>) => value,
        save: async (value: Record<string, unknown>) => value,
      } as unknown as Repository<TestStep>,
      {} as Repository<TestAttachment>,
      {
        findOne: async () => ({ id: 77 }),
      } as unknown as Repository<TestRun>,
      {
        query: async () => [],
      } as unknown as DataSource,
    );

    await service.importFromDirectory(tempDir, 77);

    expect(savedResults).toHaveLength(1);
    expect(typeof savedResults[0].uuid).toBe("string");
    expect(savedResults[0].uuid).toMatch(uuidPattern);
    expect(savedResults[0].uuid).not.toBe("single-0001");
    expect(savedResults[0].labels).toContainEqual({
      name: "allureUuid",
      value: "single-0001",
    });
  });

  it("preserves result metadata and steps with scalar transform and fallback", async () => {
    const dir = await createTempAllureDir();
    await writeFile(join(dir, "synthetic-result.json"), JSON.stringify({ uuid: "external-id", name: "", status: "", start: 1733000000000, stop: 1733000001000,
      labels: [{ name: "suite", value: "synthetic" }], testCaseId: "case-7", parameters: [{ name: "browser", value: "test" }],
      steps: [{ name: "synthetic step", status: "passed", start: 1733000000000, stop: 1733000001000 }] }), "utf8");
    const collectedInputs: Array<Record<string, unknown>> = [];
    const collect = async (mode: "remote" | "fallback") => {
      const results: Array<Record<string, unknown>> = []; const steps: Array<Record<string, unknown>> = [];
      const service = new AllureImportService(
        { create: (v: unknown) => v, save: async (v: Record<string, unknown>) => { results.push(v); return v; } } as any,
        { create: (v: unknown) => v, save: async (v: Record<string, unknown>) => { steps.push(v); return v; } } as any,
        {} as any, { findOne: async () => ({ id: 77, projectId: "project-a" }) } as any, { query: async () => [] } as any,
        undefined, undefined, async (project, inputs) => {
          collectedInputs.push(inputs[0] as unknown as Record<string, unknown>);
          if (mode === "fallback") throw new Error("unavailable");
          return inputs.map((input) => ({ filename: input.filename, uuid: input.fallbackUuid, originalUuid: "external-id", name: "synthetic", status: "unknown", testIdentity: "synthetic", labels: [{ name: "suite", value: "synthetic" }, { name: "allureUuid", value: "external-id" }, { name: "testCaseId", value: "case-7" }] }));
        },
      );
      await service.importFromDirectory(dir, 77);
      return { results, steps };
    };
    const remote = await collect("remote"); const fallback = await collect("fallback");
    expect(collectedInputs).toHaveLength(2);
    expect(collectedInputs[0]).toMatchObject({
      filename: "synthetic-result.json",
      identityContext: { labels: [{ name: "suite", value: "synthetic" }], historyId: null, fullName: null },
    });
    for (const collected of [remote, fallback]) {
      expect(collected.results).toHaveLength(1); expect(collected.results[0]!.uuid).toMatch(uuidPattern);
      expect(collected.results[0]).toMatchObject({ name: "synthetic", status: "unknown", parameters: [{ name: "browser", value: "test" }] });
      expect(collected.results[0]!.labels).toContainEqual({ name: "suite", value: "synthetic" });
      expect(collected.results[0]!.labels).toContainEqual({ name: "testCaseId", value: "case-7" });
      expect(collected.results[0]!.labels).toContainEqual({ name: "allureUuid", value: "external-id" });
      expect(collected.steps[0]).toMatchObject({ name: "synthetic step", status: "passed" });
    }
  });

  it("uses the Rust identity only while the re-read Allure file context still matches", async () => {
    const dir = await createTempAllureDir();
    const resultPath = join(dir, "identity-result.json");
    const source = {
      uuid: "11111111-1111-4111-8111-111111111111",
      name: "",
      status: "passed",
      start: 1733000000000,
      stop: 1733000001000,
      historyId: "history identity",
      labels: [{ name: "testCaseId", value: "42" }],
    };
    await writeFile(resultPath, JSON.stringify(source), "utf8");

    const observed: string[] = [];
    const saved: Array<Record<string, unknown>> = [];
    const inputs: Array<Record<string, unknown>> = [];
    const service = new AllureImportService(
      { create: (value: Record<string, unknown>) => value, save: async (value: Record<string, unknown>) => { saved.push(value); return value; } } as any,
      {} as any,
      {} as any,
      { findOne: async () => ({ id: 77, projectId: "project-a" }) } as any,
      { query: async () => [] } as any,
      undefined,
      { observe: async (_projectId: string, _testCaseId: string, identity: string) => { observed.push(identity); return { status: "claimed", ownerIdentity: identity }; } } as any,
      async (_projectId, batch) => {
        inputs.push(batch[0] as unknown as Record<string, unknown>);
        await writeFile(resultPath, JSON.stringify({ ...source, uuid: "changed-id", testCaseId: "99", historyId: "updated history identity", labels: [{ name: "new", value: { z: 1, a: 2 } }] }), "utf8");
        return batch.map((input) => ({
          filename: input.filename,
          uuid: input.uuid as string,
          name: "identity",
          status: "passed",
          testIdentity: "history identity",
          labels: [{ name: "testCaseId", value: "42" }],
        }));
      },
    );

    await service.importFromDirectory(dir, 77);

    expect(inputs[0]).toMatchObject({
      name: "",
      identityContext: { labels: [{ name: "testCaseId", value: "42" }], historyId: "history identity", fullName: null },
    });
    expect(observed).toEqual(["updated history identity"]);
    expect(saved[0]!.labels).toContainEqual({ name: "new", value: '{"z":1,"a":2}' });
    expect(saved[0]!.labels).toContainEqual({ name: "allureUuid", value: "changed-id" });
    expect(saved[0]!.labels).toContainEqual({ name: "testCaseId", value: "99" });
  });

  it("discards stale Rust labels when only testCaseId changes between reads", async () => {
    const dir = await createTempAllureDir();
    const resultPath = join(dir, "stale-result.json");
    const source = {
      uuid: "external-id", name: "same", status: "passed", start: 1733000000000, stop: 1733000001000,
      labels: [{ name: "suite", value: "first" }, { name: "feature", value: "second" }], testCaseId: "old-id",
    };
    await writeFile(resultPath, JSON.stringify(source), "utf8");
    const saved: Array<Record<string, unknown>> = [];
    const service = new AllureImportService(
      { create: (value: Record<string, unknown>) => value, save: async (value: Record<string, unknown>) => { saved.push(value); return value; } } as any,
      {} as any, {} as any, { findOne: async () => ({ id: 77, projectId: "project-a" }) } as any, { query: async () => [] } as any,
      undefined, undefined, async (_projectId, inputs) => {
        expect(inputs[0]?.syntheticLabels?.testCaseId).toBe("old-id");
        await writeFile(resultPath, JSON.stringify({ ...source, testCaseId: "new-id" }), "utf8");
        return inputs.map((input) => ({
          filename: input.filename, uuid: input.fallbackUuid, originalUuid: "external-id", name: "same", status: "passed",
          labels: [{ name: "suite", value: "first" }, { name: "feature", value: "second" }, { name: "allureUuid", value: "external-id" }, { name: "testCaseId", value: "old-id" }],
        }));
      },
    );

    await service.importFromDirectory(dir, 77);
    expect(saved).toHaveLength(1);
    expect(saved[0]!.labels).toEqual([
      { name: "suite", value: "first" }, { name: "feature", value: "second" },
      { name: "allureUuid", value: "external-id" }, { name: "testCaseId", value: "new-id" },
    ]);
  });

  it("links top-level attachments to the result saved for each source file", async () => {
    const directory = await createTempAllureDir();
    for (const name of ["first", "second"]) {
      const source = `${name}-attachment.txt`;
      await writeFile(join(directory, source), name);
      await writeFile(join(directory, `${name}-result.json`), JSON.stringify({
        uuid: "shared-external-id", name, status: "passed",
        start: 1733000000000, stop: 1733000001000,
        attachments: [{ name, source, type: "text/plain" }],
      }));
    }

    const resultIds = new Map<string, string>();
    const links = new Map<string, unknown>();
    const unexpectedLookups: unknown[] = [];
    const service = new AllureImportService(
      {
        create: (value: TestResult) => value,
        save: async (result: TestResult) => {
          resultIds.set(result.name, result.id);
          return result;
        },
        findOne: async (options: unknown) => {
          unexpectedLookups.push(options);
          return null;
        },
      } as unknown as Repository<TestResult>,
      {} as Repository<TestStep>,
      {} as Repository<TestAttachment>,
      { findOne: async () => ({ id: 77, projectId: "project-a" }) } as unknown as Repository<TestRun>,
      {
        query: async (sql: string, parameters?: unknown[]) => {
          if (sql.includes("to_regclass(")) return [{ test_attachment: "test_attachment" }];
          if (sql.includes("INSERT INTO public.test_attachment")) {
            links.set(String(parameters?.[3]), parameters?.[5]);
          }
          return [];
        },
      } as unknown as DataSource,
    );

    await service.importFromDirectory(directory, 77);

    expect(unexpectedLookups).toHaveLength(0);
    expect(resultIds.size).toBe(2);
    expect(links).toEqual(new Map([
      ["first-attachment.txt", resultIds.get("first")],
      ["second-attachment.txt", resultIds.get("second")],
    ]));
  });

});
