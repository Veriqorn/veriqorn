import "reflect-metadata";
import { afterAll, beforeAll, describe, expect, it, setSystemTime } from "bun:test";
import { createHash } from "node:crypto";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { createDataSource } from "../src/config";
import { AllureImportService, RUST_INLINE_ATTACHMENT_MAX_BYTES } from "../src/domain/allure-import";
import { TestCaseIdRegistryService } from "../src/domain/test-case-id-registry";
import { TestResultsQueryService } from "../src/domain/test-results-query";
import { TestRun } from "../src/entities/test-run.entity";
import { TestResult } from "../src/entities/test-result.entity";
import { TestStep } from "../src/entities/test-step.entity";
import { TestAttachment } from "../src/entities/test-attachment.entity";
import { TestArtifact } from "../src/entities/test-artifact.entity";
import { TestStepAttachment } from "../src/entities/test-step-attachment.entity";
import { TestCaseIdRegistry } from "../src/entities/test-case-id-registry.entity";
import { RustRunsReaderClient } from "../src/rust-runs-client";
import { createTraceToken, RunsService, type AppServices, type MinioStorageService } from "../src/services";
import { createProjectScopedServices, createTestApp, createTestConfig, defaultAuthUser } from "./test-helpers";

const databaseUrl = process.env.VERIQORN_CLEAN_SCHEMA_TEST_URL;
const rustUrl = process.env.VERIQORN_RUST_RESULTS_TEST_RUST_URL;
const token = process.env.VERIQORN_RUST_RESULTS_TEST_RUST_TOKEN;
const enabled = Boolean(databaseUrl && rustUrl && token);
describe.skipIf(!enabled)("clean bootstrap Allure result writes", () => {
  const config = createTestConfig({ databaseUrl });
  const db = createDataSource(config);
  let dir: string;
  beforeAll(async () => {
    const url = new URL(databaseUrl!); const service = new URL(rustUrl!);
    if (url.hostname !== "127.0.0.1" || url.pathname !== "/veriqorn_rust_clean_schema_test" || service.hostname !== "127.0.0.1") throw new Error("Refusing non-isolated target");
    await db.initialize(); dir = await mkdtemp(join(tmpdir(), "veriqorn-clean-allure-"));
  });
  afterAll(async () => { if (db.isInitialized) await db.destroy(); if (dir) await rm(dir, { recursive: true, force: true }); });
  it("preserves rows, nested steps and partial failures", async () => {
    const runRepo = db.getRepository(TestRun); const resultRepo = db.getRepository(TestResult);
    const runA = await runRepo.save(runRepo.create({ name: "synthetic-a", status: "running", uuid: "a", projectId: "default", startTime: new Date(), tags: [] }));
    const runB = await runRepo.save(runRepo.create({ name: "synthetic-b", status: "running", uuid: "b", projectId: "default", startTime: new Date(), tags: [] }));
    const client = new RustRunsReaderClient(rustUrl!, token!);
    let attachmentWrites = 0;
    let inlineWrites = 0;
    const attachmentSource = "step-attachment.txt";
    const fixture = {
      uuid: "legacy-id", name: "synthetic result", status: "failed", start: 1733000000000, stop: 1733000001000,
      labels: [{ name: "suite", value: "synthetic" }], parameters: [{ name: "browser", value: "offline" }],
      steps: [{
        name: "outer", status: "passed", start: 1733000000000, stop: 1733000001000,
        steps: [{
          name: "inner", status: "failed", start: 1733000000000, stop: 1733000001000,
          statusDetails: { message: "synthetic failure", trace: "synthetic stack" },
          parameters: [{ name: "browser", value: "offline" }],
          attachments: [{ name: "evidence", source: attachmentSource, type: "text/plain" }],
        }],
      }],
    };
    await writeFile(join(dir, attachmentSource), "synthetic evidence");
    await writeFile(join(dir, "synthetic-result.json"), JSON.stringify(fixture));
    const make = (rust: boolean, loseAttachmentResponse = false) => new AllureImportService(
      resultRepo, db.getRepository(TestStep), db.getRepository(TestAttachment), runRepo, db,
      undefined, undefined, undefined,
      rust ? client.createAllureResult.bind(client) : undefined,
      rust ? client.createAllureStep.bind(client) : undefined,
      rust ? async (reference) => {
        attachmentWrites++;
        const id = await client.createAllureAttachmentReference(reference);
        if (loseAttachmentResponse) throw new Error("synthetic attachment response lost after commit");
        return id;
      } : undefined,
      undefined,
      rust ? async (metadata, content) => {
        inlineWrites++;
        await client.updateAllureInlineContent(metadata, content);
      } : undefined,
    );
    await make(false).importFromDirectory(dir, runA.id); await make(true).importFromDirectory(dir, runB.id);
    const rows = await Promise.all([runA.id, runB.id].map((id) => resultRepo.findOneByOrFail({ testRunId: id })));
    expect({ ...rows[1], id: rows[0].id, uuid: rows[0].uuid, testRunId: rows[0].testRunId }).toEqual(rows[0]);
    const storedJson = await db.query(
      'SELECT labels::text, parameters::text FROM public.test_result WHERE id = ANY($1::uuid[])',
      [rows.map((row) => row.id)],
    );
    expect(storedJson).toHaveLength(2);
    expect(storedJson[0]).toEqual(storedJson[1]);
    const steps = await Promise.all(rows.map((row) => db.getRepository(TestStep).find({ where: { testResult: { id: row.id } }, relations: { parentStep: true } })));
    for (const group of steps) { expect(group.map((step) => step.name).sort()).toEqual(["inner", "outer"]); expect(group.find((step) => step.name === "inner")?.parentStep?.name).toBe("outer"); }
    const comparableSteps = (values: TestStep[]) => values.map((step) => ({
      name: step.name, status: step.status, stage: step.stage, startTime: step.startTime,
      endTime: step.endTime, statusDetails: step.statusDetails, parameters: step.parameters,
      parent: step.parentStep?.name ?? null,
    })).sort((a, b) => a.name.localeCompare(b.name));
    expect(comparableSteps(steps[1]!)).toEqual(comparableSteps(steps[0]!));
    for (const group of steps) {
      const child = group.find((step) => step.name === "inner")!;
      const attachment = await db.getRepository(TestAttachment).findOneByOrFail({
        source: attachmentSource, step: { id: child.id },
      });
      expect(attachment.name).toBe("evidence");
      expect(attachment.size).toBe(Buffer.byteLength("synthetic evidence"));
      expect(attachment.content).toEqual(Buffer.from("synthetic evidence"));
    }
    expect(attachmentWrites).toBe(1);
    expect(inlineWrites).toBe(1);
    const projects = { resolveProjectId: async (projectId?: string) => projectId ?? "default" } as AppServices["projects"];
    const resultsQuery = new TestResultsQueryService(db);
    const runReader = new RunsService(runRepo, resultRepo, projects);
    const app = (useRust: boolean) => createTestApp({
      services: createProjectScopedServices({
        projects,
        runs: runReader,
        testResultsQuery: resultsQuery,
        ...(useRust ? {
          rustRuns: {
            getResultsSnapshot: async (projectId: string, runId: number) => {
              const snapshot = await client.getResultsSnapshot(projectId, runId);
              expect(snapshot).toBeDefined();
              return snapshot;
            },
          } as RustRunsReaderClient,
        } : {}),
      }),
    });
    const send = (useRust: boolean, project = "default") => app(useRust).handle(new Request(
      `http://localhost/api/v1/projects/${project}/runs/${runB.id}/results`,
      { headers: { Authorization: "Bearer test-token" } },
    ));
    try {
      setSystemTime(new Date("2026-12-17T12:00:00Z"));
      const bunRead = await send(false);
      const rustRead = await send(true);
      expect(bunRead.status).toBe(200);
      expect(rustRead.status).toBe(200);
      expect(await rustRead.json()).toEqual(await bunRead.json());
      expect((await send(true, "other")).status).toBe(404);
    } finally {
      setSystemTime();
    }
    const legacy = await client.createAllureAttachmentReference({
      projectId: "default", runId: runB.id, resultId: rows[1]!.id,
      stepId: steps[1]!.find((step) => step.name === "inner")!.id,
      storageMode: "test_step_attachment", name: "legacy evidence",
      source: "legacy-attachment.txt", type: "text/plain",
    });
    expect(await db.getRepository(TestStepAttachment).findOneByOrFail({ id: Number(legacy) })).toMatchObject({
      name: "legacy evidence", type: "text/plain", source: "legacy-attachment.txt", content: null,
    });
    const binary = Buffer.from([0, 255, 233, 120]);
    await client.updateAllureInlineContent({
      projectId: "default", runId: runB.id, attachmentId: legacy, storageMode: "test_step_attachment",
      contentType: "application/octet-stream",
    }, binary);
    expect(await db.getRepository(TestStepAttachment).findOneByOrFail({ id: Number(legacy) })).toMatchObject({
      type: "application/octet-stream", content: `base64:${binary.toString("base64")}`,
    });
    await expect(client.updateAllureInlineContent({
      projectId: "default", runId: runA.id, attachmentId: legacy, storageMode: "test_step_attachment",
      contentType: "application/octet-stream",
    }, binary)).rejects.toThrow("Rust Allure inline content write failed");
    const failedLegacy = {
      projectId: "default", runId: runB.id, resultId: rows[0]!.id,
      stepId: steps[1]!.find((step) => step.name === "inner")!.id,
      storageMode: "test_step_attachment" as const, name: "foreign evidence",
      source: "foreign-attachment.txt", type: "text/plain",
    };
    await expect(client.createAllureAttachmentReference(failedLegacy)).rejects.toThrow("Rust Allure attachment reference write failed");
    expect(await db.getRepository(TestStepAttachment).countBy({ source: "foreign-attachment.txt" })).toBe(0);
    const runC = await runRepo.save(runRepo.create({ name: "synthetic attachment recovery", projectId: "default" }));
    await make(true, true).importFromDirectory(dir, runC.id);
    const restoredResult = await resultRepo.findOneByOrFail({ testRunId: runC.id });
    const restoredLinks = await db.getRepository(TestAttachment).findBy({ testResult: { id: restoredResult.id } });
    expect(attachmentWrites).toBe(2);
    expect(inlineWrites).toBe(2);
    expect(restoredLinks).toHaveLength(1);
    expect(restoredLinks[0]).toMatchObject({ source: attachmentSource, size: Buffer.byteLength("synthetic evidence") });
    const large = Buffer.alloc(RUST_INLINE_ATTACHMENT_MAX_BYTES + 1, 7);
    await writeFile(join(dir, attachmentSource), large);
    const largeRun = await runRepo.save(runRepo.create({ name: "synthetic large inline", projectId: "default" }));
    await make(true).importFromDirectory(dir, largeRun.id);
    expect(inlineWrites).toBe(2);
    const largeResult = await resultRepo.findOneByOrFail({ testRunId: largeRun.id });
    const largeAttachment = await db.getRepository(TestAttachment).findOneByOrFail({
      source: attachmentSource, testResult: { id: largeResult.id },
    });
    expect(largeAttachment.size).toBe(large.length);
    expect(largeAttachment.checksum).toBe(createHash("sha256").update(large).digest("hex"));
    await writeFile(join(dir, attachmentSource), "synthetic evidence");
    const foreignParent = steps[0]!.find((step) => step.name === "outer")!;
    const valid = {
      ...steps[1]![0]!, testResult: rows[1]!, parentStep: foreignParent,
    };
    for (const scope of [
      { projectId: "default", runId: runB.id }, // Foreign parent in the same project.
      { projectId: "default", runId: runA.id }, // Wrong run.
      { projectId: "other", runId: runB.id }, // Wrong project.
    ]) {
      await expect(client.createAllureStep(scope, valid)).rejects.toThrow("Rust Allure step write failed");
    }
    expect(await db.getRepository(TestStep).countBy({ testResult: { id: rows[1]!.id } })).toBe(2);
    expect(rows[1].labels).toContainEqual({ name: "allureUuid", value: "legacy-id" });
    const before = await resultRepo.countBy({ testRunId: runB.id });
    await expect(client.createAllureResult("other", { ...rows[1], id: crypto.randomUUID(), testRun: runB } as TestResult)).rejects.toThrow();
    expect(await resultRepo.countBy({ testRunId: runB.id })).toBe(before);
    await writeFile(join(dir, "synthetic-result.json"), JSON.stringify({ ...fixture, status: "unknown", testCaseId: "991" }));
    const registry = new TestCaseIdRegistryService(db.getRepository(TestCaseIdRegistry), db);
    const failed = new AllureImportService(resultRepo, db.getRepository(TestStep), db.getRepository(TestAttachment), runRepo, db, undefined, registry, undefined, client.createAllureResult.bind(client));
    await expect(failed.importFromDirectory(dir, runB.id)).rejects.toThrow();
    expect(await resultRepo.countBy({ testRunId: runB.id })).toBe(before);
    expect(await db.getRepository(TestCaseIdRegistry).findOneBy({ projectId: "default", testCaseId: "991" })).not.toBeNull();

    await writeFile(join(dir, "synthetic-result.json"), JSON.stringify({ ...fixture, name: 42, steps: [] }));
    let unexpectedWrites = 0;
    const legacyImport = new AllureImportService(
      resultRepo, db.getRepository(TestStep), db.getRepository(TestAttachment), runRepo, db,
      undefined, undefined, undefined, async () => { unexpectedWrites++; },
    );
    await legacyImport.importFromDirectory(dir, runB.id);
    expect(unexpectedWrites).toBe(0);
    expect(await resultRepo.countBy({ testRunId: runB.id, name: "42" })).toBe(1);

    await writeFile(join(dir, "synthetic-result.json"), JSON.stringify({
      ...fixture, name: "synthetic result after interrupted response",
    }));
    let dispatched = 0;
    const bunSave = resultRepo.save;
    let bunSaves = 0;
    resultRepo.save = ((...args: Parameters<typeof bunSave>) => {
      bunSaves++;
      return bunSave.apply(resultRepo, args);
    }) as typeof bunSave;
    try {
      const interrupted = new AllureImportService(
        resultRepo, db.getRepository(TestStep), db.getRepository(TestAttachment), runRepo, db,
        undefined, undefined, undefined,
        async (project, result) => {
          dispatched++;
          await client.createAllureResult(project, result);
          throw new Error("synthetic connection loss after commit");
        },
      );
      await expect(interrupted.importFromDirectory(dir, runB.id)).rejects.toThrow("synthetic connection loss after commit");
      expect(dispatched).toBe(1);
      expect(bunSaves).toBe(0);
      const committed = await resultRepo.findBy({ testRunId: runB.id, name: "synthetic result after interrupted response" });
      expect(committed).toHaveLength(1);
      expect(await db.getRepository(TestStep).countBy({ testResult: { id: committed[0]!.id } })).toBe(0);
    } finally {
      resultRepo.save = bunSave;
    }
  });

  it("keeps a committed step and continues siblings when its response is lost", async () => {
    const runs = db.getRepository(TestRun);
    const results = db.getRepository(TestResult);
    const steps = db.getRepository(TestStep);
    const run = await runs.save(runs.create({ name: "synthetic ambiguous step", projectId: "default" }));
    const client = new RustRunsReaderClient(rustUrl!, token!);
    const start = 1733000000000;
    await writeFile(join(dir, "synthetic-result.json"), JSON.stringify({
      uuid: crypto.randomUUID(), name: "synthetic step continuation", status: "passed", start, stop: start + 1000,
      steps: [
        { name: "committed parent", start, stop: start + 200, steps: [{ name: "skipped child", start, stop: start + 50 }] },
        { name: "next sibling", start: start + 200, stop: start + 300 },
      ],
    }));
    const bunSave = steps.save;
    let bunSaves = 0;
    steps.save = ((...args: Parameters<typeof bunSave>) => {
      bunSaves++;
      return bunSave.apply(steps, args);
    }) as typeof bunSave;
    try {
      const importer = new AllureImportService(
        results, steps, db.getRepository(TestAttachment), runs, db,
        undefined, undefined, undefined, undefined,
        async (scope, step) => {
          const id = await client.createAllureStep(scope, step);
          if (step.name === "committed parent") throw new Error("synthetic step response lost after commit");
          return id;
        },
      );
      await importer.importFromDirectory(dir, run.id);
      expect(bunSaves).toBe(0);
      const result = await results.findOneByOrFail({ testRunId: run.id });
      const written = await steps.find({ where: { testResult: { id: result.id } } });
      expect(written.map((step) => step.name).sort()).toEqual(["committed parent", "next sibling"]);
    } finally {
      steps.save = bunSave;
    }
  });

  it("compares object-store pointers and replaces metadata before deleting the previous object", async () => {
    const runs = db.getRepository(TestRun);
    const results = db.getRepository(TestResult);
    const steps = db.getRepository(TestStep);
    const attachments = db.getRepository(TestAttachment);
    const one = await runs.save(runs.create({ name: "synthetic pointer Bun", projectId: "default" }));
    const two = await runs.save(runs.create({ name: "synthetic pointer Rust", projectId: "default" }));
    const client = new RustRunsReaderClient(rustUrl!, token!);
    const source = "object-attachment.zip";
    const content = Buffer.from("synthetic object contents");
    const pointer = { storageType: "s3" as const, storageConnectionId: "fixture", storageBucket: "fixture-bucket", objectKey: "fixture/new-key" };
    const start = 1733000000000;
    await writeFile(join(dir, source), content);
    await writeFile(join(dir, "synthetic-result.json"), JSON.stringify({
      uuid: crypto.randomUUID(), name: "synthetic object test", status: "passed", start, stop: start + 300,
      steps: [{ name: "with object", start, stop: start + 200, attachments: [{ name: "fixture", source, type: "application/zip" }] }],
    }));
    const deleted: string[] = [];
    let previousId: string | undefined;
    let writes = 0;
    const objectStore = {
      isAvailable: async () => true,
      uploadBuffer: async (_bucket: string, _key: string, bytes: Buffer) => {
        expect(bytes).toEqual(content);
        return pointer;
      },
      deleteFile: async (_bucket: string, key: string) => {
        deleted.push(key);
        expect((await attachments.findOneByOrFail({ id: previousId! })).objectKey).toBe(pointer.objectKey);
      },
    } as unknown as MinioStorageService;
    const importer = (useRust: boolean) => new AllureImportService(
      results, steps, attachments, runs, db, objectStore, undefined, undefined, undefined, undefined, undefined,
      useRust ? async metadata => {
        writes++;
        await client.updateAllureObjectMetadata(metadata);
      } : undefined,
    );
    await importer(false).importFromDirectory(dir, one.id);
    await importer(true).importFromDirectory(dir, two.id);
    const getPointer = (runId: number) => attachments.findOneByOrFail({ source, testResult: { testRunId: runId } });
    const [bun, rust] = await Promise.all([getPointer(one.id), getPointer(two.id)]);
    expect({ ...rust, id: bun.id }).toEqual(bun);
    const checksum = createHash("sha256").update(content).digest("hex");
    expect(rust).toMatchObject({ ...pointer, content: null, size: content.length, checksum });
    expect(writes).toBe(1);
    await expect(client.updateAllureObjectMetadata({
      ...pointer, objectKey: "fixture/foreign-key", projectId: "default", runId: one.id,
      attachmentId: rust.id, contentType: rust.type, size: content.length, checksum,
    })).rejects.toThrow("Rust Allure object metadata update failed");
    expect((await attachments.findOneByOrFail({ id: rust.id })).objectKey).toBe(pointer.objectKey);
    previousId = rust.id;
    await attachments.update(rust.id, { objectKey: "fixture/old-key" });
    await importer(true).importFromDirectory(dir, two.id);
    expect(deleted).toEqual(["fixture/old-key"]);
    expect(writes).toBe(3);
  });

  it("inserts direct result attachments with Bun parity and keeps one row after a lost receipt", async () => {
    const runs = db.getRepository(TestRun);
    const results = db.getRepository(TestResult);
    const steps = db.getRepository(TestStep);
    const attachments = db.getRepository(TestAttachment);
    const [bunRun, rustRun, ambiguousRun] = await runs.save(["bun", "rust", "ambiguous"].map((name) =>
      runs.create({ name: `synthetic direct ${name}`, projectId: "default" }),
    ));
    const client = new RustRunsReaderClient(rustUrl!, token!);
    const source = "direct-evidence-attachment.txt";
    const objectSource = "direct-archive-attachment.zip";
    const binary = Buffer.from([0, 255, 233, 120]);
    const archive = Buffer.from("synthetic archive content");
    const pointer = { storageType: "minio" as const, storageConnectionId: null, storageBucket: "fixture", objectKey: "fixture/direct-archive" };
    await writeFile(join(dir, source), binary);
    await writeFile(join(dir, objectSource), archive);
    await writeFile(join(dir, "synthetic-result.json"), JSON.stringify({
      uuid: "direct-attachment-fixture", name: "synthetic direct attachments", status: "passed",
      attachments: [
        { name: "inline", source, type: "text/plain" },
        { name: "archive", source: objectSource, type: "application/zip" },
      ],
    }));
    const objectStore = {
      isAvailable: async () => true,
      uploadBuffer: async (_bucket: string, _key: string, bytes: Buffer) => {
        expect(bytes).toEqual(archive);
        return pointer;
      },
    } as unknown as MinioStorageService;
    const receipts: string[] = [];
    const importer = (useRust: boolean, loseReceipt = false) => new AllureImportService(
      results, steps, attachments, runs, db, objectStore, undefined, undefined, undefined, undefined,
      undefined, undefined, undefined,
      useRust ? async (attachment) => {
        const saved = await client.createAllureResultAttachment(attachment);
        expect(saved).toBe(true);
        receipts.push(attachment.attachmentId);
        if (loseReceipt && attachment.source === source) throw new Error("synthetic result attachment receipt lost");
        return saved;
      } : undefined,
    );
    await importer(false).importFromDirectory(dir, bunRun!.id);
    await importer(true).importFromDirectory(dir, rustRun!.id);
    const byRun = (runId: number) => attachments.find({
      where: { testResult: { testRunId: runId } }, order: { source: "ASC" },
    });
    const bun = await byRun(bunRun!.id);
    const rust = await byRun(rustRun!.id);
    expect(receipts).toEqual(expect.arrayContaining(rust.map((attachment) => attachment.id)));
    expect(receipts).toHaveLength(2);
    expect(rust.map((attachment, i) => ({ ...attachment, id: bun[i]?.id }))).toEqual(bun);
    expect(rust.find((attachment) => attachment.source === source)?.content).toEqual(binary);
    expect(rust.find((attachment) => attachment.source === objectSource)).toMatchObject({
      ...pointer, content: null, size: archive.length, checksum: createHash("sha256").update(archive).digest("hex"),
    });
    const result = await results.findOneByOrFail({ testRunId: rustRun!.id });
    await expect(client.createAllureResultAttachment({
      projectId: "default", runId: bunRun!.id, resultId: result.id, attachmentId: crypto.randomUUID(),
      name: "foreign", type: "text/plain", source, content: binary, size: binary.length,
      checksum: createHash("sha256").update(binary).digest("hex"), storageType: "database",
      storageConnectionId: null, storageBucket: null, objectKey: null,
    })).rejects.toThrow("Rust Allure result attachment write failed");
    await importer(true, true).importFromDirectory(dir, ambiguousRun!.id);
    const ambiguous = await byRun(ambiguousRun!.id);
    expect(ambiguous.filter((attachment) => attachment.source === source)).toHaveLength(1);
    expect(ambiguous).toHaveLength(2);
    expect(receipts).toHaveLength(4);
  });

  it("removes prior results only in the requested run and rolls back all rows when a dependency rejects deletion", async () => {
    const runs = db.getRepository(TestRun);
    const results = db.getRepository(TestResult);
    const steps = db.getRepository(TestStep);
    const attachments = db.getRepository(TestAttachment);
    const legacy = db.getRepository(TestStepAttachment);
    const artifacts = db.getRepository(TestArtifact);
    const makePriorResult = async (projectId: string) => {
      const run = await runs.save(runs.create({ name: "synthetic merge", projectId }));
      const time = new Date("2026-12-17T12:00:00Z");
      const result = await results.save(results.create({ name: "synthetic selected", testRunId: run.id, startTime: time, endTime: time }));
      const step = await steps.save(steps.create({ name: "merge parent", status: "passed", stage: "finished", testResult: result, startTime: time, endTime: time }));
      const child = await steps.save(steps.create({ name: "merge child", status: "passed", stage: "finished", testResult: result, parentStep: step, startTime: time, endTime: time }));
      const properties = { name: "evidence", type: "text/plain", source: "prior-attachment.txt" };
      const direct = await attachments.save(attachments.create({ ...properties, testResult: result }));
      const nested = await attachments.save(attachments.create({ ...properties, step: child }));
      const reference = await legacy.save(legacy.create({ ...properties, step }));
      const artifact = await artifacts.save(artifacts.create({ name: "prior artifact", type: "log", path: "synthetic.log", uploadedAt: time, testResult: result }));
      return { run, result, step, child, direct, nested, reference, artifact };
    };
    const bun = await makePriorResult("default");
    const rust = await makePriorResult("default");
    const foreign = await makePriorResult("other");
    const countRows = async (fixture: typeof rust) => Promise.all([
      results.countBy({ id: fixture.result.id }), steps.countBy({ id: fixture.step.id }),
      steps.countBy({ id: fixture.child.id }), attachments.countBy({ id: fixture.direct.id }),
      attachments.countBy({ id: fixture.nested.id }), legacy.countBy({ id: fixture.reference.id }), artifacts.countBy({ id: fixture.artifact.id }),
    ]);
    const client = new RustRunsReaderClient(rustUrl!, token!);
    const names = [rust.result.name, "not present", rust.result.name];
    expect(await client.deleteAllureMergeResults("default", foreign.run.id, names)).toBe(0);
    expect(await countRows(foreign)).toEqual([1, 1, 1, 1, 1, 1, 1]);
    const unselected = await results.save(results.create({
      name: "Synthetic Selected", testRunId: rust.run.id, startTime: rust.result.startTime, endTime: rust.result.endTime,
    }));

    await db.query("CREATE TABLE public.synthetic_merge_protect (id uuid REFERENCES public.test_result(id))");
    try {
      await db.query("INSERT INTO public.synthetic_merge_protect (id) VALUES ($1)", [rust.result.id]);
      await expect(client.deleteAllureMergeResults("default", rust.run.id, names)).rejects.toThrow("Rust Allure merge deletion failed");
      expect(await countRows(rust)).toEqual([1, 1, 1, 1, 1, 1, 1]);
    } finally {
      await db.query("DROP TABLE public.synthetic_merge_protect");
    }

    const importer = new AllureImportService(results, steps, attachments, runs, db);
    expect(await importer.deleteResultsByName(bun.run.id, names, "default")).toBe(1);
    expect(await client.deleteAllureMergeResults("default", rust.run.id, names)).toBe(1);
    expect(await client.deleteAllureMergeResults("default", rust.run.id, names)).toBe(0);
    expect(await countRows(rust)).toEqual(await countRows(bun));
    expect(await countRows(rust)).toEqual([0, 0, 0, 0, 0, 0, 0]);
    expect(await countRows(foreign)).toEqual([1, 1, 1, 1, 1, 1, 1]);
    expect(await results.countBy({ id: unselected.id })).toBe(1);
  });

  it("serves identical download and trace bytes through Bun and Rust and falls back for large files", async () => {
    const runs = db.getRepository(TestRun);
    const results = db.getRepository(TestResult);
    const steps = db.getRepository(TestStep);
    const attachments = db.getRepository(TestAttachment);
    const legacy = db.getRepository(TestStepAttachment);
    const run = await runs.save(runs.create({ name: "synthetic attachment downloads", projectId: "default" }));
    const time = new Date("2026-12-17T12:00:00Z");
    const result = await results.save(results.create({ name: "attachment downloads", testRunId: run.id, startTime: time, endTime: time }));
    const step = await steps.save(steps.create({ name: "download", status: "passed", stage: "finished", testResult: result, startTime: time, endTime: time }));
    const bytes = Buffer.from([0, 255, 233, 120]);
    const inline = await attachments.save(attachments.create({ name: "trace", type: "application/zip", source: "trace.zip", content: bytes, step }));
    const legacyFile = await legacy.save(legacy.create({ name: "legacy", type: "text/plain", content: `base64:${bytes.toString("base64")}`, step }));
    const object = await attachments.save(attachments.create({
      name: "report", type: "application/octet-stream", source: "report.bin", testResult: result,
      storageType: "s3", storageBucket: "fixture-bucket", objectKey: "fixture/key", storageConnectionId: "fixture-s3",
    }));
    const largeBytes = Buffer.alloc(RUST_INLINE_ATTACHMENT_MAX_BYTES + 1, 34);
    const large = await attachments.save(attachments.create({ name: "large", type: "application/octet-stream", source: "large.bin", content: largeBytes, testResult: result }));
    const client = new RustRunsReaderClient(rustUrl!, token!);
    const projects = { resolveProjectId: async (projectId?: string) => projectId ?? "default" } as AppServices["projects"];
    const query = new TestResultsQueryService(db);
    const fetchFromBun = query.findAttachmentForRun.bind(query);
    const fallbacks: string[] = [];
    query.findAttachmentForRun = async (...args) => {
      fallbacks.push(args[1]);
      return fetchFromBun(...args);
    };
    const requestedLocations: unknown[][] = [];
    const minio = { getFile: async (...location: unknown[]) => {
      requestedLocations.push(location);
      return bytes;
    } } as unknown as MinioStorageService;
    const apps = [false, true].map((rustRunAttachmentReadsEnabled) => createTestApp({
      config: { rustRunAttachmentReadsEnabled }, services: createProjectScopedServices({
        projects, runs: new RunsService(runs, results, projects), testResultsQuery: query, rustRuns: client, minio,
      }),
    }));
    const prefix = `/api/v1/projects/default/runs/${run.id}/attachments`;
    const trace = createTraceToken(createTestConfig(), run.id, inline.id, "default", defaultAuthUser.sub);
    const send = (mode: number, path: string) => apps[mode]!.handle(new Request(`http://localhost${path}`, {
      headers: { Authorization: "Bearer test-token" },
    }));
    const compareDownloads = async (path: string, expected: Buffer<ArrayBuffer>) => {
      const bun = await send(0, path);
      const rust = await send(1, path);
      expect(bun.status).toBe(200);
      expect(rust.status).toBe(200);
      expect([...rust.headers]).toEqual([...bun.headers]);
      expect(Buffer.from(await rust.arrayBuffer())).toEqual(expected);
      expect(Buffer.from(await bun.arrayBuffer())).toEqual(expected);
    };
    await compareDownloads(`${prefix}/${inline.id}`, bytes);
    await compareDownloads(`${prefix}/${legacyFile.id}`, bytes);
    await compareDownloads(`${prefix}/${object.id}`, bytes);
    await compareDownloads(`/test-results/run/${run.id}/attachments/${inline.id}`, bytes);
    await compareDownloads(`/api/v1/public/traces/${encodeURIComponent(trace)}`, bytes);
    await compareDownloads(`${prefix}/${large.id}`, largeBytes);
    expect(fallbacks).toEqual([inline.id, String(legacyFile.id), object.id, inline.id, inline.id, large.id, large.id]);
    expect(requestedLocations).toEqual(Array(2).fill(["fixture-bucket", "fixture/key", "fixture-s3"]));
    expect(await client.getRunAttachment("other", run.id, inline.id)).toBeNull();
    expect(await client.getRunAttachment("default", run.id, crypto.randomUUID())).toBeNull();
    const foreignTrace = createTraceToken(createTestConfig(), run.id, inline.id, "other", defaultAuthUser.sub);
    for (const mode of [0, 1]) {
      const foreignProject = await send(mode, `/api/v1/public/traces/${encodeURIComponent(foreignTrace)}`);
      expect(foreignProject.status).toBe(404);
      const foreignUser = createTraceToken(createTestConfig(), run.id, inline.id, "default", "other-user");
      expect((await send(mode, `/api/v1/public/traces/${encodeURIComponent(foreignUser)}`)).status).toBe(403);
    }
  });

  it("reads stored AI results only with their canonical result scope and preserves the newest row", async () => {
    const runs = db.getRepository(TestRun);
    const results = db.getRepository(TestResult);
    const run = await runs.save(runs.create({ name: "synthetic stored analysis", projectId: "default" }));
    const time = new Date("2026-12-17T12:00:00Z");
    const result = await results.save(results.create({ name: "synthetic failure", testRunId: run.id, startTime: time, endTime: time }));
    const client = new RustRunsReaderClient(rustUrl!, token!);
    expect(await client.getStoredFailureAnalysis("default", run.id, result.id)).toBeUndefined();
    await db.query(`CREATE TABLE public.ai_analysis_result (
      id serial PRIMARY KEY, "testResultId" varchar(255) NOT NULL, "allureId" varchar(255), "testRunId" integer NOT NULL,
      summary text NOT NULL, "likelyRootCauses" jsonb NOT NULL, confidence double precision NOT NULL,
      evidence jsonb NOT NULL, warnings jsonb, model varchar(255) NOT NULL, "generatedAt" timestamp NOT NULL DEFAULT now()
    )`);
    try {
      await db.query("GRANT SELECT ON public.ai_analysis_result TO veriqorn_rust_reader");
      await db.query("GRANT INSERT, SELECT (id) ON public.ai_analysis_result TO veriqorn_rust_writer");
      await db.query("GRANT USAGE ON SEQUENCE public.ai_analysis_result_id_seq TO veriqorn_rust_writer");
      expect(await client.getStoredFailureAnalysis("default", run.id, result.id)).toBeNull();
      await db.query(`INSERT INTO public.ai_analysis_result VALUES
        (1, $1, NULL, $2, 'old', '[]', 0.5, '[]', '[]', 'synthetic-model', '2026-12-17 13:00:00'),
        (2, $1, 'synthetic-allure-id', $2, 'newest row', '["synthetic cause"]', 0.75, '[{"source":"repository"}]', NULL, 'synthetic-model', '2026-12-17 12:00:00')`, [result.id, run.id]);
      const stored = (await db.query(`SELECT * FROM public.ai_analysis_result WHERE "testResultId" = $1 ORDER BY id DESC LIMIT 1`, [result.id]))[0];
      expect(await client.getStoredFailureAnalysis("default", run.id, result.id)).toEqual({ ...stored, generatedAt: stored.generatedAt.toISOString() });
      expect(await client.getStoredFailureAnalysis("other", run.id, result.id)).toBeNull();
      expect(await client.getStoredFailureAnalysis("default", run.id + 1, result.id)).toBeNull();
      expect(await client.getStoredFailureAnalysis("default", run.id, crypto.randomUUID())).toBeNull();

      await db.query("SELECT setval('public.ai_analysis_result_id_seq', 2)");
      const analysis = {
        allureId: null, summary: "synthetic write", likelyRootCauses: ["synthetic cause"], confidence: 0.75,
        evidence: [{ source: "repository", title: "fixture" }], warnings: ["synthetic model unavailable"], model: "deterministic-evidence-v1",
      };
      await expect(client.saveStoredFailureAnalysis("other", run.id, result.id, analysis)).rejects.toThrow("Rust failure analysis write failed");
      await expect(client.saveStoredFailureAnalysis("default", run.id + 1, result.id, analysis)).rejects.toThrow("Rust failure analysis write failed");
      expect((await db.query("SELECT count(*)::int AS count FROM public.ai_analysis_result"))[0].count).toBe(2);
      expect(await client.saveStoredFailureAnalysis("default", run.id, result.id, analysis)).toBe(true);
      expect(await client.getStoredFailureAnalysis("default", run.id, result.id)).toMatchObject({ ...analysis, id: 3, testResultId: result.id, testRunId: run.id });
      let requests = 0;
      const interrupted = new RustRunsReaderClient(rustUrl!, token!, async (input, init) => {
        requests++;
        expect((await fetch(input, init)).ok).toBe(true);
        throw new Error("synthetic AI write receipt lost");
      });
      await expect(interrupted.saveStoredFailureAnalysis("default", run.id, result.id, {
        ...analysis, summary: "synthetic receipt lost after commit",
      })).rejects.toThrow("synthetic AI write receipt lost");
      expect(requests).toBe(1);
      expect((await db.query("SELECT count(*)::int AS count FROM public.ai_analysis_result WHERE summary = $1", ["synthetic receipt lost after commit"]))[0].count).toBe(1);
    } finally {
      await db.query("DROP TABLE public.ai_analysis_result");
    }
  });
});
